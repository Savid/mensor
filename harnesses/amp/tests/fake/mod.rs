//! A fake of Amp's Threads API on a loopback port: the endpoints the harness uses, threads held in memory, every
//! request recorded, and failures and delays given on demand.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde_json::{Value, json};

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
    pub state: Option<(String, String)>,
    pub messages: Vec<Value>,
    pub body: Value,
    pub created: String,
}

/// What a request gets instead of its answer.
pub(crate) enum Trouble {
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
    /// The most items a page holds, below what a request asks.
    pub page: Option<usize>,
    /// Append a delegation after serving the first page of this thread.
    pub late: Option<(String, Vec<Value>)>,
    /// Deliver the next prompt as the first interrupt completes.
    pub resume: Option<(String, Value)>,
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

    /// The agent answers `thread`'s last message with `text` and goes idle, reporting now.
    pub(crate) fn answer(&self, thread: &str, text: &str) {
        let mut state = self.state();
        let t = state.threads.iter_mut().find(|t| t.id == thread).unwrap();
        let n = t.messages.len();
        t.messages.push(
            json!({"messageID": format!("M-reply{n}"), "role": "assistant",
            "content": [{"type": "thinking", "thinking": "hm"}, {"type": "text", "text": text}]}),
        );
        t.state = Some(("idle".into(), now()));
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

fn serve(stream: TcpStream, state: &Mutex<State>) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let target = parts.next().unwrap_or_default().to_owned();
    let (mut length, mut auth) = (0, String::new());
    loop {
        let mut header = String::new();
        reader.read_line(&mut header).unwrap();
        let header = header.trim_end();
        if header.is_empty() {
            break;
        }
        let (name, value) = header.split_once(':').unwrap();
        match name.to_ascii_lowercase().as_str() {
            "content-length" => length = value.trim().parse().unwrap(),
            "authorization" => value.trim().clone_into(&mut auth),
            _ => {}
        }
    }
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
    if let Some((_, delay)) = delay {
        std::thread::sleep(delay);
    }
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
        None => route(&mut s, &method, &path, query, &body),
    };
    drop(s);
    let text = answer.to_string();
    let mut stream = stream;
    let _ = write!(
        stream,
        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
        text.len()
    );
}

fn meta(t: &Thread) -> Value {
    let mut m =
        json!({"id": t.id, "creatorUserID": "U-1", "labels": t.labels, "createdAt": t.created});
    if let Some(parent) = t.body.get("parentThreadID") {
        m["parentThreadID"] = parent.clone();
    }
    if let Some((state, at)) = &t.state {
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
                messages: vec![
                    json!({"messageID": "M-first", "role": "user", "content": body["message"]}),
                ],
                body: body.clone(),
                created: now(),
            });
            (
                201,
                json!({"thread": {"id": id, "url": format!("https://ampcode.com/threads/{id}"), "model": "m", "agentMode": "m"}}),
            )
        }
        ("POST", ["threads", id, "interrupt"]) => {
            if !s.threads.iter().any(|t| t.id == *id) {
                return (404, json!({"error":"no thread"}));
            }
            if let Some(t) = s
                .threads
                .iter_mut()
                .find(|t| t.id == *id && t.body["stop"] == true)
            {
                t.state = Some(("idle".into(), now()));
                t.messages.push(json!({"role":"user","content":[{"type":"tool_result","run":{"status":"cancelled"}}]}));
            }
            if s.resume.as_ref().is_some_and(|(target, _)| target == id) {
                let (_, prompt) = s.resume.take().unwrap();
                let t = s.threads.iter_mut().find(|t| t.id == *id).unwrap();
                t.state = Some(("working".into(), now()));
                t.messages.push(prompt);
            }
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
                if s.late.as_ref().is_some_and(|(target, _)| target == id) {
                    let (_, messages) = s.late.take().unwrap();
                    s.threads
                        .iter_mut()
                        .find(|t| t.id == *id)
                        .unwrap()
                        .messages
                        .extend(messages);
                }
                (200, json!({"messages": items, "nextCursor": next}))
            }
            None => (404, json!({"error": "no thread"})),
        },
        ("GET", ["user", "threads"]) => {
            let all: Vec<Value> = s.threads.iter().rev().map(meta).collect();
            let (items, next) = page(&all, query, s.page);
            (200, json!({"threads": items, "nextCursor": next}))
        }
        _ => (404, json!({"error": "no route"})),
    }
}
