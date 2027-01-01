//! The terminal an agent runs in: a [tty-harness](../../tty) session of its own, so that all the agent starts ends with it.

use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::channel;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::agent::Agent;

/// How long an answer may take, and that to a start.
const ANSWER: Duration = Duration::from_secs(5);
const STARTED: Duration = Duration::from_secs(20);
/// How long the agent may take to empty its row for messages.
const CLEAR: Duration = Duration::from_secs(2);
/// How long the end of all that runs in the terminal may take, in ms.
const END_MS: &str = "10000";
/// How much of a screen is quoted, in bytes.
const SCREEN: usize = 1500;

#[derive(Clone, Debug)]
pub(crate) struct Terminal {
    pub(crate) dir: PathBuf,
}

/// What the terminal shows.
#[derive(Debug, Default)]
pub(crate) struct Screen {
    /// The program in it runs.
    pub(crate) running: bool,
    /// The window's title.
    pub(crate) title: String,
    /// The rows that hold text.
    pub(crate) text: String,
    /// All of its rows, those without text too.
    pub(crate) whole: String,
    /// The column of the cursor, from 0.
    pub(crate) column: u64,
}

impl Screen {
    /// The end of what it shows.
    pub(crate) fn end(&self) -> &str {
        let from = self.text.len().saturating_sub(SCREEN);
        &self.text[self.text.ceil_char_boundary(from)..]
    }
}

/// Those of the `rows` that hold text.
pub(crate) fn filled(rows: &[&str]) -> String {
    let rows = rows.iter().copied().filter(|row| !row.is_empty());
    rows.collect::<Vec<_>>().join("\n")
}

/// tty-harness: the one beside this program, else the one in `PATH`.
fn program() -> PathBuf {
    let beside = std::env::current_exe().map(|exe| exe.with_file_name("tty-harness"));
    beside
        .ok()
        .filter(|path| path.is_file())
        .unwrap_or_else(|| "tty-harness".into())
}

impl Terminal {
    /// The terminal whose session is in `dir`.
    pub(crate) fn new(dir: PathBuf) -> Terminal {
        Terminal { dir }
    }

    fn command(&self) -> Command {
        let mut command = Command::new(program());
        command.arg("--dir").arg(&self.dir);
        command
    }

    /// One request, and its reply. It goes in on standard input, as others can read a program's arguments.
    fn ask(&self, request: &Value, most: Duration) -> Result<Value, String> {
        let child = self
            .command()
            .args(["--json", "request", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("tty-harness, which agent-harness needs: {e}"))?;
        let reply: Value = serde_json::from_slice(&said(child, request, most)?)
            .map_err(|_| "tty-harness gave no reply".to_owned())?;
        match reply["stopped"]["reason"].as_str() {
            Some("error" | "refused") => {
                Err(format!("the terminal: {}", reply["stopped"]["detail"]))
            }
            _ => Ok(reply),
        }
    }

    /// Runs `argv` in `folder`.
    pub(crate) fn start(&self, folder: &Path, argv: &[String]) -> Result<(), String> {
        self.ask(
            &json!({"cmd": "start", "argv": argv, "cwd": folder, "rows": 50, "cols": 160}),
            STARTED,
        )
        .map(drop)
    }

    pub(crate) fn look(&self) -> Result<Screen, String> {
        let reply = self.ask(&json!({"cmd": "look"}), ANSWER)?;
        let facts = &reply["facts"];
        let view = reply["view"].as_str().unwrap_or_default();
        let rows: Vec<_> = view.lines().map(str::trim_end).collect();
        Ok(Screen {
            running: facts["running"] == true,
            title: facts["title"]["value"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
            text: filled(&rows),
            whole: rows.join("\n"),
            column: facts["cursor"]["col"].as_u64().unwrap_or_default(),
        })
    }

    /// Presses `keys`, written as tty-harness takes them.
    pub(crate) fn press(&self, keys: &str) -> Result<(), String> {
        self.ask(
            &json!({"cmd": "send", "keys": keys, "quiet_ms": 100, "timeout_ms": 400}),
            ANSWER,
        )
        .map(drop)
    }

    /// The row for messages of the `agent` in it, unless that asks its user something.
    fn free(&self, agent: &dyn Agent, typed: bool) -> Result<String, String> {
        let screen = self.look()?;
        if agent.screen(&screen, typed).asks() {
            return Err(format!(
                "{} asks its user something, to be answered in its window, so the message was not entered. It shows:\n{}",
                agent.about().title,
                screen.end()
            ));
        }
        Ok(agent.row(&screen).to_owned())
    }

    /// Whether nobody typed a message in its window that is not entered: the row for them is `empty`.
    pub(crate) fn untouched(&self, agent: &dyn Agent, empty: &str) -> Result<(), String> {
        let row = self.free(agent, false)?;
        if row == empty {
            return Ok(());
        }
        Err(format!(
            "another message stands in its window, not entered, and this one would join it: whoever typed it there enters it or deletes it first. It begins: {row}"
        ))
    }

    /// Pastes `entry` and enters it, unless the `agent` in it asks its user something: Enter would answer that. Nor if the row
    /// for messages is not `empty`, as it would join what its user typed there. But what an earlier one left there, which a
    /// `draft` says, is taken out first. `draft` is true after one that may not have been entered.
    pub(crate) fn say(
        &self,
        agent: &dyn Agent,
        entry: &str,
        empty: &str,
        draft: &mut bool,
    ) -> Result<(), String> {
        if *draft {
            self.free(agent, true)?;
            let (key, times) = agent.about().clear;
            self.press(&key.repeat(times))?;
            let until = Instant::now() + CLEAR;
            loop {
                if self.free(agent, true)? == empty {
                    break;
                }
                if Instant::now() >= until {
                    return Err("a message from before still stands in its window, not entered: `thread_halt` ends that, and a message goes on with the thread".to_owned());
                }
                std::thread::sleep(CLEAR / 10);
            }
        } else {
            self.untouched(agent, empty)?;
        }
        *draft = true;
        self.ask(
            &json!({"cmd": "send", "paste": entry, "quiet_ms": 100, "timeout_ms": 400}),
            ANSWER,
        )?;
        self.free(agent, true)?;
        self.press("\\r")
            .map_err(|why| format!("{why}, so the message may have been taken or not"))?;
        *draft = false;
        Ok(())
    }

    /// Ends all that runs in it: once this is `Ok`, nothing does.
    pub(crate) fn end(&self) -> Result<(), String> {
        let out = self
            .command()
            .args(["stop", "--timeout", END_MS])
            .output()
            .map_err(|e| format!("tty-harness: {e}"))?;
        if out.status.success() {
            return Ok(());
        }
        let why = [out.stdout, out.stderr].concat();
        Err(String::from_utf8_lossy(&why).trim().to_owned())
    }
}

/// What `child` says to `request`, in `most` at most. It has ended by then.
fn said(mut child: Child, request: &Value, most: Duration) -> Result<Vec<u8>, String> {
    let (tell, told) = channel();
    if let Some(mut stdout) = child.stdout.take() {
        std::thread::spawn(move || {
            let mut reply = Vec::new();
            let _ = stdout.read_to_end(&mut reply);
            tell.send(reply)
        });
    }
    let asked = (child.stdin.take()).map_or(Ok(()), |mut stdin| writeln!(stdin, "{request}"));
    // One that is stuck must not hold up what is asked of the other threads.
    let reply = match asked {
        Ok(()) => (told.recv_timeout(most))
            .map_err(|_| format!("the terminal gave no answer within {} s", most.as_secs())),
        Err(e) => Err(format!("the terminal took no request: {e}")),
    };
    if reply.is_err() {
        let _ = child.kill();
    }
    let _ = child.wait();
    reply
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_program_that_takes_no_request_is_waited_for() {
        let child = Command::new("true")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let id = child.id().to_string();
        // Until it has ended, and its end of the pipe with it.
        std::thread::sleep(Duration::from_millis(300));
        let failed = said(child, &json!({}), ANSWER).unwrap_err();
        assert!(failed.contains("took no request"), "{failed}");
        let there = Command::new("sh")
            .args(["-c", "kill -0 \"$0\"", &id])
            .output();
        assert!(!there.unwrap().status.success());
    }
}
