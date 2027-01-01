//! The terminal Codex runs in: a [tty-harness](../../tty) session of its own, so that all Codex starts ends with it.

use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::channel;
use std::time::Duration;

use serde_json::{Value, json};

/// How long an answer may take, and that to a start.
const ANSWER: Duration = Duration::from_secs(5);
const STARTED: Duration = Duration::from_secs(20);
/// How long the end of all that runs in the terminal may take, in ms.
const END_MS: &str = "10000";
/// How much of a screen is quoted, in bytes.
const SCREEN: usize = 1500;

#[derive(Clone, Debug)]
pub(crate) struct Terminal {
    dir: PathBuf,
}

/// What the terminal shows.
#[derive(Debug, Default)]
pub(crate) struct Screen {
    /// The program in it runs.
    pub(crate) running: bool,
    /// The window's title, which Codex is set to keep at what it does.
    title: String,
    /// The rows that hold text.
    pub(crate) text: String,
}

impl Screen {
    /// Codex waits for a prompt.
    pub(crate) fn ready(&self) -> bool {
        self.title.ends_with("Ready") && !self.asks()
    }

    /// The end of what it shows.
    pub(crate) fn end(&self) -> &str {
        let mut from = self.text.len().saturating_sub(SCREEN);
        while !self.text.is_char_boundary(from) {
            from += 1;
        }
        &self.text[from..]
    }

    /// Codex asks its user something.
    pub(crate) fn asks(&self) -> bool {
        // Its options stand where a message is typed otherwise. The one that Enter takes begins as that row does, and is
        // the last to do so: messages from before do too.
        let rows: Vec<&str> = self.text.lines().map(str::trim_start).collect();
        let options = || {
            let at = rows.iter().rposition(|row| row.starts_with('›'))?;
            let (number, _) = rows[at].strip_prefix("› ")?.split_once(". ")?;
            let number: usize = number.parse().ok()?;
            let is = |row: &&str, number: usize| row.starts_with(&format!("{number}. "));
            let next = rows[at..].iter().any(|row| is(row, number + 1));
            let before = number > 1 && rows[..at].iter().any(|row| is(row, number - 1));
            Some(next || before)
        };
        self.titled_so() || options() == Some(true)
    }

    /// Its title says that it does.
    fn titled_so(&self) -> bool {
        self.title.contains("Action Required")
    }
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
        let failed = |e: std::io::Error| format!("tty-harness, which agent-harness needs: {e}");
        let mut child = self
            .command()
            .args(["--json", "request", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(failed)?;
        if let Some(mut stdin) = child.stdin.take() {
            writeln!(stdin, "{request}").map_err(failed)?;
        }
        let (tell, told) = channel();
        if let Some(mut stdout) = child.stdout.take() {
            std::thread::spawn(move || {
                let mut reply = Vec::new();
                let _ = stdout.read_to_end(&mut reply);
                tell.send(reply)
            });
        }
        // One that is stuck must not hold up what is asked of the other threads.
        let reply = told.recv_timeout(most);
        if reply.is_err() {
            let _ = child.kill();
        }
        let _ = child.wait();
        let reply = reply
            .map_err(|_| format!("the terminal gave no answer within {} s", most.as_secs()))?;
        let reply: Value =
            serde_json::from_slice(&reply).map_err(|_| "tty-harness gave no reply".to_owned())?;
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
        let rows = view.lines().map(str::trim_end).filter(|l| !l.is_empty());
        Ok(Screen {
            running: facts["running"] == true,
            title: facts["title"]["value"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
            text: rows.collect::<Vec<_>>().join("\n"),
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

    /// Pastes `text` and enters it, unless Codex asks its user something: Enter would answer that.
    pub(crate) fn say(&self, text: &str) -> Result<(), String> {
        // A space at the end closes the menu that Codex opens for a name after `@` or `$`, where Enter would take its
        // first item. Codex drops the space.
        let text = format!("{text} ");
        let asks = |screen: &Screen| {
            Err(format!(
                "Codex asks its user something, to be answered in its window, so the message was not entered. It shows:\n{}",
                screen.end()
            ))
        };
        let screen = self.look()?;
        if screen.asks() {
            return asks(&screen);
        }
        self.ask(
            &json!({"cmd": "send", "paste": text, "quiet_ms": 100, "timeout_ms": 400}),
            ANSWER,
        )?;
        // Now the row holds the message, which may look like options itself.
        let screen = self.look()?;
        if screen.titled_so() {
            return asks(&screen);
        }
        self.press("\\r")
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
