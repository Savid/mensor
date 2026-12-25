//! A fake of mensor's minds API on a loopback port: the endpoints the harness uses, minds held in memory, every
//! request recorded, and failures given on demand.

use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex, MutexGuard};

use serde_json::{Value, json};

#[derive(Debug, Clone)]
pub(crate) struct Request {
    pub path: String,
    pub auth: String,
}

#[derive(Debug, Clone)]
pub(crate) struct Mind {
    pub name: String,
    pub state: String,
    pub hands: Vec<String>,
    pub waiting: Vec<String>,
    /// How many calls it runs in the background.
    pub background: usize,
    /// How many returns are held until its next prompt.
    pub held: usize,
    pub history: Vec<Value>,
    /// What the mind says as soon as a prompt is stored, its turn then over, if anything.
    pub says: Option<String>,
}

/// What a request gets instead of its answer.
pub(crate) enum Trouble {
    /// This status and detail, with nothing done.
    Status(u16, String),
    /// Done, then the connection closed with no answer.
    Lost,
    /// This many bytes of body, with no length given ahead.
    Huge(usize),
    /// A 200 whose body is not JSON.
    Garbled,
    /// A 200 whose body stops inside a history item, the connection then closed.
    Cut,
    /// A 404 page, as a proxy gives for a host that is away.
    Page,
    /// No answer, the connection left open.
    Silent,
}

#[derive(Default)]
pub(crate) struct State {
    pub minds: Vec<Mind>,
    pub requests: Vec<Request>,
    /// For a route, `METHOD path-suffix` such as `POST /prompt`, what its next request gets.
    pub trouble: Vec<(&'static str, Trouble)>,
}

pub(crate) struct Fake {
    pub url: String,
    state: Arc<Mutex<State>>,
}

impl Fake {
    /// A host with these minds, each idle with one hand and an empty history.
    pub(crate) fn start(minds: &[&str]) -> Fake {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let state = Arc::new(Mutex::new(State::default()));
        state.lock().unwrap().minds = minds
            .iter()
            .map(|name| Mind {
                name: (*name).to_owned(),
                state: "idle".into(),
                hands: vec!["h".into()],
                waiting: Vec::new(),
                background: 0,
                held: 0,
                history: Vec::new(),
                says: None,
            })
            .collect();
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

    pub(crate) fn mind(&self, name: &str) -> Mind {
        self.state()
            .minds
            .iter()
            .find(|m| m.name == name)
            .unwrap()
            .clone()
    }

    /// `mind` says `text`, having seen its whole history, and its turn is over.
    pub(crate) fn say(&self, mind: &str, text: &str) {
        self.with(mind, |m| {
            m.history.push(
                json!({"type": "step", "seen": m.history.len(), "stop": "end_turn",
                "content": [{"type": "text", "text": text}]}),
            );
            m.state = "idle".into();
        });
    }

    /// `mind` asks for a tool, having seen its whole history, and works on.
    pub(crate) fn use_tool(&self, mind: &str) {
        self.with(mind, |m| {
            m.history
                .push(json!({"type": "step", "seen": m.history.len(), "stop": "tool_use",
                "content": [{"type": "text", "text": "looking"}, {"type": "tool_use", "id": "t", "name": "h_run"}]}));
            m.state = "working".into();
        });
    }

    pub(crate) fn push(&self, mind: &str, item: Value, state: &str) {
        self.with(mind, |m| {
            m.history.push(item);
            m.state = state.into();
        });
    }

    /// `mind` waits for its hand `hand`.
    pub(crate) fn waits(&self, mind: &str, hand: &str) {
        self.with(mind, |m| {
            m.state = "waiting".into();
            m.waiting = vec![hand.into()];
        });
    }

    pub(crate) fn with(&self, mind: &str, change: impl FnOnce(&mut Mind)) {
        let mut state = self.state();
        change(state.minds.iter_mut().find(|m| m.name == mind).unwrap());
    }

    pub(crate) fn prompts(&self, mind: &str) -> Vec<Value> {
        self.mind(mind)
            .history
            .into_iter()
            .filter(|i| i["type"] == "prompt")
            .collect()
    }
}

fn matches(route: &str, method: &str, path: &str) -> bool {
    route
        .split_once(' ')
        .is_some_and(|(m, suffix)| m == method && path.ends_with(suffix))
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
    let mut s = state.lock().unwrap();
    s.requests.push(Request {
        path: path.to_owned(),
        auth,
    });
    let trouble = s
        .trouble
        .iter()
        .position(|(route, _)| matches(route, &method, path))
        .map(|at| s.trouble.remove(at).1);
    let (status, answer) = match trouble {
        Some(Trouble::Status(code, detail)) => (code, json!({"status": code, "detail": detail})),
        Some(Trouble::Lost) => {
            let _ = route(&mut s, &method, path, &body);
            return;
        }
        Some(Trouble::Huge(size)) => {
            drop(s);
            let mut stream = stream;
            let _ = write!(stream, "HTTP/1.1 200 X\r\nConnection: close\r\n\r\n[\"");
            let _ = stream.write_all(&vec![b'a'; size]);
            return;
        }
        Some(Trouble::Cut) => {
            drop(s);
            let mut stream = stream;
            let _ = write!(
                stream,
                "HTTP/1.1 200 X\r\nConnection: close\r\n\r\nid: 0\ndata: {{\"type\": \"pro"
            );
            return;
        }
        Some(Trouble::Page) => {
            drop(s);
            let mut stream = stream;
            let _ = write!(
                stream,
                "HTTP/1.1 404 X\r\nConnection: close\r\n\r\n404 page not found"
            );
            return;
        }
        Some(Trouble::Silent) => {
            drop(s);
            std::thread::sleep(std::time::Duration::from_secs(30));
            return;
        }
        Some(Trouble::Garbled) => (200, json!("not a mind")),
        None if method == "GET" && path.ends_with("/events") => {
            drop(s);
            return events(stream, state, path, query);
        }
        None => route(&mut s, &method, path, &body),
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

/// A mind's history from `after=` on as server-sent events, each new item as it is pushed, until the client goes.
fn events(mut stream: TcpStream, state: &Mutex<State>, path: &str, query: &str) {
    let name = path
        .trim_end_matches("/events")
        .rsplit('/')
        .next()
        .unwrap_or_default();
    let mut next: usize = query
        .strip_prefix("after=")
        .map_or(0, |a| a.parse().unwrap());
    if write!(
        stream,
        "HTTP/1.1 200 X\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n"
    )
    .is_err()
    {
        return;
    }
    loop {
        let items = {
            let s = state.lock().unwrap();
            let Some(m) = s.minds.iter().find(|m| m.name == name) else {
                return;
            };
            m.history[next.min(m.history.len())..].to_vec()
        };
        let mut out = String::from(":\n\n");
        for item in items {
            let _ = write!(
                out,
                "event: writing\ndata: {{\"text\": \"…\"}}\n\nid: {next}\ndata: {item}\n\n"
            );
            next += 1;
        }
        if stream.write_all(out.as_bytes()).is_err() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

fn status(m: &Mind) -> Value {
    json!({"name": m.name, "origin": "root", "state": m.state, "hands": m.hands,
        "waiting": m.waiting, "watching": [], "background": vec![json!({"call": 1, "hand": "h"}); m.background], "held": m.held, "length": m.history.len()})
}

fn route(s: &mut State, method: &str, path: &str, body: &Value) -> (u16, Value) {
    let segments: Vec<&str> = path.trim_matches('/').split('/').collect();
    let missing = |name: &str| {
        (
            404,
            json!({"status": 404, "detail": format!("no mind is named {name}")}),
        )
    };
    match (method, segments.as_slice()) {
        ("GET", ["v1", "minds"]) => (200, s.minds.iter().map(status).collect()),
        ("GET", ["v1", "minds", name]) => match s.minds.iter().find(|m| m.name == *name) {
            Some(m) => (200, status(m)),
            None => missing(name),
        },
        ("POST", ["v1", "minds", name, "prompt"]) => {
            let Some(m) = s.minds.iter_mut().find(|m| m.name == *name) else {
                return missing(name);
            };
            if m.state == "ended" {
                return (
                    409,
                    json!({"status": 409, "detail": format!("{name} has ended")}),
                );
            }
            let key = &body["key"];
            if let Some(stored) = m
                .history
                .iter()
                .find(|i| i["type"] == "prompt" && i["key"] == *key)
            {
                return if stored["text"] == body["text"] {
                    (200, json!({"status": "existing"}))
                } else {
                    (
                        409,
                        json!({"status": 409, "detail": "another prompt already has the key"}),
                    )
                };
            }
            m.history
                .push(json!({"type": "prompt", "key": key, "text": body["text"]}));
            if let Some(text) = &m.says {
                let seen = m.history.len();
                m.history
                    .push(json!({"type": "step", "seen": seen, "stop": "end_turn",
                    "content": [{"type": "text", "text": text}]}));
            }
            (202, json!({"status": "accepted"}))
        }
        ("POST", ["v1", "minds", name, "interrupt"]) => {
            match s.minds.iter_mut().find(|m| m.name == *name) {
                Some(m) => {
                    if m.state != "idle" {
                        m.history
                            .push(json!({"type": "paused", "reason": "interrupted"}));
                    }
                    m.state = "idle".into();
                    (200, status(m))
                }
                None => missing(name),
            }
        }
        _ => (404, json!({"status": 404, "detail": "no route"})),
    }
}
