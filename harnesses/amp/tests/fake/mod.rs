//! A fake of Amp's Threads API on a loopback port: the endpoints the harness uses, threads held in memory, every
//! request recorded, and failures and delays given on demand.

use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Read, Write as _};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde_json::{Value, json};

/// How long the report of a thread takes to the one that started it.
pub(crate) const REPORT: Duration = Duration::from_millis(100);

#[derive(Debug, Clone)]
pub(crate) struct Request {
    pub method: String,
    pub path: String,
    pub auth: String,
    pub body: Value,
}

#[derive(Debug, Clone)]
pub(crate) struct Thread {
    pub id: String,
    pub labels: Vec<String>,
    /// What its agent does, as the live list says at once.
    pub state: Option<(String, String)>,
    /// What the metadata says instead, while it trails.
    pub trails: Option<(String, String)>,
    pub messages: Vec<Value>,
    pub body: Value,
    pub created: String,
    pub archived: bool,
}

/// What a request gets instead of its answer.
pub(crate) enum Trouble {
    /// A successful response with a chosen body, including a page that changes between passes.
    Page(Value),
    /// This status and error, with nothing done.
    Status(u16, String),
    /// Done, then the connection closed with no answer.
    Lost,
    /// Done, then answered chunked, past the harness's bound.
    Huge,
    /// Answered with a length past the harness's bound, which `curl` refuses before reading it.
    Big,
}

#[derive(Default)]
pub(crate) struct State {
    pub threads: Vec<Thread>,
    pub requests: Vec<Request>,
    /// For a route, `METHOD path-suffix` such as `POST /threads`, what its next request gets.
    pub trouble: Vec<(&'static str, Trouble)>,
    /// How long a route's requests wait before their answer.
    pub delay: Option<(&'static str, Duration)>,
    /// Threads that the plain list misses, as those past its first page.
    pub unlisted: Vec<&'static str>,
    /// The most items a page holds, below what a request asks.
    pub page: Option<usize>,
    /// For a route, what happens once its next request is answered: a helper starts, a report wakes a thread.
    pub then: Vec<(&'static str, Event)>,
}

pub(crate) type Event = Box<dyn FnOnce(&mut State) + Send>;

impl State {
    pub(crate) fn thread(&mut self, id: &str) -> &mut Thread {
        self.threads.iter_mut().find(|t| t.id == id).unwrap()
    }

    /// A message starts a turn of `id`, as the report of a thread it started does.
    pub(crate) fn wake(&mut self, id: &str, text: &str) {
        let t = self.thread(id);
        t.messages
            .push(json!({"role": "user", "content": text, "createdAt": now()}));
        t.state = Some(("working".into(), now()));
    }
}

fn matches(route: &str, method: &str, path: &str) -> bool {
    route
        .split_once(' ')
        .is_some_and(|(m, suffix)| m == method && path.ends_with(suffix))
}

pub(crate) struct Fake {
    pub url: String,
    state: Arc<Mutex<State>>,
}

impl Fake {
    pub(crate) fn start() -> Fake {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!(
            "http://127.0.0.1:{}/api/v2",
            listener.local_addr().unwrap().port()
        );
        let state = Arc::new(Mutex::new(State::default()));
        let shared = Arc::clone(&state);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let shared = Arc::clone(&shared);
                std::thread::spawn(move || serve(stream, &shared));
            }
        });
        Fake { url, state }
    }

    pub(crate) fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    /// The next request on `route` gets `trouble`.
    pub(crate) fn fail(&self, route: &'static str, trouble: Trouble) {
        self.state().trouble.push((route, trouble));
    }

    /// `event` happens once the next request on `route` is answered.
    pub(crate) fn then(
        &self,
        route: &'static str,
        event: impl FnOnce(&mut State) + Send + 'static,
    ) {
        self.state().then.push((route, Box::new(event)));
    }

    pub(crate) fn origin(&self) -> &str {
        self.url.strip_suffix("/api/v2").unwrap()
    }

    pub(crate) fn creates(&self) -> usize {
        self.state()
            .requests
            .iter()
            .filter(|r| r.method == "POST" && r.path == "/threads")
            .count()
    }

    /// The agent answers `thread`'s last message with `text` and goes idle, reporting now. A moment later its report wakes
    /// the thread that started it.
    pub(crate) fn answer(&self, thread: &str, text: &str) {
        self.answer_at(thread, text, &now());
    }

    pub(crate) fn answer_at(&self, thread: &str, text: &str, at: &str) {
        let mut state = self.state();
        let t = state.threads.iter_mut().find(|t| t.id == thread).unwrap();
        let n = t.messages.len();
        t.messages.push(
            json!({"messageID": format!("M-reply{n}"), "role": "assistant", "createdAt": at,
            "content": [{"type": "thinking", "thinking": "hm"}, {"type": "text", "text": text}]}),
        );
        t.state = Some(("idle".into(), at.into()));
        let above = t.body["parentThreadID"].as_str().map(str::to_owned);
        let has = |id: &String| state.threads.iter().any(|t| t.id == *id && !t.archived);
        if let Some(above) = above.filter(has) {
            let (state, report) = (Arc::clone(&self.state), text.to_owned());
            std::thread::spawn(move || {
                std::thread::sleep(REPORT);
                let mut state = state.lock().unwrap();
                if state.threads.iter().any(|t| t.id == above) {
                    state.wake(&above, &report);
                }
            });
        }
    }

    /// The agent is mid-turn: it said something and ran a tool, and someone else wrote to the thread meanwhile.
    pub(crate) fn progress(&self, thread: &str) {
        let mut state = self.state();
        let t = state.threads.iter_mut().find(|t| t.id == thread).unwrap();
        let n = t.messages.len();
        t.messages.extend([
            json!({"messageID": format!("M-p{n}a"), "role": "assistant",
                "content": [{"type": "text", "text": "On it."}, {"type": "tool_use", "name": "Bash"}]}),
            json!({"messageID": format!("M-p{n}b"), "role": "user", "content": [{"type": "tool_result", "content": "ok"}]}),
            json!({"messageID": format!("M-p{n}c"), "role": "user", "content": "also update the docs"}),
        ]);
    }

    /// `thread` reports `state` as of `at`.
    pub(crate) fn report(&self, thread: &str, state: &str, at: &str) {
        let mut s = self.state();
        let t = s.threads.iter_mut().find(|t| t.id == thread).unwrap();
        t.state = Some((state.into(), at.into()));
    }

    pub(crate) fn messages(&self, thread: &str) -> Vec<Value> {
        self.state()
            .threads
            .iter()
            .find(|t| t.id == thread)
            .unwrap()
            .messages
            .clone()
    }
}

pub(crate) fn now() -> String {
    let out = std::process::Command::new("date")
        .args(["-u", "+%Y-%m-%dT%H:%M:%S.%3NZ"])
        .output()
        .unwrap();
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

/// A request's `Content-Length` and `Authorization`.
fn headers(reader: &mut impl BufRead) -> (usize, String) {
    let (mut length, mut auth) = (0, String::new());
    loop {
        let mut header = String::new();
        reader.read_line(&mut header).unwrap();
        let header = header.trim_end();
        if header.is_empty() {
            return (length, auth);
        }
        let (name, value) = header.split_once(':').unwrap();
        match name.to_ascii_lowercase().as_str() {
            "content-length" => length = value.trim().parse().unwrap(),
            "authorization" => value.trim().clone_into(&mut auth),
            _ => {}
        }
    }
}

fn serve(stream: TcpStream, state: &Mutex<State>) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let target = parts.next().unwrap_or_default().to_owned();
    let (length, auth) = headers(&mut reader);
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let (path, query) = target.split_once('?').unwrap_or((&target, ""));
    let path = path.strip_prefix("/api/v2").unwrap_or(path).to_owned();
    let delay = state
        .lock()
        .unwrap()
        .delay
        .filter(|(route, _)| matches(route, &method, &path));
    let mut s = state.lock().unwrap();
    s.requests.push(Request {
        method: method.clone(),
        path: path.clone(),
        auth,
        body: body.clone(),
    });
    let trouble = s
        .trouble
        .iter()
        .position(|(route, _)| matches(route, &method, &path))
        .map(|at| s.trouble.remove(at).1);
    let (status, answer) = match trouble {
        Some(Trouble::Page(value)) => (200, value),
        Some(Trouble::Status(code, error)) => (code, json!({"error": error})),
        Some(Trouble::Lost) => {
            let _ = route(&mut s, &method, &path, query, &body);
            return;
        }
        Some(Trouble::Huge) => {
            let _ = route(&mut s, &method, &path, query, &body);
            drop(s);
            let mut stream = stream;
            let chunk = vec![b' '; 1 << 20];
            let _ = write!(
                stream,
                "HTTP/1.1 200 X\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
            );
            for _ in 0..9 {
                let _ = write!(stream, "{:x}\r\n", chunk.len());
                let _ = stream.write_all(&chunk);
                let _ = write!(stream, "\r\n");
            }
            let _ = write!(stream, "2\r\n{{}}\r\n0\r\n\r\n");
            return;
        }
        Some(Trouble::Big) => {
            drop(s);
            let mut stream = stream;
            let _ = write!(
                stream,
                "HTTP/1.1 200 X\r\nContent-Type: application/json\r\nContent-Length: 9000000\r\nConnection: close\r\n\r\n"
            );
            return;
        }
        None if path.ends_with("/events") => {
            let text = snapshot(&s, &path);
            happen(&mut s, &method, &path);
            drop(s);
            std::thread::sleep(delay.map_or(Duration::ZERO, |(_, delay)| delay));
            let mut stream = stream;
            let _ = write!(
                stream,
                "HTTP/1.1 200 X\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{text}"
            );
            // As Amp's, the stream goes on after its snapshot, until its reader closes it.
            let _ = reader.read(&mut [0]);
            return;
        }
        None => route(&mut s, &method, &path, query, &body),
    };
    happen(&mut s, &method, &path);
    drop(s);
    if let Some((_, delay)) = delay {
        std::thread::sleep(delay);
    }
    let text = answer.to_string();
    let mut stream = stream;
    let _ = write!(
        stream,
        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
        text.len()
    );
}

/// The live list's first events. A thread is on it once its agent has reported.
fn snapshot(s: &State, path: &str) -> String {
    let mut text = String::new();
    if let Some(t) = s.threads.iter().find(|t| path.contains(&t.id)) {
        // As Amp does on every connect: a state from before, then the one now, with its error.
        for error in [Value::Null, t.body["error"].clone()] {
            let event = json!({"type": "agent_state", "state": "error", "error": error});
            let _ = write!(text, "data: {event}\n\n");
        }
        return text + "data: {\"type\":\"ready\"}\n\n";
    }
    for t in &s.threads {
        if let Some((state, at)) = &t.state {
            let thread = json!({"id": t.id, "archived": t.archived, "updatedAt": at, "unread": false,
                "agentState": {"state": state, "updatedAt": at}});
            let _ = write!(
                text,
                "data: {}\n\n",
                json!({"type": "thread", "thread": thread})
            );
        }
    }
    text + "data: {\"type\":\"ready\"}\n\n"
}

fn happen(s: &mut State, method: &str, path: &str) {
    if let Some(at) = (s.then.iter()).position(|(route, _)| matches(route, method, path)) {
        (s.then.remove(at).1)(s);
    }
}

fn meta(t: &Thread) -> Value {
    let mut m = json!({"id": t.id, "creatorUserID": "U-1", "labels": t.labels, "createdAt": t.created,
            "archived": t.archived});
    if let Some(parent) = t.body.get("parentThreadID") {
        m["parentThreadID"] = parent.clone();
    }
    let reported = t.state.as_ref().map_or("", |(_, at)| at);
    m["updatedAt"] = json!(reported.max(&t.created));
    if let Some((state, at)) = t.trails.as_ref().or(t.state.as_ref()) {
        m["agentState"] = json!({"state": state, "updatedAt": at});
    }
    m
}

fn page(items: &[Value], query: &str, cap: Option<usize>) -> (Vec<Value>, Option<String>) {
    let param = |name: &str| {
        query
            .split('&')
            .find_map(|kv| kv.strip_prefix(&format!("{name}=")))
    };
    let limit: usize = param("limit").map_or(50, |l| l.parse().unwrap());
    let limit = cap.map_or(limit, |c| c.min(limit));
    let from: usize = param("cursor").map_or(0, |c| c.trim_start_matches('c').parse().unwrap());
    let to = (from + limit).min(items.len());
    let next = (to < items.len()).then(|| format!("c{to}"));
    (items[from.min(to)..to].to_vec(), next)
}

fn route(s: &mut State, method: &str, path: &str, query: &str, body: &Value) -> (u16, Value) {
    let segments: Vec<&str> = path.trim_matches('/').split('/').collect();
    match (method, segments.as_slice()) {
        ("POST", ["threads"]) => {
            // Counted by creates, so a thread removed never frees its id.
            let made = s
                .requests
                .iter()
                .filter(|r| r.method == "POST" && r.path == "/threads")
                .count();
            let id = format!("T-fake{made}");
            let labels = body["labels"]
                .as_array()
                .unwrap()
                .iter()
                .map(|l| l.as_str().unwrap().to_owned())
                .collect();
            s.threads.push(Thread {
                id: id.clone(),
                labels,
                state: None,
                trails: None,
                messages: vec![
                    json!({"messageID": "M-first", "role": "user", "content": body["message"]}),
                ],
                body: body.clone(),
                created: now(),
                archived: false,
            });
            (
                201,
                json!({"thread": {"id": id, "url": format!("https://ampcode.com/threads/{id}"), "model": "m"}}),
            )
        }
        ("POST", ["threads", id, "interrupt"]) => {
            let Some(t) = s.threads.iter_mut().find(|t| t.id == *id) else {
                return (404, json!({"error": "no thread"}));
            };
            if t.archived {
                return (409, json!({"error": "archived"}));
            }
            let works = t.state.as_ref().is_some_and(|(state, _)| state != "idle");
            if works && t.body["stubborn"] != true {
                t.state = Some(("idle".into(), now()));
                if t.messages.last().is_some_and(|m| m["role"] == "assistant") {
                    t.messages.push(json!({"role": "user", "createdAt": now(),
                        "content": [{"type": "tool_result", "run": {"status": "cancelled"}}]}));
                }
            }
            (204, Value::Null)
        }
        ("PATCH", ["experimental", "threads", id]) => {
            let Some(t) = s.threads.iter_mut().find(|t| t.id == *id) else {
                return (404, json!({"error": "no thread"}));
            };
            t.archived = body["archived"] == true;
            (204, Value::Null)
        }
        ("POST", ["threads", id, "messages"]) => {
            let Some(t) = s.threads.iter_mut().find(|t| t.id == *id) else {
                return (404, json!({"error": "no thread"}));
            };
            let mid = body["messageID"].as_str().unwrap_or("M-chosen").to_owned();
            if !t.messages.iter().any(|m| m["messageID"] == mid) {
                t.messages.push(
                    json!({"messageID": mid, "role": "user", "content": body["message"],
                    "steer": body["steer"], "createdAt": now()}),
                );
            }
            (
                202,
                json!({"thread": {"id": id, "url": "u"}, "messageID": mid}),
            )
        }
        ("GET", ["threads", id, "metadata"]) => match s.threads.iter().find(|t| t.id == *id) {
            Some(t) => (200, meta(t)),
            None => (404, json!({"error": "no thread"})),
        },
        ("GET", ["threads", id, "messages"]) => match s.threads.iter().find(|t| t.id == *id) {
            Some(t) => {
                let (items, next) = page(&t.messages, query, s.page);
                (200, json!({"messages": items, "nextCursor": next}))
            }
            None => (404, json!({"error": "no thread"})),
        },
        ("GET", ["user", "threads"]) => {
            let all: Vec<Value> = s
                .threads
                .iter()
                .rev()
                .filter(|t| !t.archived && !s.unlisted.contains(&t.id.as_str()))
                .map(meta)
                .collect();
            let (items, next) = page(&all, query, s.page);
            (200, json!({"threads": items, "nextCursor": next}))
        }
        _ => (404, json!({"error": "no route"})),
    }
}
