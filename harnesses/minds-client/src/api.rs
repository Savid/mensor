//! mensor's HTTP API (`/v1/minds`), reached through `curl`: TLS without a crate of its own, and no async runtime. The
//! token goes to `curl` on its standard input as a config line, not in its arguments. Every request ends by a
//! deadline, and an answer, or each event of a history, is read to a bound.

use std::io::{BufRead, BufReader, PipeWriter, Read};
use std::process::{Child, ChildStderr, ChildStdout};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::time::{Duration, Instant};

use harness_kit::caller;
use harness_kit::curl::{self, ANSWER_MAX, Curl};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::history::Entry;

/// The most bytes of an error's body, or of `curl`'s own words, read.
const PROBLEM_MAX: u64 = 64 * 1024;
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
    /// The host is known to have exited: nothing was sent.
    Exited,
}

impl Failure {
    /// Whether the same request may be sent again: nothing came back, or the host failed or was busy.
    pub fn retriable(&self) -> bool {
        match self {
            Failure::Unreached(_) => true,
            Failure::Status(code, _) => curl::retriable(*code),
            Failure::Late | Failure::NoToken | Failure::Garbled(_) | Failure::Exited => false,
        }
    }

    /// One line for the caller.
    pub fn describe(&self) -> String {
        match self {
            Failure::Late => "the host did not answer in the time given".to_owned(),
            Failure::NoToken => NO_TOKEN.to_owned(),
            Failure::Exited => "the host has exited".to_owned(),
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
    /// Its calls running in the background, which may wake it.
    pub background: Vec<Background>,
    /// How many returns are held until its next prompt, past what may wake it.
    pub held: u64,
    /// How many items its history holds.
    pub length: u64,
    /// The mind that forked or spawned it, if one did.
    #[serde(default)]
    pub parent: Option<String>,
    /// The failure of its model it waits out, while `retrying`.
    #[serde(default)]
    pub retrying: Option<Retrying>,
    /// When the host said so.
    #[serde(skip, default = "Instant::now")]
    pub read: Instant,
}

/// A call running in the background.
#[derive(Debug, Clone, Deserialize)]
pub struct Background {
    /// The hand it runs on.
    pub hand: String,
}

/// Why a mind is `retrying`.
#[derive(Debug, Clone, Deserialize)]
pub struct Retrying {
    /// Why its model could not answer.
    pub error: String,
    /// How many times in a row it has failed so.
    pub retries: u64,
    /// How long after the last failure its model is asked again.
    #[serde(rename = "waitMs")]
    pub wait_ms: u64,
}

/// What a host that took a prompt answers.
#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum Prompted {
    Accepted,
    Existing,
}

#[derive(Deserialize)]
struct Problem {
    detail: String,
}

/// A host's minds API, asked with a token if it has one.
pub struct Api {
    curl: Curl,
    tokened: bool,
}

impl Api {
    /// The host at `base`, such as `http://127.0.0.1:7878`, asked with `token`.
    pub fn new(base: &str, token: Option<String>) -> Result<Api, String> {
        Ok(Api {
            tokened: token.is_some(),
            curl: Curl::new(base, token)
                .ok_or("the token holds a character a header cannot carry")?,
        })
    }

    /// The same API, asked only while `up` says its host runs.
    #[must_use]
    pub fn only_while(mut self, up: impl Fn() -> bool + Send + 'static) -> Api {
        self.curl.only_while(up);
        self
    }

    /// The same API through another `curl`, for tests that look at how it is run.
    #[doc(hidden)]
    #[must_use]
    pub fn with_curl(mut self, curl: &str) -> Api {
        self.curl.program(curl);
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

    /// `POST /v1/minds/{m}/prompt` under `key`, which makes it safe to send again. A failure comes with whether the
    /// mind may have the prompt all the same.
    pub fn prompt(
        &self,
        mind: &str,
        text: &str,
        key: &str,
        until: Instant,
    ) -> Result<(), (Failure, bool)> {
        let body = json!({"text": text, "key": key});
        let path = format!("/v1/minds/{mind}/prompt");
        let (answer, unsure) =
            self.curl
                .ask("POST", &path, Some(&body), until, RETRIES, RETRY_DELAY);
        match answer {
            Ok((200..=299, body)) => match serde_json::from_slice(&body) {
                Ok(Prompted::Accepted | Prompted::Existing) => Ok(()),
                Err(e) => Err((Failure::Garbled(format!("not understood: {e}")), true)),
            },
            Ok((code, body)) => Err((problem(code, &body, self.tokened), unsure)),
            Err(failure) => Err((failure.into(), unsure)),
        }
    }

    /// `POST /v1/minds/{m}/interrupt`: the mind as it is after. Sent once: a second could stop a turn that began since. A
    /// failure comes with whether the mind may be interrupted all the same.
    pub fn interrupt(&self, mind: &str, until: Instant) -> Result<Status, (Failure, bool)> {
        let path = format!("/v1/minds/{mind}/interrupt");
        let (answer, unsure) = self.curl.ask("POST", &path, None, until, 0, RETRY_DELAY);
        answer
            .map_err(Failure::from)
            .and_then(|(code, body)| self.read(code, &body))
            .map_err(|failure| (failure, unsure))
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
        let mut child =
            self.curl
                .spawn("GET", &path, None, until, &["--include", "--no-buffer"])?;
        let (Some(out), Some(err)) = (child.stdout.take(), child.stderr.take()) else {
            return Err(Failure::Unreached("curl's output was not piped".to_owned()));
        };
        let (ended, open) = std::io::pipe()
            .map_err(|e| Failure::Unreached(format!("no pipe could be made: {e}")))?;
        let (send, receive) = mpsc::sync_channel(AHEAD);
        let tokened = self.tokened;
        let over = send.clone();
        std::thread::spawn(move || {
            caller::wait_or(&ended);
            let _ = over.send(Err(Failure::Late));
        });
        std::thread::spawn(move || {
            let failure = follow(out, err, &send, tokened);
            let _ = send.send(Err(failure));
        });
        Ok(Events {
            child,
            items: receive,
            _open: open,
        })
    }

    /// One request, sent again up to `RETRIES` times while it may be and time is left.
    fn call<T: DeserializeOwned>(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        until: Instant,
    ) -> Result<T, Failure> {
        let (code, answer) = self
            .curl
            .ask(method, path, body, until, RETRIES, RETRY_DELAY)
            .0?;
        self.read(code, &answer)
    }

    /// What an answer says, or the failure it tells.
    fn read<T: DeserializeOwned>(&self, code: u16, answer: &[u8]) -> Result<T, Failure> {
        if !(200..300).contains(&code) {
            return Err(problem(code, answer, self.tokened));
        }
        serde_json::from_slice(answer).map_err(|e| Failure::Garbled(format!("not understood: {e}")))
    }
}

impl From<curl::Failure> for Failure {
    fn from(failure: curl::Failure) -> Failure {
        match failure {
            curl::Failure::Late => Failure::Late,
            curl::Failure::Down => Failure::Exited,
            curl::Failure::Unreached(why) => Failure::Unreached(crate::history::line_of(&why, 300)),
            curl::Failure::TooLong => Failure::Garbled(format!("more than {ANSWER_MAX} bytes")),
        }
    }
}

/// A history's items as they come, read on a thread of their own until the caller lets go. They end late, too, once
/// whoever asked the harness has gone or a `stop` waits.
pub struct Events {
    child: Child,
    items: Receiver<Result<Entry, Failure>>,
    /// Closing it ends the thread that looks out for that.
    _open: PipeWriter,
}

impl Events {
    /// The next item, or why there is none, if either comes by `by`. After a failure, nothing more comes.
    pub fn next(&self, by: Instant) -> Option<Result<Entry, Failure>> {
        match self
            .items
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

/// Reads one line of at most `ANSWER_MAX` bytes into `line`: false at the end of the output, which may cut a line short.
fn next_line(out: &mut impl BufRead, line: &mut Vec<u8>) -> Result<bool, Failure> {
    line.clear();
    match out.take(ANSWER_MAX + 1).read_until(b'\n', line) {
        Ok(_) if line.len() as u64 > ANSWER_MAX => Err(Failure::Garbled(format!(
            "an event of more than {ANSWER_MAX} bytes"
        ))),
        Ok(_) => Ok(line.ends_with(b"\n")),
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
    let line = |why: &str| crate::history::line_of(why, 300);
    match serde_json::from_slice::<Problem>(body) {
        Ok(problem) => Failure::Status(code, line(&problem.detail)),
        // Only the host itself knows that a mind is not there: a proxy says so of a host that starts again.
        Err(_) if code == 404 => Failure::Unreached(format!(
            "something else answered 404: {}",
            line(&String::from_utf8_lossy(body))
        )),
        Err(_) => Failure::Status(code, line(&String::from_utf8_lossy(body))),
    }
}
