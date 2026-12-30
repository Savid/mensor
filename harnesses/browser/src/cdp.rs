//! A small client of CDP, the protocol Chrome's developer tools speak, over the pipe a browser started with
//! `--remote-debugging-pipe` reads on fd 3 and writes on fd 4, each message ending in a NUL byte.
//!
//! Each request is a struct that names its method and the shape of its answer ([`Method`]). The client numbers the
//! requests and matches each answer to its request. Every event goes first to the hook, on the reader thread, so what
//! the hook keeps is up to date before anyone else sees the event, then to whoever subscribed. Two threads carry the pipe: a writer, fed by a channel so a request never blocks on a full
//! pipe, and a reader, which blocks in `read`. Neither wakes while the browser is quiet.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::secret::Secrets;

/// How long a request waits for its answer.
pub(crate) const ANSWER: Duration = Duration::from_mins(1);

/// The largest message read from the pipe. A full-page screenshot is the largest a browser sends.
const MAX_MESSAGE: usize = 64 * 1024 * 1024;

/// Bytes read from the pipe at a time.
const CHUNK: usize = 64 * 1024;

/// How long a closed pipe waits for the browser's exit to be told instead: past the last words `launch` waits for.
const EXITING: Duration = Duration::from_millis(500);

/// One CDP request: its parameters, its method's name, and what it answers.
pub(crate) trait Method: Serialize {
    /// Such as `Page.navigate`.
    const NAME: &'static str;
    /// The answer's `result`.
    type Response: DeserializeOwned;
}

/// Something the browser said of its own accord.
#[derive(Clone, Debug)]
pub(crate) struct Event {
    pub(crate) method: String,
    /// The session it came from, or `None` for the browser's own.
    pub(crate) session: Option<String>,
    pub(crate) params: Value,
}

pub(crate) type Answer = Result<Value, String>;

/// Takes each event on the reader thread, before any subscriber sees it, and `None` once the browser is gone. It
/// must not wait for the browser: it may send requests with [`Client::post`] only.
pub(crate) type Hook = dyn Fn(&Client, Option<&Event>) + Send + Sync;

/// What a subscription receives.
#[derive(Debug)]
pub(crate) enum Got {
    Event(Event),
    /// The answer to a request sent with [`Client::send_into`], by its id.
    Answer(u64, Answer),
    /// The browser is gone.
    Gone,
}

struct Inner {
    /// Requests for the writer thread; `None` once the browser is gone.
    out: Mutex<Option<Sender<Vec<u8>>>>,
    /// Where each request's answer goes.
    waiting: Mutex<HashMap<u64, Sender<Got>>>,
    next: AtomicU64,
    /// What sees every event first; `None` once the browser is gone, when it is called once more with `None`.
    hook: Mutex<Option<Arc<Hook>>>,
    listeners: Mutex<Vec<(u64, Sender<Got>)>>,
    gone: Mutex<Option<String>>,
    /// Blanked in all the browser says, before anyone sees it, or a part of it.
    secrets: Arc<Secrets>,
}

/// A connection to one browser. Clones share it.
#[derive(Clone)]
pub(crate) struct Client {
    inner: Arc<Inner>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Envelope<'a, P> {
    id: u64,
    method: &'static str,
    params: &'a P,
    #[serde(skip_serializing_if = "Option::is_none")]
    session_id: Option<&'a str>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Incoming {
    id: Option<u64>,
    result: Option<Value>,
    error: Option<Failure>,
    method: Option<String>,
    params: Option<Value>,
    session_id: Option<String>,
}

#[derive(Deserialize)]
struct Failure {
    message: String,
    #[serde(default)]
    data: Option<String>,
}

/// Events from the moment of subscribing, none dropped, until the subscription is dropped, and the answers to
/// requests sent into it.
pub(crate) struct Events {
    id: u64,
    sender: Sender<Got>,
    receiver: Receiver<Got>,
    client: Client,
}

impl Events {
    /// The next event or answer, waiting until `until` at the latest. `None` when time is up or the browser is
    /// gone.
    pub(crate) fn next(&self, until: Instant) -> Option<Got> {
        if self.client.gone().is_some() {
            return self
                .receiver
                .try_recv()
                .ok()
                .filter(|got| !matches!(got, Got::Gone));
        }
        let left = until.saturating_duration_since(Instant::now());
        match self.receiver.recv_timeout(left) {
            Ok(Got::Gone) | Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => None,
            Ok(got) => Some(got),
        }
    }

    /// The next event, passing over answers, waiting until `until` at the latest.
    pub(crate) fn next_event(&self, until: Instant) -> Option<Event> {
        loop {
            match self.next(until)? {
                Got::Event(event) => return Some(event),
                Got::Answer(..) | Got::Gone => {}
            }
        }
    }
}

impl Drop for Events {
    fn drop(&mut self) {
        lock(&self.client.inner.listeners).retain(|(id, _)| *id != self.id);
    }
}

impl Client {
    /// A client whose requests go to the returned receiver, as bytes without their NUL, and whose every event goes
    /// first to `hook`, all with `secrets` blanked.
    pub(crate) fn new(hook: Arc<Hook>, secrets: Arc<Secrets>) -> (Client, Receiver<Vec<u8>>) {
        let (out, requests) = mpsc::channel();
        let client = Client {
            inner: Arc::new(Inner {
                out: Mutex::new(Some(out)),
                waiting: Mutex::default(),
                next: AtomicU64::new(1),
                hook: Mutex::new(Some(hook)),
                listeners: Mutex::default(),
                gone: Mutex::default(),
                secrets,
            }),
        };
        (client, requests)
    }

    fn write<M: Method>(&self, id: u64, session: Option<&str>, params: &M) -> Result<(), String> {
        let bytes = serde_json::to_vec(&Envelope {
            id,
            method: M::NAME,
            params,
            session_id: session,
        })
        .map_err(|e| format!("{} could not be written: {e}", M::NAME))?;
        let out = lock(&self.inner.out);
        match out.as_ref().map(|out| out.send(bytes)) {
            Some(Ok(())) => Ok(()),
            _ => Err(self
                .gone()
                .unwrap_or_else(|| "the browser is gone".to_owned())),
        }
    }

    /// Sends a request, to a session or to the browser, and waits for its answer.
    pub(crate) fn send<M: Method>(
        &self,
        session: Option<&str>,
        params: &M,
    ) -> Result<M::Response, String> {
        self.send_within(session, params, ANSWER)
    }

    /// [`Client::send`], waiting at most `wait` for the answer.
    pub(crate) fn send_within<M: Method>(
        &self,
        session: Option<&str>,
        params: &M,
        wait: Duration,
    ) -> Result<M::Response, String> {
        let (tell, answer) = mpsc::channel();
        let id = self.ask(session, params, tell)?;
        match answer.recv_timeout(wait) {
            Ok(Got::Answer(_, answer)) => decode::<M>(answer),
            Ok(_) | Err(RecvTimeoutError::Disconnected) => Err(self
                .gone()
                .unwrap_or_else(|| "the browser is gone".to_owned())),
            Err(RecvTimeoutError::Timeout) => {
                lock(&self.inner.waiting).remove(&id);
                Err(format!("the browser did not answer {} in time", M::NAME))
            }
        }
    }

    /// Sends a request whose answer comes to `events`, among the events, and gives its id.
    pub(crate) fn send_into<M: Method>(
        &self,
        session: Option<&str>,
        params: &M,
        events: &Events,
    ) -> Result<u64, String> {
        self.ask(session, params, events.sender.clone())
    }

    /// Sends a request whose answer goes to `tell`.
    fn ask<M: Method>(
        &self,
        session: Option<&str>,
        params: &M,
        tell: Sender<Got>,
    ) -> Result<u64, String> {
        let id = self.inner.next.fetch_add(1, Ordering::Relaxed);
        lock(&self.inner.waiting).insert(id, tell);
        if let Some(why) = self.gone() {
            lock(&self.inner.waiting).remove(&id);
            return Err(why);
        }
        if let Err(why) = self.write(id, session, params) {
            lock(&self.inner.waiting).remove(&id);
            return Err(why);
        }
        Ok(id)
    }

    /// Sends a request and does not wait for its answer, which is dropped when it comes.
    pub(crate) fn post<M: Method>(&self, session: Option<&str>, params: &M) {
        let id = self.inner.next.fetch_add(1, Ordering::Relaxed);
        let _ = self.write(id, session, params);
    }

    /// Every event from now on.
    pub(crate) fn subscribe(&self) -> Events {
        let id = self.inner.next.fetch_add(1, Ordering::Relaxed);
        let (sender, receiver) = mpsc::channel();
        if self.gone().is_none() {
            lock(&self.inner.listeners).push((id, sender.clone()));
        }
        Events {
            id,
            sender,
            receiver,
            client: self.clone(),
        }
    }

    /// Why the browser can no longer be reached, if it cannot.
    pub(crate) fn gone(&self) -> Option<String> {
        lock(&self.inner.gone).clone()
    }

    /// `text`, of the browser's, as anyone may see it.
    pub(crate) fn blank(&self, text: String) -> String {
        self.inner.secrets.blank(text)
    }

    /// Takes one message from the browser.
    pub(crate) fn receive(&self, bytes: &[u8]) {
        let read = serde_json::from_slice::<Incoming>(bytes)
            .or_else(|_| serde_json::from_slice(&whole_characters(bytes)));
        let mut incoming = match (read, id_of(bytes)) {
            (Ok(incoming), _) => incoming,
            // Whoever asked is told, not left to wait.
            (Err(why), Some(id)) => Incoming {
                id: Some(id),
                error: Some(Failure {
                    message: format!("the answer could not be read: {why}"),
                    data: None,
                }),
                ..Incoming::default()
            },
            (Err(_), None) => return,
        };
        let said = [&mut incoming.result, &mut incoming.params];
        for said in said.into_iter().flatten() {
            self.inner.secrets.blank_in(said);
        }
        if let Some(id) = incoming.id {
            let Some(tell) = lock(&self.inner.waiting).remove(&id) else {
                return;
            };
            let answer = match incoming.error {
                Some(failure) => Err(match failure.data {
                    Some(data) => self.blank(format!("{} ({data})", failure.message)),
                    None => self.blank(failure.message),
                }),
                None => Ok(incoming.result.unwrap_or(Value::Null)),
            };
            let _ = tell.send(Got::Answer(id, answer));
        } else if let Some(method) = incoming.method {
            let event = Event {
                method,
                session: incoming.session_id,
                params: incoming.params.unwrap_or(Value::Null),
            };
            let hook = lock(&self.inner.hook).clone();
            if let Some(hook) = hook {
                hook(self, Some(&event));
            }
            lock(&self.inner.listeners)
                .retain(|(_, listener)| listener.send(Got::Event(event.clone())).is_ok());
        }
    }

    /// Fails every request still waiting, and every later one, with `why`; ends the writer, the hook and every
    /// subscription.
    pub(crate) fn close(&self, why: &str) {
        {
            let mut gone = lock(&self.inner.gone);
            if gone.is_none() {
                *gone = Some(why.to_owned());
            }
        }
        lock(&self.inner.out).take();
        let hook = lock(&self.inner.hook).take();
        if let Some(hook) = hook {
            hook(self, None);
        }
        for (_, listener) in lock(&self.inner.listeners).drain(..) {
            let _ = listener.send(Got::Gone);
        }
        for (id, tell) in lock(&self.inner.waiting).drain() {
            let _ = tell.send(Got::Answer(id, Err(why.to_owned())));
        }
    }
}

/// Splits a stream of bytes into NUL-ended messages. Each byte is looked at once, however the messages are cut
/// into reads.
#[derive(Default)]
pub(crate) struct Framer {
    buffer: Vec<u8>,
    /// Inside a message past the limit, whose rest is passed over.
    over: bool,
}

impl Framer {
    /// Takes `bytes`, and gives each message they end to `each`. One that grows past the limit is given as an error
    /// of its request, and the rest of it is passed over.
    pub(crate) fn push(&mut self, bytes: &[u8], mut each: impl FnMut(&[u8])) {
        let mut start = 0;
        let mut scan = self.buffer.len();
        self.buffer.extend_from_slice(bytes);
        while let Some(at) = self
            .buffer
            .get(scan..)
            .and_then(|rest| rest.iter().position(|&b| b == 0))
        {
            let end = scan + at;
            if let Some(message) = self.buffer.get(start..end)
                && !std::mem::take(&mut self.over)
            {
                each(message);
            }
            start = end + 1;
            scan = start;
        }
        self.buffer.drain(..start);
        if self.over {
            self.buffer.clear();
        } else if self.buffer.len() > MAX_MESSAGE {
            if let Some(id) = id_of(&self.buffer) {
                let error =
                    json!({"id": id, "error": {"message": "the answer is too large to read"}});
                each(error.to_string().as_bytes());
            }
            self.over = true;
            self.buffer = Vec::new();
        }
    }
}

/// The id of the request `answer` is to, which it begins with.
fn id_of(answer: &[u8]) -> Option<u64> {
    let digits = answer.strip_prefix(b"{\"id\":")?;
    let end = digits.iter().position(|byte| !byte.is_ascii_digit())?;
    std::str::from_utf8(&digits[..end]).ok()?.parse().ok()
}

/// `json` with each half of a character that stands alone made U+FFFD. A page's script may cut a string inside an emoji,
/// and the browser writes the half that is left as an escape no string here can hold.
fn whole_characters(json: &[u8]) -> Vec<u8> {
    let unit = |at: usize| {
        let digits = json.get(at..at + 6)?.strip_prefix(b"\\u")?;
        u16::from_str_radix(std::str::from_utf8(digits).ok()?, 16).ok()
    };
    let mut out = Vec::with_capacity(json.len());
    let mut at = 0;
    while at < json.len() {
        let long = match (unit(at), unit(at + 6)) {
            (Some(0xd800..=0xdbff), Some(0xdc00..=0xdfff)) => 12,
            (Some(0xd800..=0xdfff), _) => {
                out.extend_from_slice(b"\\ufffd");
                at += 6;
                continue;
            }
            _ if json[at] == b'\\' => 2,
            _ => 1,
        };
        let end = json.len().min(at + long);
        out.extend_from_slice(&json[at..end]);
        at = end;
    }
    out
}

/// Carries CDP over a pipe: each request from `requests` is written to `to` with its NUL, and every message read
/// from `from` goes to `client`. The reader closes the client when the pipe ends.
pub(crate) fn over_pipe(
    client: &Client,
    requests: Receiver<Vec<u8>>,
    mut to: impl Write + Send + 'static,
    mut from: impl Read + Send + 'static,
) -> Result<(), String> {
    std::thread::Builder::new()
        .name("cdp-writer".to_owned())
        .spawn(move || {
            for mut bytes in requests {
                bytes.push(0);
                if to.write_all(&bytes).and_then(|()| to.flush()).is_err() {
                    break;
                }
            }
        })
        .map_err(|e| format!("no thread for the browser's pipe: {e}"))?;
    let reading = client.clone();
    std::thread::Builder::new()
        .name("cdp-reader".to_owned())
        .spawn(move || {
            let mut framer = Framer::default();
            let mut chunk = vec![0u8; CHUNK];
            loop {
                let read = match from.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(read) => read,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                };
                let bytes = chunk.get(..read).unwrap_or_default();
                framer.push(bytes, |message| reading.receive(message));
            }
            // A browser that exits closes its pipe first: what watches it says how it exited, and its last words.
            std::thread::sleep(EXITING);
            reading.close("the browser closed its pipe");
        })
        .map_err(|e| format!("no thread for the browser's pipe: {e}"))?;
    Ok(())
}

/// The typed answer to `M`, from its raw answer.
pub(crate) fn decode<M: Method>(answer: Answer) -> Result<M::Response, String> {
    let value = answer.map_err(|e| format!("{}: {e}", M::NAME))?;
    serde_json::from_value(value)
        .map_err(|e| format!("the answer to {} was not understood: {e}", M::NAME))
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader};
    use std::os::unix::net::UnixStream;

    use super::*;
    use crate::methods::{Empty, Enable, Navigate};

    /// A client whose hook passes every event on, in order.
    fn client() -> (Client, Receiver<Vec<u8>>, Receiver<Event>) {
        let (tell, all) = mpsc::channel();
        let hook = move |_: &Client, event: Option<&Event>| {
            if let Some(event) = event {
                let _ = tell.send(event.clone());
            }
        };
        let (client, requests) = Client::new(Arc::new(hook), Arc::default());
        (client, requests, all)
    }

    fn later(seconds: u64) -> Instant {
        Instant::now() + Duration::from_secs(seconds)
    }

    #[test]
    fn answers_find_their_requests_and_events_reach_every_listener() {
        let (client, requests, all) = client();
        let events = client.subscribe();
        let asking = client.clone();
        let asked = std::thread::spawn(move || {
            asking.send(
                Some("S1"),
                &Navigate {
                    url: "https://example.org/",
                },
            )
        });
        let request: Value = serde_json::from_slice(&requests.recv().unwrap()).unwrap();
        assert_eq!(request["method"], "Page.navigate");
        assert_eq!(request["sessionId"], "S1");
        assert_eq!(request["params"]["url"], "https://example.org/");
        let id = request["id"].as_u64().unwrap();
        client.receive(
            br#"{"method":"Page.loadEventFired","sessionId":"S1","params":{"timestamp":1}}"#,
        );
        client.receive(
            format!(r#"{{"id":{id},"result":{{"frameId":"F","loaderId":"L"}}}}"#).as_bytes(),
        );
        let answer = asked.join().unwrap().unwrap();
        assert_eq!(answer.loader_id.as_deref(), Some("L"));
        assert_eq!(all.recv().unwrap().method, "Page.loadEventFired");
        assert_eq!(
            events.next_event(later(5)).unwrap().session.as_deref(),
            Some("S1")
        );
        // An answer can come among the events.
        let id = client.send_into(None, &Enable {}, &events).unwrap();
        requests.recv().unwrap();
        client.receive(format!(r#"{{"id":{id},"result":{{}}}}"#).as_bytes());
        assert!(matches!(events.next(later(5)), Some(Got::Answer(got, Ok(_))) if got == id));
    }

    #[test]
    fn an_error_answer_and_a_closed_browser_fail_their_requests() {
        let (client, requests, _all) = client();
        let asking = client.clone();
        let asked = std::thread::spawn(move || asking.send(None, &Enable {}));
        let request: Value = serde_json::from_slice(&requests.recv().unwrap()).unwrap();
        let id = request["id"].as_u64().unwrap();
        client.receive(
            format!(r#"{{"id":{id},"error":{{"code":-32000,"message":"No"}}}}"#).as_bytes(),
        );
        assert_eq!(asked.join().unwrap().unwrap_err(), "Page.enable: No");

        let asking = client.clone();
        let asked = std::thread::spawn(move || asking.send(None, &Enable {}));
        requests.recv().unwrap();
        let events = client.subscribe();
        client.close("the browser exited");
        assert_eq!(
            asked.join().unwrap().unwrap_err(),
            "Page.enable: the browser exited"
        );
        let after: Result<Empty, String> = client.send(None, &Enable {});
        assert_eq!(after.unwrap_err(), "the browser exited");
        // A subscription ends at once, not at its deadline.
        let started = Instant::now();
        assert!(events.next(later(30)).is_none());
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn an_answer_with_half_a_character_is_read_and_one_too_deep_is_an_error() {
        let (client, requests, _all) = client();
        let ask = |answer: &str| {
            let events = client.subscribe();
            let id = client.send_into(None, &Enable {}, &events).unwrap();
            requests.recv().unwrap();
            client.receive(format!("{{\"id\":{id},\"result\":{answer}}}").as_bytes());
            match events.next(later(5)) {
                Some(Got::Answer(_, answer)) => answer,
                other => panic!("{other:?}"),
            }
        };
        // The backslash before the last `u` is itself escaped.
        assert_eq!(
            ask(r#""\ud83d… \ud83d\ude00 \ude00\ud83d\n \\ud83d""#),
            Ok(json!("\u{fffd}… 😀 \u{fffd}\u{fffd}\n \\ud83d"))
        );
        let deep = format!("{}{}", "[".repeat(500), "]".repeat(500));
        assert!(ask(&deep).unwrap_err().contains("could not be read"));
    }

    #[test]
    fn a_pipe_carries_requests_out_and_events_in() {
        let (client, requests, all) = client();
        let (ours, theirs) = UnixStream::pair().unwrap();
        over_pipe(&client, requests, ours.try_clone().unwrap(), ours).unwrap();
        let mut their_write = theirs.try_clone().unwrap();
        their_write
            .write_all(b"{\"method\":\"A.b\",\"params\":{}}\0{\"method\":\"C.d\"")
            .unwrap();
        their_write.write_all(b",\"params\":{}}\0").unwrap();
        assert_eq!(all.recv().unwrap().method, "A.b");
        assert_eq!(all.recv().unwrap().method, "C.d");
        client.post(None, &Enable {});
        let mut line = Vec::new();
        BufReader::new(theirs).read_until(0, &mut line).unwrap();
        assert_eq!(line.last(), Some(&0));
        assert!(String::from_utf8_lossy(&line).contains("\"Page.enable\""));
        // The pipe ends: so does the client.
        drop(their_write);
        assert!(all.recv().is_err());
        assert_eq!(
            client.gone().as_deref(),
            Some("the browser closed its pipe")
        );
    }

    #[test]
    fn a_large_message_and_many_small_ones_are_read_in_linear_time() {
        let mut framer = Framer::default();
        let started = Instant::now();
        let big = format!("{{\"data\":\"{}\"}}\0", "x".repeat(24 * 1024 * 1024));
        let small = "{\"method\":\"Small.one\"}\0".repeat(2000);
        let mut count = 0;
        for chunk in big
            .as_bytes()
            .chunks(4096)
            .chain(small.as_bytes().chunks(4096))
        {
            framer.push(chunk, |_| count += 1);
        }
        assert_eq!(count, 2001);
        // Scanning the whole buffer on each read took minutes for this.
        assert!(started.elapsed() < Duration::from_secs(20));
    }
}
