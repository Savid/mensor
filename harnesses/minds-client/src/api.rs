//! mensor's HTTP API (`/v1/minds`), reached through `curl`: TLS without a crate of its own, and no async runtime. The
//! token goes to `curl` on its standard input as a config line, not in its arguments. Every request ends by a
//! deadline, and an answer, or each event of a history, is read to a bound.

use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Read, Write as _};
use std::process::{Child, ChildStderr, ChildStdout, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::history::Entry;

/// How long one HTTP request may take, its connection included.
const REQUEST: Duration = Duration::from_secs(30);
/// The least time left a request is sent with.
const LEAST: Duration = Duration::from_millis(100);
/// The most bytes of one answer, or of one event of a history, read.
const ANSWER_MAX: u64 = 8 * 1024 * 1024;
/// The most bytes of an error's body, or of `curl`'s own words, read.
const PROBLEM_MAX: u64 = 64 * 1024;
/// What follows an answer's body on `curl`'s output: the HTTP status.
const STATUS_MARK: &str = "\n@@minds-client-status ";
/// A request that may be sent again is, this many more times, this far apart.
const RETRIES: u32 = 2;
/// How long to wait before asking again after a failure that may pass.
pub const RETRY_DELAY: Duration = Duration::from_millis(500);
/// How many events are read ahead of the caller.
const AHEAD: usize = 16;

/// What a request the host refused for want of a token is told as.
pub const NO_TOKEN: &str = "the host wants a token, and none was given";

/// Why a request got no answer it could use.
#[derive(Debug, PartialEq, Eq)]
pub enum Failure {
    /// The deadline passed before an answer came.
    Late,
    /// The host wants a token, and the harness was given none.
    NoToken,
    /// The host was not reached, or did not answer: `curl`'s own words.
    Unreached(String),
    /// The host answered with an error status and its `detail`.
    Status(u16, String),
    /// The answer ran past `ANSWER_MAX` bytes, or was not what the API answers.
    Garbled(String),
}

impl Failure {
    /// Whether the same request may be sent again: nothing came back, or the host failed or was busy.
    pub fn retriable(&self) -> bool {
        match self {
            Failure::Unreached(_) => true,
            Failure::Status(code, _) => matches!(code, 408 | 429) || *code >= 500,
            Failure::Late | Failure::NoToken | Failure::Garbled(_) => false,
        }
    }

    /// One line for the caller.
    pub fn describe(&self) -> String {
        match self {
            Failure::Late => "the host did not answer in the time given".to_owned(),
            Failure::NoToken => NO_TOKEN.to_owned(),
            Failure::Unreached(why) => format!("the host was not reached: {why}"),
            Failure::Garbled(why) => format!("the host's answer was {why}"),
            Failure::Status(401, _) => "the token is wrong: the host refused it (401)".to_owned(),
            Failure::Status(403, _) => "the token does not reach that mind (403)".to_owned(),
            Failure::Status(404, why) => format!("no such mind (404: {why})"),
            Failure::Status(code, why) => format!("the host answered {code}: {why}"),
        }
    }
}

/// A mind as the host describes it.
#[derive(Debug, Clone, Deserialize)]
pub struct Status {
    /// Its name.
    pub name: String,
    /// `idle`, `thinking`, `working`, `waiting`, `retrying` or `ended`.
    pub state: String,
    /// Its hands that are connected.
    pub hands: Vec<String>,
    /// The hands its turn waits for.
    pub waiting: Vec<String>,
    /// How many items its history holds.
    pub length: u64,
    /// The mind that forked or spawned it, if one did.
    #[serde(default)]
    pub parent: Option<String>,
}

#[derive(Deserialize)]
struct Problem {
    detail: String,
}

#[derive(Deserialize)]
struct Prompted {
    status: String,
}

/// A host's minds API, asked with a token if it has one.
pub struct Api {
    base: String,
    token: Option<String>,
    curl: String,
}

impl Api {
    /// The host at `base`, such as `http://127.0.0.1:7878`, asked with `token`.
    pub fn new(base: &str, token: Option<String>) -> Result<Api, String> {
        let carried = |c: char| c.is_ascii_graphic() && c != '"' && c != '\\';
        if token.as_ref().is_some_and(|t| !t.chars().all(carried)) {
            return Err("the token holds a character a header cannot carry".to_owned());
        }
        Ok(Api {
            base: base.trim_end_matches('/').to_owned(),
            token,
            curl: "curl".to_owned(),
        })
    }

    /// The same API through another `curl`, for tests that look at how it is run.
    #[doc(hidden)]
    #[must_use]
    pub fn with_curl(mut self, curl: &str) -> Api {
        curl.clone_into(&mut self.curl);
        self
    }

    /// `GET /v1/minds`: every mind the token reaches that has not ended.
    pub fn minds(&self, until: Instant) -> Result<Vec<Status>, Failure> {
        self.call("GET", "/v1/minds", None, until)
    }

    /// `GET /v1/minds/{m}`: its state, hands and length.
    pub fn mind(&self, mind: &str, until: Instant) -> Result<Status, Failure> {
        self.call("GET", &format!("/v1/minds/{mind}"), None, until)
    }

    /// `POST /v1/minds/{m}/prompt` under `key`, which makes it safe to send again: `accepted`, or `existing` when a
    /// prompt under that key was stored before.
    pub fn prompt(
        &self,
        mind: &str,
        text: &str,
        key: &str,
        until: Instant,
    ) -> Result<String, Failure> {
        let body = json!({"text": text, "key": key});
        let path = format!("/v1/minds/{mind}/prompt");
        let answer: Prompted = self.call("POST", &path, Some(&body), until)?;
        Ok(answer.status)
    }

    /// `POST /v1/minds/{m}/interrupt`: the mind as it is after.
    pub fn interrupt(&self, mind: &str, until: Instant) -> Result<Status, Failure> {
        self.call("POST", &format!("/v1/minds/{mind}/interrupt"), None, until)
    }

    /// `PUT /v1/minds/{m}` with `settings`, such as its model and system prompt: the mind as it is after. Made the same
    /// way before, it is answered the same; made otherwise, 409.
    pub fn make(&self, mind: &str, settings: &Value, until: Instant) -> Result<Status, Failure> {
        self.call("PUT", &format!("/v1/minds/{mind}"), Some(settings), until)
    }

    /// `POST /v1/minds/{m}/end`: the mind as it is after. It takes no prompt from then on.
    pub fn end(&self, mind: &str, until: Instant) -> Result<Status, Failure> {
        self.call("POST", &format!("/v1/minds/{mind}/end"), None, until)
    }

    /// `GET /v1/minds/{m}/events?after=`: the history from index `after` on, each item as it is stored, until
    /// `until`. Each event is read to a bound, so no page of them is ever too big to read.
    pub fn events(&self, mind: &str, after: u64, until: Instant) -> Result<Events, Failure> {
        let path = format!("/v1/minds/{mind}/events?after={after}");
        let mut child = self.spawn("GET", &path, None, until, &["--include", "--no-buffer"])?;
        let (Some(out), Some(err)) = (child.stdout.take(), child.stderr.take()) else {
            return Err(Failure::Unreached("curl's output was not piped".to_owned()));
        };
        let (send, receive) = mpsc::sync_channel(AHEAD);
        let tokened = self.token.is_some();
        std::thread::spawn(move || {
            let failure = follow(out, err, &send, tokened);
            let _ = send.send(Err(failure));
        });
        Ok(Events {
            child,
            events: receive,
        })
    }

    /// One request, sent again up to `RETRIES` times while it fails retriably and time is left.
    fn call<T: DeserializeOwned>(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        until: Instant,
    ) -> Result<T, Failure> {
        let mut tries = 0;
        let answer = loop {
            match self.once(method, path, body, until) {
                Err(failure)
                    if failure.retriable()
                        && tries < RETRIES
                        && until.saturating_duration_since(Instant::now()) > RETRY_DELAY =>
                {
                    tries += 1;
                    std::thread::sleep(RETRY_DELAY);
                }
                other => break other?,
            }
        };
        serde_json::from_slice(&answer)
            .map_err(|e| Failure::Garbled(format!("not understood: {e}")))
    }

    /// `curl` asking `method path` with the token and `body`, by `until` and within `REQUEST` unless `extra` says
    /// more, its output piped.
    fn spawn(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        until: Instant,
        extra: &[&str],
    ) -> Result<Child, Failure> {
        let left = until.saturating_duration_since(Instant::now());
        if left < LEAST {
            return Err(Failure::Late);
        }
        let mut config = String::new();
        if let Some(token) = &self.token {
            let _ = writeln!(config, "header = \"Authorization: Bearer {token}\"");
        }
        if let Some(body) = body {
            config.push_str("header = \"Content-Type: application/json\"\n");
            let _ = writeln!(config, "data-binary = \"{}\"", quoted(&body.to_string()));
        }
        // `-q` only works first: it keeps `curl` from reading a `.curlrc`, which could change what it prints.
        let mut child = Command::new(&self.curl)
            .args([
                "-q",
                "--globoff",
                "--config",
                "-",
                "--silent",
                "--show-error",
            ])
            .args(["--max-time", &format!("{:.3}", left.as_secs_f64())])
            .args(["--request", method])
            .args(extra)
            .arg(format!("{}{path}", self.base))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| Failure::Unreached(format!("curl could not start: {e}")))?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(config.as_bytes())
                .map_err(|e| Failure::Unreached(format!("curl took no config: {e}")))?;
        }
        Ok(child)
    }

    /// One request: its body on a 2xx status, else why not.
    fn once(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        until: Instant,
    ) -> Result<Vec<u8>, Failure> {
        // A request cut at `REQUEST` with the caller's time left is one that got no answer, not one that came late.
        let mut child = self.spawn(
            method,
            path,
            body,
            until.min(Instant::now() + REQUEST),
            &[
                "--header",
                "Accept: application/json",
                "--max-filesize",
                &ANSWER_MAX.to_string(),
                "--write-out",
                &format!("{STATUS_MARK}%{{http_code}}"),
            ],
        )?;
        // `--max-filesize` misses an answer whose size is not given ahead, such as a chunked one, so the output is cut
        // here too: the body at its bound, the status mark and a status, and one byte more to tell it went past.
        let mut stdout = Vec::new();
        let most = ANSWER_MAX + STATUS_MARK.len() as u64 + 3;
        let read = match child.stdout.take() {
            Some(pipe) => pipe.take(most + 1).read_to_end(&mut stdout).map(drop),
            None => Ok(()),
        };
        if read.is_err() || stdout.len() as u64 > most {
            let _ = child.kill();
            let _ = child.wait();
            return Err(match read {
                Err(e) => Failure::Unreached(format!("curl's output was not read: {e}")),
                Ok(()) => Failure::Garbled(format!("more than {ANSWER_MAX} bytes")),
            });
        }
        let out = child
            .wait_with_output()
            .map_err(|e| Failure::Unreached(format!("curl failed: {e}")))?;
        let unreached = || {
            if Instant::now() >= until {
                Failure::Late
            } else {
                let why = String::from_utf8_lossy(&out.stderr);
                Failure::Unreached(crate::history::line_of(&why, 300))
            }
        };
        let Some(at) = stdout
            .windows(STATUS_MARK.len())
            .rposition(|w| w == STATUS_MARK.as_bytes())
        else {
            return Err(unreached());
        };
        let code: u16 = std::str::from_utf8(&stdout[at + STATUS_MARK.len()..])
            .ok()
            .and_then(|c| c.trim().parse().ok())
            .unwrap_or(0);
        // 63: past `--max-filesize`.
        if out.status.code() == Some(63) {
            return Err(Failure::Garbled(format!("more than {ANSWER_MAX} bytes")));
        }
        if !out.status.success() || code == 0 {
            return Err(unreached());
        }
        stdout.truncate(at);
        if (200..300).contains(&code) {
            return Ok(stdout);
        }
        Err(problem(code, &stdout, self.token.is_some()))
    }
}

/// A history's items as they come, read on a thread of their own until the caller lets go.
pub struct Events {
    child: Child,
    events: Receiver<Result<Entry, Failure>>,
}

impl Events {
    /// The next item, or why there is none, if either comes by `by`. After a failure, nothing more comes.
    pub fn next(&self, by: Instant) -> Option<Result<Entry, Failure>> {
        match self
            .events
            .recv_timeout(by.saturating_duration_since(Instant::now()))
        {
            Ok(event) => Some(event),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => Some(Err(Failure::Unreached(
                "the history's stream ended".to_owned(),
            ))),
        }
    }
}

impl Drop for Events {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Reads `curl`'s output of an event stream: its status and headers, then each event with an id as the history item
/// it is, sent on until the stream ends or nobody reads. `writing` events and comments are passed over. What it
/// returns is why it stopped.
fn follow(
    out: ChildStdout,
    err: ChildStderr,
    send: &SyncSender<Result<Entry, Failure>>,
    tokened: bool,
) -> Failure {
    let mut out = BufReader::new(out);
    let mut line = Vec::new();
    let unreached = |err: ChildStderr| {
        let mut why = Vec::new();
        let _ = err.take(PROBLEM_MAX).read_to_end(&mut why);
        let why = String::from_utf8_lossy(&why);
        let why = why.trim();
        Failure::Unreached(if why.is_empty() {
            "the history's stream ended".to_owned()
        } else {
            crate::history::line_of(why, 300)
        })
    };
    let code = match next_line(&mut out, &mut line) {
        Ok(true) => std::str::from_utf8(&line)
            .ok()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|c| c.parse::<u16>().ok())
            .unwrap_or(0),
        Ok(false) => return unreached(err),
        Err(failure) => return failure,
    };
    loop {
        match next_line(&mut out, &mut line) {
            Ok(true) if line.trim_ascii().is_empty() => break,
            Ok(true) => {}
            Ok(false) => return unreached(err),
            Err(failure) => return failure,
        }
    }
    if !(200..300).contains(&code) {
        let mut body = Vec::new();
        let _ = out.take(PROBLEM_MAX).read_to_end(&mut body);
        return problem(code, &body, tokened);
    }
    let (mut id, mut data, mut named) = (None::<u64>, None::<Value>, false);
    loop {
        match next_line(&mut out, &mut line) {
            Ok(true) => {}
            Ok(false) => return unreached(err),
            Err(failure) => return failure,
        }
        let Ok(text) = std::str::from_utf8(line.trim_ascii_end()) else {
            return Failure::Garbled("an event that is not UTF-8".to_owned());
        };
        if text.is_empty() {
            if let (Some(index), Some(item), false) = (id.take(), data.take(), named)
                && send.send(Ok(Entry::new(index, item))).is_err()
            {
                return Failure::Late;
            }
            named = false;
        } else if let Some(value) = text.strip_prefix("id:") {
            id = value.trim().parse().ok();
        } else if let Some(value) = text.strip_prefix("event:") {
            named = value.trim() != "message";
        } else if let Some(value) = text.strip_prefix("data:") {
            match serde_json::from_str(value.trim_start()) {
                Ok(item) => data = Some(item),
                Err(e) => return Failure::Garbled(format!("an event not understood: {e}")),
            }
        }
    }
}

/// Reads one line of at most `ANSWER_MAX` bytes into `line`: false at the end of the output.
fn next_line(out: &mut impl BufRead, line: &mut Vec<u8>) -> Result<bool, Failure> {
    line.clear();
    match out.take(ANSWER_MAX + 1).read_until(b'\n', line) {
        Ok(0) => Ok(false),
        Ok(_) if line.len() as u64 > ANSWER_MAX => Err(Failure::Garbled(format!(
            "an event of more than {ANSWER_MAX} bytes"
        ))),
        Ok(_) => Ok(true),
        Err(e) => Err(Failure::Unreached(format!(
            "curl's output was not read: {e}"
        ))),
    }
}

/// The failure an error status and its body tell: the problem's `detail`, or the body's start.
fn problem(code: u16, body: &[u8], tokened: bool) -> Failure {
    if code == 401 && !tokened {
        return Failure::NoToken;
    }
    let why = serde_json::from_slice::<Problem>(body)
        .map_or_else(|_| String::from_utf8_lossy(body).into_owned(), |p| p.detail);
    Failure::Status(code, crate::history::line_of(&why, 300))
}

/// `text` inside a curl config's double quotes: backslash and quote escaped, and the line breaks JSON never holds raw.
fn quoted(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 16);
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out
}
