//! Codex's own [app-server](https://learn.chatgpt.com/docs/app-server.md): each thread's window works through one of its
//! own. It is asked for what no hook tells, whose an agent is and how its last turn went, and to stop one.

use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tungstenite::{Message, WebSocket};

use crate::thread::State;

/// How long an answer may take.
const ANSWER: Duration = Duration::from_secs(5);
/// How long an agent may take to end once it is told to, and how often it is looked at meanwhile.
const END: Duration = Duration::from_secs(10);
const LOOK: Duration = Duration::from_millis(100);

/// One connection, for a few questions: more is told on it than is asked for, which would pile up.
pub(crate) struct Server {
    line: WebSocket<UnixStream>,
    asked: u64,
}

/// What it says of an agent.
#[derive(Debug, Default)]
pub(crate) struct Seen {
    /// The thread or agent that started it.
    pub(crate) under: Option<String>,
    pub(crate) name: Option<String>,
    /// The first message it was given; empty if Codex keeps that encrypted.
    pub(crate) task: String,
    /// How its last turn ended, and why if it failed. Nothing while it works.
    pub(crate) over: Option<(State, String)>,
    /// Its last turn's id.
    turn: String,
}

impl Server {
    /// The one that listens at `socket`.
    pub(crate) fn dial(socket: &Path) -> Result<Server, String> {
        let line = || -> std::io::Result<UnixStream> {
            let line = UnixStream::connect(socket)?;
            line.set_read_timeout(Some(ANSWER))?;
            line.set_write_timeout(Some(ANSWER))?;
            Ok(line)
        };
        let line = line().map_err(|e| format!("Codex's app-server: {e}"))?;
        let (line, _) = tungstenite::client("ws://localhost/", line)
            .map_err(|e| format!("Codex's app-server: {e}"))?;
        let mut server = Server { line, asked: 0 };
        let me = json!({"name": "codex-harness", "version": env!("CARGO_PKG_VERSION")});
        // Only to end an agent's commands.
        let more = json!({"experimentalApi": true});
        server.ask(
            "initialize",
            &json!({"clientInfo": me, "capabilities": more}),
        )?;
        server.send(&json!({"method": "initialized"}))?;
        Ok(server)
    }

    fn send(&mut self, message: &Value) -> Result<(), String> {
        let sent = self.line.send(Message::text(message.to_string()));
        sent.map_err(|e| format!("Codex's app-server: {e}"))
    }

    /// The answer whole: a `result`, or an `error`.
    fn ask(&mut self, method: &str, params: &Value) -> Result<Value, String> {
        self.asked += 1;
        let id = self.asked;
        self.send(&json!({"id": id, "method": method, "params": params}))?;
        let until = Instant::now() + ANSWER;
        while Instant::now() < until {
            let said = self.line.read();
            let said = said.map_err(|e| format!("Codex's app-server, asked for {method}: {e}"))?;
            let Message::Text(said) = said else { continue };
            let said: Value = serde_json::from_str(&said).unwrap_or_default();
            if said["id"] != id || said["method"].is_string() {
                continue;
            }
            return Ok(said);
        }
        Err(format!(
            "Codex's app-server did not answer {method} within {} s",
            ANSWER.as_secs()
        ))
    }

    /// What there is to say of the agent `id`; nothing of one it does not know.
    pub(crate) fn see(&mut self, id: &str) -> Result<Seen, String> {
        let read = self.ask("thread/read", &json!({"threadId": id}))?;
        let thread = &read["result"]["thread"];
        let text = |value: &Value| value.as_str().map(str::to_owned);
        let path = &thread["source"]["subAgent"]["thread_spawn"]["agent_path"];
        let mut seen = Seen {
            under: text(&thread["parentThreadId"]),
            name: text(path)
                .or(text(&thread["name"]))
                .or(text(&thread["agentNickname"])),
            // One that was given all its thread knows may begin with that one's.
            task: (text(&thread["preview"]).filter(|_| thread["forkedFromId"].is_null()))
                .unwrap_or_default(),
            ..Seen::default()
        };
        let last = json!({"threadId": id, "limit": 1, "itemsView": "notLoaded"});
        let turns = self.ask("thread/turns/list", &last)?;
        let turn = &turns["result"]["data"][0];
        seen.turn = text(&turn["id"]).unwrap_or_default();
        if thread["status"]["type"] != "active" {
            seen.over = match turn["status"].as_str() {
                Some("completed") => Some((State::Idle, String::new())),
                Some("interrupted") => Some((State::Interrupted, String::new())),
                Some("failed") => {
                    let why = text(&turn["error"]["message"]);
                    Some((State::Error, why.unwrap_or_else(|| "it failed".to_owned())))
                }
                _ => None,
            };
        }
        Ok(seen)
    }

    /// Ends the turn of the agent `id`, and the commands it left running: once this is `Ok`, both have ended.
    pub(crate) fn end(&mut self, id: &str) -> Result<(), String> {
        let until = Instant::now() + END;
        loop {
            let seen = self.see(id)?;
            if seen.over.is_some() {
                break;
            }
            if Instant::now() >= until {
                return Err("it was told to stop, and has not".to_owned());
            }
            // Refused if the turn has ended meanwhile, which the next look tells.
            let turn = json!({"threadId": id, "turnId": seen.turn});
            self.ask("turn/interrupt", &turn)?;
            std::thread::sleep(LOOK);
        }
        let commands = json!({"threadId": id});
        loop {
            self.ask("thread/backgroundTerminals/clean", &commands)?;
            let left = self.ask("thread/backgroundTerminals/list", &commands)?;
            if left["result"]["data"].as_array().is_some_and(Vec::is_empty) {
                return Ok(());
            }
            if Instant::now() >= until {
                let why = left["error"]["message"]
                    .as_str()
                    .unwrap_or("Codex lists it");
                return Err(format!(
                    "its turn has ended, but a command it started may not have: {why}"
                ));
            }
            std::thread::sleep(LOOK);
        }
    }
}
