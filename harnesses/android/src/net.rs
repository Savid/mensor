//! Chrome's network traffic, when the policy's `net` asks for it: every request and response of the tab in front
//! (headers, post data, bodies), recorded through Chrome's `DevTools` socket while Chrome is in front, for `net` to list
//! and show. The headers that carry credentials (cookies and authorization) are kept only when the policy's
//! `net_secrets` says so; otherwise each says it was hidden.
//!
//! Watch-only: the recorder sends nothing but what `page::allowed` passes, which only watches (the network events
//! of one tab, its bodies and post data, a session on each page, each new tab held at its start and let go);
//! nothing changes, blocks or replays a request. It records only while the daemon last saw Chrome in front, for
//! [`IDLE`] after, and only a tab of Chrome's default profile: never an incognito one, whose profile is another. A
//! tab is recorded from when the recorder reaches it: a tab Chrome opens while it is connected, from its first
//! request.
//!
//! What is recorded is kept on disk under the session's folder, in segments of JSON lines, the oldest dropped past
//! [`STORE_MAX`].

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::fs;
use std::io::{self, BufRead, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::page::{self, Dial, Stream};

/// The headers that carry credentials, by name in lower case.
const SECRET_HEADERS: [&str; 4] = [
    "cookie",
    "set-cookie",
    "authorization",
    "proxy-authorization",
];
/// What a hidden header says instead.
const HIDDEN: &str = "(hidden: the policy's net_secrets is off)";

/// The most bytes kept on disk, and of one segment of it.
pub const STORE_MAX: u64 = 200 << 20;
const SEGMENT_MAX: u64 = 8 << 20;
/// The most characters of a body kept (base64 for a binary one); past it the body is cut and says so.
pub const BODY_MAX: usize = 4 << 20;
/// The most bytes of one message from Chrome: a body of Chrome's largest kept ([`RESOURCE_MAX`]) in base64, and more.
const MESSAGE_MAX: usize = 16 << 20;
/// What Chrome is asked to keep for its bodies to be read: in all, of one, and of a post's data.
const BUFFER_MAX: u64 = 64 << 20;
const RESOURCE_MAX: u64 = 8 << 20;
const POST_MAX: u64 = 1 << 20;
/// The most requests of a tab followed at once; past it the oldest is let go.
const PENDING_MAX: usize = 1000;
/// How long after the daemon last saw Chrome in front the recorder goes on.
pub const IDLE: Duration = Duration::from_mins(2);
/// How long a call to Chrome may take; how long each socket is waited on in a round; the pause while off.
const CALL: Duration = Duration::from_secs(2);
const ROUND: Duration = Duration::from_millis(100);
const OFF: Duration = Duration::from_millis(250);
const RETRY: Duration = Duration::from_secs(1);
/// How long finding the tab in front may take, while tabs Chrome holds wait: a tab is never held longer.
const FRONT: Duration = Duration::from_millis(500);
/// How long a launch of Chrome waits for the recorder to be ready, and a stop for it to let go.
const READY: Duration = Duration::from_millis(1500);
const STOP: Duration = Duration::from_secs(1);
/// How long a request answered may go without its end before it is kept as it is.
const STALE: Duration = Duration::from_secs(10);
/// The most characters of an address in a listed line.
const URL_LISTED: usize = 200;

/// When to record, set by the daemon from what it sees; and what the recorder is doing, for `net` to say.
#[derive(Debug, Default)]
pub struct Gate {
    until: Option<Instant>,
    /// Views of Chrome in front so far: each one has the recorder check which tab is in front.
    views: u64,
    state: String,
    stop: bool,
    /// The recorder is connected and holds each tab Chrome opens at its start; it has let go of Chrome on a stop.
    ready: bool,
    stopped: bool,
    /// Connections to the browser that failed so far.
    failed: u64,
}

/// The recorder's gate and store, shared between the daemon and the recorder's thread.
#[derive(Clone)]
pub struct Net {
    gate: Arc<Mutex<Gate>>,
    store: Arc<Mutex<Store>>,
    /// Rung when the gate opens or a stop is asked, to wake the recorder from its pause.
    bell: Arc<std::sync::Condvar>,
    /// Keep the headers that carry credentials.
    secrets: bool,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Net {
    /// A store in `dir`, recorded into by no one yet, keeping the headers that carry credentials when `secrets`.
    pub fn new(dir: &Path, max: u64, secrets: bool) -> Net {
        Net {
            gate: Arc::new(Mutex::new(Gate {
                state: "off: Chrome has not been seen in front".into(),
                ..Gate::default()
            })),
            store: Arc::new(Mutex::new(Store::new(dir, max))),
            bell: Arc::new(std::sync::Condvar::new()),
            secrets,
        }
    }

    /// A store in `dir`, recorded into by a thread of its own from Chrome's socket on this device.
    pub fn start(dir: &Path, secrets: bool) -> Net {
        let net = Net::new(dir, STORE_MAX, secrets);
        let shared = net.clone();
        let spawned = std::thread::Builder::new()
            .name("net".into())
            .spawn(move || {
                let mut recorder = Recorder::new(Box::new(page::Chrome), shared.clone());
                while let Some(pause) = recorder.tick(Instant::now()) {
                    if !pause.is_zero() {
                        let gate = lock(&shared.gate);
                        let _ = shared.bell.wait_timeout(gate, pause);
                    }
                }
            });
        if let Err(e) = spawned {
            lock(&net.gate).state = format!("off: the recorder did not start: {e}");
        }
        net
    }

    /// What the daemon saw: Chrome in front and readable, or not. Chrome in front keeps the recorder on for [`IDLE`]
    /// and has it check the tab in front; anything else stops it at once.
    pub fn saw(&self, chrome: bool) {
        let mut gate = lock(&self.gate);
        if chrome {
            gate.until = Some(Instant::now() + IDLE);
            gate.views += 1;
            self.bell.notify_all();
        } else {
            gate.until = None;
        }
    }

    /// Chrome is about to be opened: the recorder connects now, before it is seen; this returns once it holds each
    /// tab Chrome opens at its start, once it could not connect (Chrome not running has no socket), or after
    /// `READY`. Whether it holds them.
    pub fn expect(&self) -> bool {
        let failed = {
            let mut gate = lock(&self.gate);
            gate.until = Some(Instant::now() + IDLE);
            gate.failed
        };
        self.bell.notify_all();
        self.wait(READY, |gate| gate.ready || gate.failed != failed);
        lock(&self.gate).ready
    }

    /// Stops the recorder's thread, which keeps what was answered and lets go of Chrome; waits up to `STOP` for
    /// it. Whether it did.
    pub fn stop(&self) -> bool {
        lock(&self.gate).stop = true;
        self.bell.notify_all();
        self.wait(STOP, |gate| gate.stopped)
    }

    fn wait(&self, most: Duration, done: impl Fn(&Gate) -> bool) -> bool {
        let until = Instant::now() + most;
        loop {
            if done(&lock(&self.gate)) {
                return true;
            }
            if Instant::now() >= until {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Whether the recorder is on: Chrome was last seen in front, not long ago.
    #[cfg(test)]
    pub fn on(&self) -> bool {
        lock(&self.gate)
            .until
            .is_some_and(|until| Instant::now() < until)
    }

    /// What the recorder is doing, or why it is off.
    pub fn state(&self) -> String {
        lock(&self.gate).state.clone()
    }

    /// The store, locked.
    pub fn store(&self) -> MutexGuard<'_, Store> {
        lock(&self.store)
    }
}

/// A WebSocket connection to Chrome: its messages read whole, however the reads cut them.
struct Conn {
    ws: Box<dyn Stream>,
    buf: Vec<u8>,
    message: Vec<u8>,
    next: u64,
    /// Messages read while a call waited for its answer, given out first.
    held: VecDeque<Value>,
}

impl Conn {
    fn open(dial: &mut dyn Dial, path: &str, until: Instant) -> Result<Conn, String> {
        Ok(Conn {
            ws: page::upgrade(dial, path, until)?,
            buf: Vec::new(),
            message: Vec::new(),
            next: 1,
            held: VecDeque::new(),
        })
    }

    /// Sends `method` with `params`, to `session` when one is given, if [`page::allowed`] lets it; its id, for its
    /// answer.
    fn send(
        &mut self,
        session: Option<&str>,
        method: &str,
        params: Option<Value>,
    ) -> Result<u64, String> {
        let id = self.next;
        self.next += 1;
        let mut message = json!({"id": id, "method": method});
        if let Some(session) = session {
            message["sessionId"] = json!(session);
        }
        if let Some(params) = params {
            message["params"] = params;
        }
        page::send(&mut *self.ws, &message)?;
        Ok(id)
    }

    /// The result of `method`; what comes before its answer is held for [`Conn::next`].
    fn call(
        &mut self,
        method: &str,
        params: Option<Value>,
        until: Instant,
    ) -> Result<Value, String> {
        let id = self.send(None, method, params)?;
        let mut held = VecDeque::new();
        let answer = loop {
            if Instant::now() >= until {
                break Err(format!("Chrome did not answer {method}"));
            }
            let Some(message) = self.read(until)? else {
                continue;
            };
            if message.get("id").and_then(Value::as_u64) != Some(id)
                || message.get("sessionId").is_some()
            {
                held.push_back(message);
                continue;
            }
            if let Some(error) = message.get("error") {
                break Err(format!("Chrome said {error}"));
            }
            break Ok(message.get("result").cloned().unwrap_or(Value::Null));
        };
        self.held.extend(held);
        answer
    }

    /// The next message, the held ones first, or none by `until`.
    fn next(&mut self, until: Instant) -> Result<Option<Value>, String> {
        if let Some(message) = self.held.pop_front() {
            return Ok(Some(message));
        }
        self.read(until)
    }

    /// The next message off the socket, or none by `until`.
    fn read(&mut self, until: Instant) -> Result<Option<Value>, String> {
        self.ws.until(until).map_err(|e| e.to_string())?;
        loop {
            while let Some((fin, opcode, payload, used)) = frame(&self.buf)? {
                self.buf.drain(..used);
                match opcode {
                    0x0 | 0x1 => {
                        if self.message.len() + payload.len() > MESSAGE_MAX {
                            return Err("a message too long".into());
                        }
                        self.message.extend(payload);
                        if fin {
                            let message = std::mem::take(&mut self.message);
                            return serde_json::from_slice(&message)
                                .map(Some)
                                .map_err(|e| e.to_string());
                        }
                    }
                    0x9 | 0xA => {}
                    0x8 => return Err("Chrome closed the connection".into()),
                    other => return Err(format!("a frame of kind {other}")),
                }
            }
            #[expect(
                clippy::large_stack_arrays,
                reason = "64 KiB on the recorder thread's stack, which holds far more, for one read"
            )]
            let mut chunk = [0u8; 64 * 1024];
            match self.ws.read(&mut chunk) {
                Ok(0) => return Err("Chrome closed the connection".into()),
                Ok(n) => self.buf.extend_from_slice(&chunk[..n]),
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    return Ok(None);
                }
                Err(e) => return Err(e.to_string()),
            }
        }
    }
}

/// A frame: whether it ends its message, its kind, its payload, and the bytes it took.
type Frame = (bool, u8, Vec<u8>, usize);

/// The first whole frame in `buf`.
fn frame(buf: &[u8]) -> Result<Option<Frame>, String> {
    let [first, second, ..] = *buf else {
        return Ok(None);
    };
    let (fin, opcode, masked) = (first & 0x80 != 0, first & 0x0f, second & 0x80 != 0);
    let (len, mut at) = match second & 0x7f {
        126 => match buf.get(2..4) {
            Some(b) => (u64::from(u16::from_be_bytes([b[0], b[1]])), 4),
            None => return Ok(None),
        },
        127 => match buf.get(2..10).and_then(|b| <[u8; 8]>::try_from(b).ok()) {
            Some(b) => (u64::from_be_bytes(b), 10),
            None => return Ok(None),
        },
        n => (u64::from(n), 2),
    };
    let len = usize::try_from(len)
        .ok()
        .filter(|len| *len <= MESSAGE_MAX)
        .ok_or("a message too long")?;
    let mask = if masked {
        let Some(mask) = buf.get(at..at + 4) else {
            return Ok(None);
        };
        at += 4;
        Some([mask[0], mask[1], mask[2], mask[3]])
    } else {
        None
    };
    let Some(payload) = buf.get(at..at + len) else {
        return Ok(None);
    };
    let payload = match mask {
        Some(mask) => payload
            .iter()
            .enumerate()
            .map(|(i, b)| b ^ mask[i % 4])
            .collect(),
        None => payload.to_vec(),
    };
    Ok(Some((fin, opcode, payload, at + len)))
}

/// What is known of one request of the tab so far.
#[derive(Default)]
struct Pending {
    order: u64,
    /// When it was first heard of.
    since: Option<Instant>,
    at: Option<u64>,
    kind: String,
    request: Map<String, Value>,
    /// The headers as sent, cookies and all; the request's own lack some.
    sent: Option<Value>,
    response: Map<String, Value>,
    /// The headers as received, `set-cookie` and all.
    received: Option<Value>,
    post: Option<String>,
    body: Option<(String, bool)>,
    /// Bytes on the wire, once it finished.
    finished: Option<u64>,
    error: Option<String>,
    /// Calls for its body and post data still unanswered.
    waiting: u32,
}

/// What a call to the tab was for.
enum Want {
    Body,
    Post,
}

/// The tab recorded: its target, its session on the browser's connection, its requests under way.
struct Tab {
    target: String,
    session: String,
    pending: HashMap<String, Pending>,
    calls: HashMap<u64, (Want, String)>,
    order: u64,
}

impl Tab {
    /// Watches the network of `target` through its `session` on `conn`.
    fn watch(conn: &mut Conn, target: String, session: String) -> Result<Tab, String> {
        conn.send(
            Some(&session),
            "Network.enable",
            Some(
                json!({"maxTotalBufferSize": BUFFER_MAX, "maxResourceBufferSize": RESOURCE_MAX,
                "maxPostDataSize": POST_MAX}),
            ),
        )?;
        Ok(Tab {
            target,
            session,
            pending: HashMap::new(),
            calls: HashMap::new(),
            order: 0,
        })
    }

    /// What was answered of the requests under way, kept as it is, saying `why` the rest was not seen.
    fn flush(&mut self, why: &str) -> Vec<Value> {
        let answered: Vec<String> = self
            .pending
            .iter()
            .filter(|(_, p)| !p.response.is_empty())
            .map(|(id, _)| id.clone())
            .collect();
        self.pending.retain(|id, _| answered.contains(id));
        answered
            .iter()
            .filter_map(|id| {
                if let Some(p) = self.pending.get_mut(id) {
                    p.error.get_or_insert_with(|| why.to_owned());
                }
                self.finish(id)
            })
            .collect()
    }

    fn entry(&mut self, id: &str) -> &mut Pending {
        if !self.pending.contains_key(id)
            && self.pending.len() >= PENDING_MAX
            && let Some(oldest) = self
                .pending
                .iter()
                .min_by_key(|(_, p)| p.order)
                .map(|(k, _)| k.clone())
        {
            self.pending.remove(&oldest);
        }
        self.order += 1;
        let order = self.order;
        self.pending
            .entry(id.to_owned())
            .or_insert_with(|| Pending {
                order,
                since: Some(Instant::now()),
                ..Pending::default()
            })
    }

    /// Requests answered whose end was never told by [`STALE`] after they were first heard of, as a page's own
    /// when its tab was reached as it loaded: kept as they are.
    fn stale(&mut self, now: Instant) -> Vec<Value> {
        let old: Vec<String> = self
            .pending
            .iter()
            .filter(|(_, p)| {
                !p.response.is_empty()
                    && p.finished.is_none()
                    && p.waiting == 0
                    && p.since
                        .is_some_and(|since| now.saturating_duration_since(since) >= STALE)
            })
            .map(|(id, _)| id.clone())
            .collect();
        old.iter()
            .filter_map(|id| {
                if let Some(p) = self.pending.get_mut(id) {
                    p.error = Some("its end was not seen".into());
                }
                self.finish(id)
            })
            .collect()
    }

    /// Takes in one message of its session: an answer to a call, or an event of the network. What it completes is
    /// returned, to keep. Calls for bodies go out on `conn`.
    #[expect(
        clippy::too_many_lines,
        reason = "an answer to a call, or one arm per network event the recorder follows"
    )]
    fn take(&mut self, conn: &mut Conn, message: &Value) -> Result<Vec<Value>, String> {
        let mut done = Vec::new();
        if let Some(id) = message.get("id").and_then(Value::as_u64) {
            let Some((want, request)) = self.calls.remove(&id) else {
                return Ok(done);
            };
            let Some(p) = self.pending.get_mut(&request) else {
                return Ok(done);
            };
            p.waiting = p.waiting.saturating_sub(1);
            let result = message.get("result");
            match (want, result) {
                (Want::Body, Some(r)) => {
                    let body = r.get("body").and_then(Value::as_str).unwrap_or_default();
                    let base64 = r
                        .get("base64Encoded")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    p.body = Some((body.to_owned(), base64));
                }
                (Want::Body, None) => {
                    let why = message
                        .pointer("/error/message")
                        .and_then(Value::as_str)
                        .unwrap_or("no body");
                    p.error
                        .get_or_insert_with(|| format!("the body was not kept: {why}"));
                }
                (Want::Post, r) => {
                    p.post = r
                        .and_then(|r| r.get("postData"))
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                }
            }
            if p.waiting == 0 && p.finished.is_some() {
                done.extend(self.finish(&request));
            }
            return Ok(done);
        }
        let method = message
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let empty = Map::new();
        let params = message
            .get("params")
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        let Some(id) = params.get("requestId").and_then(Value::as_str) else {
            return Ok(done);
        };
        let object = |key: &str| params.get(key).and_then(Value::as_object).cloned();
        match method {
            "Network.requestWillBeSent" => {
                // A redirect goes on under the same id: the hop before it ends with the redirect's answer.
                if let Some(redirect) = object("redirectResponse")
                    && self.pending.contains_key(id)
                {
                    let hop = self.entry(id);
                    hop.response = redirect;
                    hop.finished = Some(0);
                    done.extend(self.finish(id));
                }
                let p = self.entry(id);
                p.request = object("request").unwrap_or_default();
                p.kind = params
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_lowercase();
                p.at = params
                    .get("wallTime")
                    .and_then(Value::as_f64)
                    .map(|s| whole(s * 1000.0));
            }
            "Network.requestWillBeSentExtraInfo" => {
                self.entry(id).sent = params.get("headers").cloned();
            }
            "Network.responseReceived" => {
                let p = self.entry(id);
                p.response = object("response").unwrap_or_default();
                if p.kind.is_empty() {
                    p.kind = params
                        .get("type")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_lowercase();
                }
            }
            "Network.responseReceivedExtraInfo" => {
                self.entry(id).received = params.get("headers").cloned();
            }
            "Network.loadingFinished" => {
                let length = params
                    .get("encodedDataLength")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0);
                let body = conn.send(
                    Some(&self.session),
                    "Network.getResponseBody",
                    Some(json!({"requestId": id})),
                )?;
                self.calls.insert(body, (Want::Body, id.to_owned()));
                let p = self.entry(id);
                p.finished = Some(whole(length));
                p.waiting += 1;
                let post = p.request.get("hasPostData") == Some(&Value::Bool(true))
                    && !p.request.contains_key("postData");
                if post {
                    p.waiting += 1;
                    let call = conn.send(
                        Some(&self.session),
                        "Network.getRequestPostData",
                        Some(json!({"requestId": id})),
                    )?;
                    self.calls.insert(call, (Want::Post, id.to_owned()));
                }
            }
            "Network.loadingFailed" => {
                let why = params
                    .get("errorText")
                    .and_then(Value::as_str)
                    .unwrap_or("failed");
                let canceled = params.get("canceled") == Some(&Value::Bool(true));
                let p = self.entry(id);
                p.error = Some(if canceled {
                    format!("{why} (canceled)")
                } else {
                    why.to_owned()
                });
                p.finished = Some(0);
                if p.waiting == 0 {
                    done.extend(self.finish(id));
                }
            }
            _ => {}
        }
        Ok(done)
    }

    /// The record of request `id`, ended: taken from what is under way.
    fn finish(&mut self, id: &str) -> Option<Value> {
        let p = self.pending.remove(id)?;
        let text = |map: &Map<String, Value>, key: &str| {
            map.get(key).and_then(Value::as_str).map(str::to_owned)
        };
        let (body, base64) = p.body.unwrap_or_default();
        let body_size = if base64 {
            body.len() / 4 * 3 - body.bytes().rev().take_while(|b| *b == b'=').count()
        } else {
            body.len()
        };
        let cut = body.len() > BODY_MAX;
        let body = if cut {
            body[..floor(&body, BODY_MAX)].to_owned()
        } else {
            body
        };
        let remote = text(&p.response, "remoteIPAddress").map(|ip| {
            let port = p
                .response
                .get("remotePort")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            format!("{ip}:{port}")
        });
        let mut record = Map::new();
        let mut put = |key: &str, value: Option<Value>| {
            if let Some(value) = value.filter(|v| !v.is_null()) {
                record.insert(key.to_owned(), value);
            }
        };
        put("at", Some(json!(p.at.unwrap_or_else(now_ms))));
        put("tab", Some(json!(self.target)));
        put(
            "method",
            Some(json!(
                text(&p.request, "method").unwrap_or_else(|| "?".into())
            )),
        );
        put(
            "url",
            Some(json!(
                text(&p.request, "url")
                    .or_else(|| text(&p.response, "url"))
                    .unwrap_or_default()
            )),
        );
        put("kind", Some(json!(p.kind)));
        put(
            "request_headers",
            p.sent.or_else(|| p.request.get("headers").cloned()),
        );
        put(
            "post_data",
            p.post
                .map(Value::from)
                .or_else(|| p.request.get("postData").cloned()),
        );
        put("status", p.response.get("status").cloned());
        put("status_text", p.response.get("statusText").cloned());
        put(
            "response_headers",
            p.received.or_else(|| p.response.get("headers").cloned()),
        );
        put("mime", p.response.get("mimeType").cloned());
        put("protocol", p.response.get("protocol").cloned());
        put("remote", remote.map(Value::from));
        put("size", p.finished.map(Value::from));
        put("body_size", Some(json!(body_size)));
        if !body.is_empty() {
            put("body", Some(json!(body)));
        }
        if base64 {
            put("base64", Some(json!(true)));
        }
        if cut {
            put("body_cut", Some(json!(true)));
        }
        put("error", p.error.map(Value::from));
        Some(Value::Object(record))
    }
}

/// The largest index at most `at` that starts a character of `s`.
/// Replaces the value of each header of `record` that carries credentials.
fn hide_secrets(record: &mut Value) {
    for key in ["request_headers", "response_headers"] {
        if let Some(headers) = record.get_mut(key).and_then(Value::as_object_mut) {
            for (name, value) in headers.iter_mut() {
                if SECRET_HEADERS.contains(&name.to_ascii_lowercase().as_str()) {
                    *value = json!(HIDDEN);
                }
            }
        }
    }
}

fn floor(s: &str, at: usize) -> usize {
    (0..=at.min(s.len()))
        .rev()
        .find(|i| s.is_char_boundary(*i))
        .unwrap_or(0)
}

/// `n` as a whole number: its fraction dropped, 0 if it is negative or NaN, and at most `u64::MAX`.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "`as` saturates, which is what is meant"
)]
fn whole(n: f64) -> u64 {
    n as u64
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Records the tab in front while the gate is open, into the store.
///
/// Its one connection is the browser's, every tab reached through a session on it. Each tab Chrome opens while it
/// is connected is held by Chrome at its start until the recorder lets it go, its network watched first unless it is
/// incognito: so a page's own first answer is kept whole. Held tabs are let go at once, whatever else fails; and
/// Chrome lets them go itself when the connection closes, as it does when the daemon ends or is killed.
pub struct Recorder {
    dial: Box<dyn Dial>,
    net: Net,
    /// The browser's connection, its default profile, and each page's session on it and profile, by target.
    browser: Option<Conn>,
    default: String,
    sessions: HashMap<String, (String, String)>,
    tab: Option<Tab>,
    /// The gate's views last acted on.
    seen: u64,
    /// Tabs, by the id Chrome lists them by, found to be of another profile: incognito.
    foreign: HashSet<String>,
}

impl Recorder {
    /// A recorder that reaches Chrome through `dial` and records under `net`'s gate.
    pub fn new(dial: Box<dyn Dial>, net: Net) -> Recorder {
        Recorder {
            dial,
            net,
            browser: None,
            default: String::new(),
            sessions: HashMap::new(),
            tab: None,
            seen: 0,
            foreign: HashSet::new(),
        }
    }

    fn state(&self, state: impl Into<String>) {
        lock(&self.net.gate).state = state.into();
    }

    /// Keeps `records`.
    fn keep(&self, records: Vec<Value>) {
        if records.is_empty() {
            return;
        }
        let mut store = lock(&self.net.store);
        for mut record in records {
            if !self.net.secrets {
                hide_secrets(&mut record);
            }
            if let Err(why) = store.add(record) {
                lock(&self.net.gate).state = format!("recording, but the store failed: {why}");
                break;
            }
        }
    }

    /// Lets go of Chrome: what was answered is kept, saying `why` its end was not seen, and the connection is
    /// closed, which lets go of every tab, any held among them.
    fn let_go(&mut self, why: &str) {
        if let Some(mut tab) = self.tab.take() {
            let kept = tab.flush(why);
            self.keep(kept);
        }
        self.browser = None;
        self.sessions.clear();
        lock(&self.net.gate).ready = false;
    }

    /// One round: how long to pause before the next, or none when stopped.
    pub fn tick(&mut self, now: Instant) -> Option<Duration> {
        let (open, views, stop) = {
            let gate = lock(&self.net.gate);
            (
                gate.until.is_some_and(|until| now < until),
                gate.views,
                gate.stop,
            )
        };
        if stop {
            self.let_go("the recorder stopped before its end");
            let mut gate = lock(&self.net.gate);
            gate.state = "off: stopped".into();
            gate.stopped = true;
            return None;
        }
        if !open {
            if self.browser.is_some() {
                self.let_go("Chrome left the front before its end");
                self.state("off: Chrome is not in front, or its window is incognito");
            }
            return Some(OFF);
        }
        if self.browser.is_none() {
            self.seen = views.wrapping_sub(1);
            if let Err(why) = self.discover(now + CALL) {
                self.let_go(&why);
                let mut gate = lock(&self.net.gate);
                gate.state = format!("off: {why}");
                gate.failed += 1;
                return Some(RETRY);
            }
        }
        if let Err(why) = self.pump(now, Instant::now()) {
            self.let_go(&why);
            self.state(format!("off: {why}"));
            return Some(RETRY);
        }
        if views != self.seen {
            self.seen = views;
            if let Err(why) = self.front(Instant::now() + FRONT) {
                self.state(format!("off: {why}"));
            }
        }
        if let Err(why) = self.pump(now, Instant::now() + ROUND) {
            self.let_go(&why);
            self.state(format!("off: {why}"));
            return Some(RETRY);
        }
        Some(Duration::ZERO)
    }

    /// Connects to the browser: its default profile, a session on each page, and each tab it opens from now on held
    /// at its start for the recorder.
    fn discover(&mut self, until: Instant) -> Result<(), String> {
        let version = page::get(&mut *self.dial, "/json/version", until)?;
        let url = version
            .get("webSocketDebuggerUrl")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let path = url
            .find("/devtools/browser")
            .map(|at| &url[at..])
            .filter(|p| {
                p.len() <= 128
                    && p.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"/-_".contains(&b))
            })
            .ok_or("Chrome names no browser to connect to")?;
        self.foreign.clear();
        self.sessions.clear();
        let mut browser = Conn::open(&mut *self.dial, path, until)?;
        browser
            .call("Target.getBrowserContexts", None, until)?
            .get("defaultBrowserContextId")
            .and_then(Value::as_str)
            .ok_or("Chrome names no default profile")?
            .clone_into(&mut self.default);
        browser.call("Target.setAutoAttach", Some(page::auto_attach()), until)?;
        self.browser = Some(browser);
        lock(&self.net.gate).ready = true;
        Ok(())
    }

    /// Follows the tab Chrome lists first, the one in front, unless it is incognito.
    fn front(&mut self, until: Instant) -> Result<(), String> {
        let (listed, _) = page::first_tab(&mut *self.dial, until)?;
        if self.foreign.contains(&listed) {
            self.unwatch();
            self.state("off: the tab in front is incognito");
            return Ok(());
        }
        // Chrome lists a tab by an id of its own: the tab says which target it is.
        let info = Conn::open(&mut *self.dial, &format!("/devtools/page/{listed}"), until)?.call(
            "Target.getTargetInfo",
            None,
            until,
        )?;
        let field = |key: &str| {
            info.pointer(&format!("/targetInfo/{key}"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned()
        };
        let (target, profile) = (field("targetId"), field("browserContextId"));
        if profile.is_empty() || profile != self.default {
            self.foreign.insert(listed);
            self.unwatch();
            self.state("off: the tab in front is incognito");
            return Ok(());
        }
        if self.tab.as_ref().is_some_and(|t| t.target == target) {
            return Ok(());
        }
        let session = self
            .sessions
            .get(&target)
            .map(|(session, _)| session.clone())
            .ok_or("the tab in front is not reached yet")?;
        self.follow(target.clone(), session)?;
        self.state(format!("recording the tab in front ({target})"));
        Ok(())
    }

    /// Stops watching the tab followed, keeping what was answered.
    fn unwatch(&mut self) {
        let Some(mut tab) = self.tab.take() else {
            return;
        };
        if let Some(browser) = self.browser.as_mut() {
            let _ = browser.send(Some(&tab.session), "Network.disable", None);
        }
        let kept = tab.flush("the recorder moved to another tab before its end");
        self.keep(kept);
    }

    /// Follows `target` through `session`, in place of the tab followed.
    fn follow(&mut self, target: String, session: String) -> Result<(), String> {
        self.unwatch();
        let browser = self.browser.as_mut().ok_or("not connected")?;
        self.tab = Some(Tab::watch(browser, target, session)?);
        Ok(())
    }

    /// A tab Chrome holds at its start: its network watched first if it is a page of the default profile, then let
    /// go, whether that worked or not.
    fn held(
        &mut self,
        target: &str,
        session: &str,
        page: bool,
        profile: &str,
    ) -> Result<(), String> {
        let watched = if page && profile == self.default {
            let followed = self.follow(target.to_owned(), session.to_owned());
            if followed.is_ok() {
                self.state(format!("recording a new tab ({target})"));
            }
            followed
        } else {
            Ok(())
        };
        let browser = self.browser.as_mut().ok_or("not connected")?;
        browser.send(Some(session), "Runtime.runIfWaitingForDebugger", None)?;
        watched
    }

    /// Takes in what the browser says by `until`: tabs reached and gone, tabs held at their start, and the followed
    /// tab's traffic, each request kept as it ends.
    fn pump(&mut self, now: Instant, until: Instant) -> Result<(), String> {
        if let Some(tab) = self.tab.as_mut() {
            let stale = tab.stale(now);
            self.keep(stale);
        }
        for _ in 0..1000 {
            let Some(browser) = self.browser.as_mut() else {
                return Ok(());
            };
            let Some(message) = browser.next(until)? else {
                return Ok(());
            };
            let text = |pointer: &str| {
                message
                    .pointer(pointer)
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned()
            };
            match message.get("method").and_then(Value::as_str) {
                Some("Target.attachedToTarget") => {
                    let (session, target) = (
                        text("/params/sessionId"),
                        text("/params/targetInfo/targetId"),
                    );
                    let profile = text("/params/targetInfo/browserContextId");
                    let page = text("/params/targetInfo/type") == "page";
                    if session.is_empty() || target.is_empty() {
                        continue;
                    }
                    self.sessions
                        .insert(target.clone(), (session.clone(), profile.clone()));
                    if message.pointer("/params/waitingForDebugger") == Some(&Value::Bool(true)) {
                        self.held(&target, &session, page, &profile)?;
                    }
                }
                Some("Target.detachedFromTarget") => {
                    let session = text("/params/sessionId");
                    self.sessions.retain(|_, (s, _)| *s != session);
                    if self.tab.as_ref().is_some_and(|t| t.session == session)
                        && let Some(mut tab) = self.tab.take()
                    {
                        let kept = tab.flush("its tab closed before its end");
                        self.keep(kept);
                    }
                }
                _ => {
                    let Some(tab) = self.tab.as_mut().filter(|t| {
                        message.get("sessionId").and_then(Value::as_str) == Some(&t.session)
                    }) else {
                        continue;
                    };
                    let done = tab.take(browser, &message)?;
                    self.keep(done);
                }
            }
        }
        Ok(())
    }
}

/// One request kept, as listed.
#[derive(Clone, Debug, Deserialize)]
pub struct Summary {
    /// Its number in the store, counting up.
    pub id: u64,
    /// When it was sent, in milliseconds since the Unix epoch.
    pub at: u64,
    /// The HTTP method.
    #[serde(default)]
    pub method: String,
    /// The address requested.
    #[serde(default)]
    pub url: String,
    /// The response's status, if one came.
    #[serde(default)]
    pub status: Option<u64>,
    /// What Chrome says it is for, such as `Document` or `XHR`.
    #[serde(default)]
    pub kind: String,
    /// Bytes of the body as Chrome gave it, before any was cut.
    #[serde(default)]
    pub body_size: u64,
    /// Why it failed, if it did.
    #[serde(default)]
    pub error: Option<String>,
    #[serde(skip)]
    segment: u64,
    #[serde(skip)]
    offset: u64,
    #[serde(skip)]
    len: u64,
}

/// What is kept: segments of JSON lines on disk, the oldest dropped past the most, and an index of them in memory,
/// read from disk when first needed.
pub struct Store {
    dir: PathBuf,
    max: u64,
    loaded: bool,
    /// Each segment's number and size, oldest first.
    segments: VecDeque<(u64, u64)>,
    index: VecDeque<Summary>,
    next: u64,
}

impl Store {
    /// A store in `dir`, keeping at most `max` bytes.
    pub fn new(dir: &Path, max: u64) -> Store {
        Store {
            dir: dir.to_owned(),
            max,
            loaded: false,
            segments: VecDeque::new(),
            index: VecDeque::new(),
            next: 1,
        }
    }

    fn path(&self, segment: u64) -> PathBuf {
        self.dir.join(format!("{segment:08}.jsonl"))
    }

    /// Reads the index from disk, once. A line cut short, as by a crash, is cut away.
    fn load(&mut self) -> Result<(), String> {
        if self.loaded {
            return Ok(());
        }
        // Only root reads what is kept: it holds cookies and bodies as sent.
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.dir)
            .map_err(|e| e.to_string())?;
        // A folder or segments left by another version, or made by hand, are made root's only too.
        fs::set_permissions(&self.dir, fs::Permissions::from_mode(0o700))
            .map_err(|e| e.to_string())?;
        let mut numbers: Vec<u64> = fs::read_dir(&self.dir)
            .map_err(|e| e.to_string())?
            .filter_map(|e| {
                e.ok()?
                    .file_name()
                    .to_str()?
                    .strip_suffix(".jsonl")?
                    .parse()
                    .ok()
            })
            .collect();
        numbers.sort_unstable();
        for segment in numbers {
            let path = self.path(segment);
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600))
                .map_err(|e| e.to_string())?;
            let file = fs::File::open(&path).map_err(|e| e.to_string())?;
            let mut reader = io::BufReader::new(file);
            let (mut offset, mut line) = (0u64, Vec::new());
            loop {
                line.clear();
                let read = reader
                    .read_until(b'\n', &mut line)
                    .map_err(|e| e.to_string())?;
                if read == 0 {
                    break;
                }
                if line.last() != Some(&b'\n') {
                    fs::OpenOptions::new()
                        .write(true)
                        .open(&path)
                        .and_then(|f| f.set_len(offset))
                        .map_err(|e| e.to_string())?;
                    break;
                }
                if let Ok(mut summary) = serde_json::from_slice::<Summary>(&line) {
                    (summary.segment, summary.offset, summary.len) = (segment, offset, read as u64);
                    self.next = self.next.max(summary.id + 1);
                    self.index.push_back(summary);
                }
                offset += read as u64;
            }
            self.segments.push_back((segment, offset));
        }
        self.loaded = true;
        Ok(())
    }

    /// Keeps `record`, numbered next; drops the oldest segments past the most.
    pub fn add(&mut self, mut record: Value) -> Result<u64, String> {
        self.load()?;
        let id = self.next;
        record["id"] = json!(id);
        let mut line = serde_json::to_vec(&record).map_err(|e| e.to_string())?;
        line.push(b'\n');
        let len = line.len() as u64;
        let segment = match self.segments.back() {
            Some(&(segment, size)) if size == 0 || size + len <= SEGMENT_MAX.min(self.max) => {
                segment
            }
            last => {
                let segment = last.map_or(1, |(s, _)| s + 1);
                self.segments.push_back((segment, 0));
                segment
            }
        };
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(self.path(segment))
            .map_err(|e| e.to_string())?;
        file.write_all(&line).map_err(|e| e.to_string())?;
        let offset = self.segments.back().map_or(0, |&(_, size)| size);
        if let Some(last) = self.segments.back_mut() {
            last.1 += len;
        }
        let mut summary: Summary = serde_json::from_slice(&line).map_err(|e| e.to_string())?;
        (summary.segment, summary.offset, summary.len) = (segment, offset, len);
        self.index.push_back(summary);
        self.next += 1;
        while self.size() > self.max && self.segments.len() > 1 {
            if let Some((oldest, _)) = self.segments.pop_front() {
                let _ = fs::remove_file(self.path(oldest));
                while self.index.front().is_some_and(|s| s.segment == oldest) {
                    self.index.pop_front();
                }
            }
        }
        Ok(id)
    }

    /// The bytes kept.
    pub fn size(&self) -> u64 {
        self.segments.iter().map(|(_, size)| size).sum()
    }

    /// The requests kept, oldest first.
    pub fn list(&mut self) -> Result<&VecDeque<Summary>, String> {
        self.load()?;
        Ok(&self.index)
    }

    /// Request `id` in full.
    pub fn get(&mut self, id: u64) -> Result<Value, String> {
        self.load()?;
        let at = self
            .index
            .binary_search_by_key(&id, |s| s.id)
            .map_err(|_| format!("no request n{id} is kept"))?;
        let s = &self.index[at];
        let mut file = fs::File::open(self.path(s.segment)).map_err(|e| e.to_string())?;
        file.seek(SeekFrom::Start(s.offset))
            .map_err(|e| e.to_string())?;
        let mut line = vec![0u8; usize::try_from(s.len).map_err(|e| e.to_string())?];
        file.read_exact(&mut line).map_err(|e| e.to_string())?;
        serde_json::from_slice(&line).map_err(|e| e.to_string())
    }
}

/// How long ago `at` was, from `now`, both in ms since the epoch.
fn ago(at: u64, now: u64) -> String {
    let s = now.saturating_sub(at) / 1000;
    match s {
        0..60 => format!("{s} s ago"),
        60..3600 => format!("{} min ago", s / 60),
        _ => format!("{} h ago", s / 3600),
    }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "a size shown to one decimal place"
)]
fn bytes(n: u64) -> String {
    match n {
        0..1024 => format!("{n} B"),
        1024..1_048_576 => format!("{:.1} KB", n as f64 / 1024.0),
        _ => format!("{:.1} MB", n as f64 / 1_048_576.0),
    }
}

/// One request as a line of the list.
pub fn line(s: &Summary, now: u64) -> String {
    let url: String = s.url.chars().take(URL_LISTED).collect();
    let status = s.status.map_or("-".to_owned(), |n| n.to_string());
    let kind = if s.kind.is_empty() { "?" } else { &s.kind };
    let mut line = format!(
        "n{} {} {status} {kind} {} {} {url}",
        s.id,
        s.method,
        bytes(s.body_size),
        ago(s.at, now)
    );
    if let Some(error) = &s.error {
        let _ = write!(line, " ({error})");
    }
    line
}

/// A record in full, its body from `from` for at most `most` characters: the text, and whether more of the body is
/// left out.
pub fn show(record: &Value, from: usize, most: usize, now: u64) -> (String, bool) {
    let text = |key: &str| record.get(key).and_then(Value::as_str).unwrap_or_default();
    let mut out = format!(
        "n{} {} {} ({}, {}, tab {})\n",
        record.get("id").and_then(Value::as_u64).unwrap_or(0),
        text("method"),
        text("url"),
        if text("kind").is_empty() {
            "?"
        } else {
            text("kind")
        },
        ago(record.get("at").and_then(Value::as_u64).unwrap_or(0), now),
        text("tab"),
    );
    let headers = |out: &mut String, key: &str, mark: &str| {
        if let Some(map) = record.get(key).and_then(Value::as_object) {
            for (name, value) in map {
                for v in value.as_str().unwrap_or_default().split('\n') {
                    let _ = writeln!(out, "{mark} {name}: {v}");
                }
            }
        }
    };
    headers(&mut out, "request_headers", ">");
    if let Some(post) = record.get("post_data").and_then(Value::as_str) {
        let _ = writeln!(out, "\n{post}");
    }
    out.push('\n');
    match record.get("status").and_then(Value::as_u64) {
        Some(status) => {
            let mut about: Vec<&str> = ["protocol", "remote", "mime"]
                .iter()
                .map(|k| text(k))
                .filter(|t| !t.is_empty())
                .collect();
            let size = format!(
                "{} body",
                bytes(record.get("body_size").and_then(Value::as_u64).unwrap_or(0))
            );
            about.push(&size);
            let _ = writeln!(
                out,
                "< {status} {} ({})",
                text("status_text"),
                about.join(", ")
            );
        }
        None => out.push_str("< no answer\n"),
    }
    headers(&mut out, "response_headers", "<");
    if let Some(error) = record.get("error").and_then(Value::as_str) {
        let _ = writeln!(out, "! {error}");
    }
    let body = text("body");
    let start = floor(body, from);
    let end = floor(body, start.saturating_add(most));
    let more = end < body.len() || record.get("body_cut") == Some(&Value::Bool(true));
    if !body.is_empty() {
        let base64 = if record.get("base64") == Some(&Value::Bool(true)) {
            " (base64)"
        } else {
            ""
        };
        let _ = writeln!(
            out,
            "\nbody{base64}, characters {start} to {end} of {}:",
            body.len()
        );
        out.push_str(&body[start..end]);
        out.push('\n');
    }
    (out, more)
}

/// The time now, in ms since the epoch.
pub fn now() -> u64 {
    now_ms()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::page::fake;

    fn dir(name: &str) -> PathBuf {
        let dir = std::path::Path::new("/tmp")
            .join(format!("android-harness-net-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    fn event(method: &str, params: Value) -> Value {
        let mut event = json!({ "method": method });
        event["params"] = params;
        event
    }

    /// Rounds of the recorder until the store keeps `n` requests, or 50 rounds.
    fn record(recorder: &mut Recorder, net: &Net, n: usize) {
        for _ in 0..50 {
            recorder.tick(Instant::now());
            if net.store().list().unwrap().len() >= n {
                return;
            }
        }
    }

    #[test]
    fn a_tab_s_traffic_is_kept_raw_from_the_tab_in_front_and_from_a_new_tab() {
        let chrome = fake::Chrome::default();
        {
            let mut s = chrome.0.borrow_mut();
            s.tabs = vec![("7".into(), "https://example.org/".into())];
            s.targets.insert("7".into(), ("H7".into(), "D".into()));
            s.events.insert("H8".into(), vec![
                event("Network.requestWillBeSent", json!({"requestId": "1", "type": "Fetch", "wallTime": 1000.0,
                    "request": {"method": "POST", "url": "https://example.org/api", "headers": {"Accept": "*/*"}, "hasPostData": true}})),
                event("Network.requestWillBeSentExtraInfo", json!({"requestId": "1", "headers": {"Accept": "*/*", "Cookie": "session=s3cret"}})),
                event("Network.responseReceived", json!({"requestId": "1", "type": "Fetch",
                    "response": {"url": "https://example.org/api", "status": 200, "statusText": "OK", "mimeType": "application/json", "headers": {}}})),
                event("Network.responseReceivedExtraInfo", json!({"requestId": "1", "headers": {"Set-Cookie": "a=1\nb=2"}})),
                event("Network.loadingFinished", json!({"requestId": "1", "encodedDataLength": 30})),
                // A redirect: its hop is kept apart, then the page it led to.
                event("Network.requestWillBeSent", json!({"requestId": "2", "type": "Document", "wallTime": 1001.0,
                    "request": {"method": "GET", "url": "http://example.org/", "headers": {}}})),
                event("Network.requestWillBeSent", json!({"requestId": "2", "type": "Document", "wallTime": 1001.5,
                    "redirectResponse": {"url": "http://example.org/", "status": 301, "statusText": "Moved", "headers": {"Location": "https://example.org/"}},
                    "request": {"method": "GET", "url": "https://example.org/", "headers": {}}})),
                event("Network.loadingFailed", json!({"requestId": "2", "errorText": "net::ERR_ABORTED", "canceled": true})),
                // The page's own answer, its end never told, as when the tab was reached as it loaded.
                event("Network.responseReceived", json!({"requestId": "3", "type": "Document",
                    "response": {"url": "https://example.org/page", "status": 200, "headers": {}}})),
            ]);
            s.bodies
                .insert("1".into(), ("{\"answer\": 42}".into(), false));
            s.posts.insert("1".into(), "name=tester".into());
        }
        let net = Net::new(&dir("traffic"), STORE_MAX, true);
        let mut recorder = Recorder::new(Box::new(chrome.clone()), net.clone());
        net.saw(true);
        recorder.tick(Instant::now());
        // Tabs opened once the recorder is on: held, the new one watched, the incognito one only let go.
        chrome.0.borrow_mut().opened =
            vec![("H8".into(), "D".into()), ("I9".into(), "INCOGNITO".into())];
        record(&mut recorder, &net, 3);
        let sent = chrome.0.borrow().sent.clone();
        assert!(sent.iter().all(page::allowed));
        let to = |method: &str| -> Vec<String> {
            sent.iter()
                .filter(|m| m["method"] == method)
                .filter_map(|m| m["to"].as_str().map(str::to_owned))
                .collect()
        };
        assert_eq!(
            to("Network.enable"),
            ["H7", "H8"],
            "the tab in front, then the new one; never the incognito one"
        );
        assert_eq!(to("Network.disable"), ["H7"]);
        assert_eq!(to("Runtime.runIfWaitingForDebugger"), ["H8", "I9"]);
        let mut store = net.store();
        // Each is kept as it ends: the redirect's hop and the failed page before the request waiting on its body.
        let listed: Vec<(u64, String, Option<u64>)> = store
            .list()
            .unwrap()
            .iter()
            .map(|s| (s.id, s.url.clone(), s.status))
            .collect();
        assert_eq!(
            listed,
            [
                (1, "http://example.org/".to_owned(), Some(301)),
                (2, "https://example.org/".to_owned(), None),
                (3, "https://example.org/api".to_owned(), Some(200)),
            ]
        );
        let api = store.get(3).unwrap();
        assert_eq!(api["request_headers"]["Cookie"], "session=s3cret");
        assert_eq!(api["post_data"], "name=tester");
        let (text, more) = show(&api, 0, 1 << 20, 1_000_000);
        assert!(!more);
        for part in [
            "POST https://example.org/api",
            "> Cookie: session=s3cret",
            "name=tester",
            "< 200 OK",
            "< Set-Cookie: a=1",
            "< Set-Cookie: b=2",
            "{\"answer\": 42}",
        ] {
            assert!(text.contains(part), "{part} in {text}");
        }
        let (part, more) = show(&api, 2, 4, 1_000_000);
        assert!(more && part.ends_with("answ\n"), "{part}");
        assert_eq!(
            store.get(2).unwrap()["error"],
            "net::ERR_ABORTED (canceled)"
        );
        assert_eq!(
            store.list().unwrap().len(),
            3,
            "the answer never ended is not kept yet"
        );
        drop(store);
        recorder.tick(Instant::now() + STALE);
        let page = net.store().get(4).unwrap();
        assert_eq!(
            (page["url"].as_str(), page["error"].as_str()),
            (
                Some("https://example.org/page"),
                Some("its end was not seen")
            )
        );
        // Chrome out of front: the recorder lets go of the tab and records nothing more.
        net.saw(false);
        let dials = chrome.0.borrow().dials;
        recorder.tick(Instant::now());
        recorder.tick(Instant::now());
        assert_eq!(chrome.0.borrow().dials, dials);
        assert!(net.state().starts_with("off"));
    }

    #[test]
    fn an_incognito_tab_in_front_or_chrome_behind_records_nothing() {
        let chrome = fake::Chrome::default();
        {
            let mut s = chrome.0.borrow_mut();
            s.tabs = vec![("7".into(), "https://example.org/".into())];
            s.targets
                .insert("7".into(), ("H7".into(), "INCOGNITO".into()));
        }
        let net = Net::new(&dir("incognito"), STORE_MAX, false);
        let mut recorder = Recorder::new(Box::new(chrome.clone()), net.clone());
        recorder.tick(Instant::now());
        assert_eq!(
            chrome.0.borrow().dials,
            0,
            "nothing is asked of Chrome until it is seen in front"
        );
        net.saw(true);
        recorder.tick(Instant::now());
        recorder.tick(Instant::now());
        assert!(
            chrome
                .0
                .borrow()
                .sent
                .iter()
                .all(|m| m["method"] != "Network.enable")
        );
        assert_eq!(net.state(), "off: the tab in front is incognito");
    }

    #[test]
    fn a_new_tab_is_held_until_watched_so_its_page_is_kept_whole_and_is_let_go_even_when_watching_fails()
     {
        let chrome = fake::Chrome::default();
        {
            let mut s = chrome.0.borrow_mut();
            s.opened = vec![("H8".into(), "D".into())];
            s.events.insert("H8".into(), vec![
                event("Network.requestWillBeSent", json!({"requestId": "D1", "type": "Document", "wallTime": 1000.0,
                    "request": {"method": "GET", "url": "https://example.org/listing", "headers": {}}})),
                event("Network.responseReceived", json!({"requestId": "D1", "type": "Document",
                    "response": {"url": "https://example.org/listing", "status": 200, "headers": {}}})),
                event("Network.loadingFinished", json!({"requestId": "D1", "encodedDataLength": 40})),
            ]);
            s.bodies.insert(
                "D1".into(),
                ("<script id=__NEXT_DATA__>{}</script>".into(), false),
            );
        }
        let net = Net::new(&dir("held"), STORE_MAX, false);
        let mut recorder = Recorder::new(Box::new(chrome.clone()), net.clone());
        net.saw(true);
        record(&mut recorder, &net, 1);
        let page = net.store().get(1).unwrap();
        assert_eq!(
            (page["method"].as_str(), page["body"].as_str()),
            (Some("GET"), Some("<script id=__NEXT_DATA__>{}</script>"))
        );
        let order: Vec<String> = chrome
            .0
            .borrow()
            .sent
            .iter()
            .filter(|m| m["to"] == "H8")
            .filter_map(|m| m["method"].as_str().map(str::to_owned))
            .collect();
        assert_eq!(
            order[..2],
            ["Network.enable", "Runtime.runIfWaitingForDebugger"],
            "watched before it is let go"
        );
        // Watching a tab that fails still lets it go.
        {
            let mut s = chrome.0.borrow_mut();
            s.refuse_watch = true;
            s.opened = vec![("H9".into(), "D".into())];
        }
        recorder.tick(Instant::now());
        assert_eq!(chrome.0.borrow().resumed, ["H8", "H9"]);
    }

    #[test]
    fn a_stop_keeps_what_was_answered_and_closes_the_connection_which_lets_go_of_chrome() {
        let chrome = fake::Chrome::default();
        {
            let mut s = chrome.0.borrow_mut();
            s.opened = vec![("H8".into(), "D".into())];
            s.events.insert("H8".into(), vec![
                event("Network.requestWillBeSent", json!({"requestId": "1", "type": "XHR", "wallTime": 1000.0,
                    "request": {"method": "GET", "url": "https://example.org/slow", "headers": {}}})),
                event("Network.responseReceived", json!({"requestId": "1", "type": "XHR",
                    "response": {"url": "https://example.org/slow", "status": 200, "headers": {}}})),
            ]);
        }
        let net = Net::new(&dir("stop"), STORE_MAX, false);
        let mut recorder = Recorder::new(Box::new(chrome.clone()), net.clone());
        net.saw(true);
        for _ in 0..5 {
            recorder.tick(Instant::now());
        }
        assert!(net.store().list().unwrap().is_empty(), "nothing ended yet");
        let stopper = {
            let net = net.clone();
            std::thread::spawn(move || net.stop())
        };
        while recorder.tick(Instant::now()).is_some() {}
        assert!(stopper.join().unwrap(), "the stop waited for the recorder");
        assert_eq!(
            net.store().get(1).unwrap()["error"],
            "the recorder stopped before its end"
        );
        let s = chrome.0.borrow();
        assert_eq!(s.closed, s.dials, "every connection closed");
    }

    #[test]
    fn the_store_drops_its_oldest_past_its_most_and_numbers_on_when_reopened() {
        let dir = dir("store");
        let big = "x".repeat(400);
        let mut store = Store::new(&dir, 2000);
        for i in 0..12 {
            store
                .add(json!({"at": i, "url": format!("https://example.org/{i}"), "body": big}))
                .unwrap();
        }
        let ids: Vec<u64> = store.list().unwrap().iter().map(|s| s.id).collect();
        assert!(
            store.size() <= 2000 && ids.len() < 12 && ids.last() == Some(&12),
            "{ids:?}"
        );
        assert!(store.get(1).is_err());
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir), 0o700);
        assert!(
            fs::read_dir(&dir)
                .unwrap()
                .all(|e| mode(&e.unwrap().path()) == 0o600)
        );
        // A line cut short by a crash is dropped when the store is read again; numbering goes on.
        let last = fs::read_dir(&dir)
            .unwrap()
            .filter_map(std::result::Result::ok)
            .map(|e| e.path())
            .max()
            .unwrap();
        fs::OpenOptions::new()
            .append(true)
            .open(&last)
            .unwrap()
            .write_all(b"{\"id\": 13, \"at\"")
            .unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&last, fs::Permissions::from_mode(0o644)).unwrap();
        let mut again = Store::new(&dir, 2000);
        let reread: Vec<u64> = again.list().unwrap().iter().map(|s| s.id).collect();
        assert_eq!(reread, ids);
        assert_eq!(
            (mode(&dir), mode(&last)),
            (0o700, 0o600),
            "made root's only again"
        );
        assert_eq!(again.add(json!({"at": 0, "url": "u"})).unwrap(), 13);
        assert_eq!(again.get(13).unwrap()["url"], "u");
        assert_eq!(again.get(12).unwrap()["body"], big);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn headers_that_carry_credentials_are_hidden_whatever_their_case() {
        let mut record = json!({
            "request_headers": {"cookie": "session=s3cret", "Authorization": "Bearer t0ken", "Accept": "*/*"},
            "response_headers": {"Set-Cookie": "a=1", "PROXY-AUTHORIZATION": "Basic x", "Content-Type": "text/html"},
        });
        hide_secrets(&mut record);
        let text = record.to_string();
        for secret in ["s3cret", "t0ken", "a=1", "Basic x"] {
            assert!(!text.contains(secret), "{secret} in {text}");
        }
        assert_eq!(record["request_headers"]["cookie"], HIDDEN);
        assert_eq!(record["request_headers"]["Accept"], "*/*");
        assert_eq!(record["response_headers"]["Content-Type"], "text/html");
    }
}
