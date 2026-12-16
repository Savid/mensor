//! mensor's HTTP API (`/v1/minds`), reached through `curl`: TLS without a crate of its own, and no async runtime. The
//! token goes to `curl` on its standard input as a config line, not in its arguments. Every request ends by a
//! deadline, and an answer is read to a bound.

use std::fmt::Write as _;
use std::io::{Read as _, Write as _};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::history::Entry;

/// How long one HTTP request may take, its connection included.
const REQUEST: Duration = Duration::from_secs(30);
/// The most bytes of one answer read: a page of 512 items, images left out, is far less.
const ANSWER_MAX: u64 = 8 * 1024 * 1024;
/// What follows an answer's body on `curl`'s output: the HTTP status.
const STATUS_MARK: &str = "\n@@mind-harness-status ";
/// A request that may be sent again is, this many more times, this far apart.
const RETRIES: u32 = 2;
const RETRY_DELAY: Duration = Duration::from_millis(500);

/// Why a request got no answer it could use.
#[derive(Debug, PartialEq, Eq)]
pub enum Failure {
    /// The deadline passed before an answer came.
    Late,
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
            Failure::Late | Failure::Garbled(_) => false,
        }
    }

    /// One line for the caller.
    pub fn describe(&self) -> String {
        match self {
            Failure::Late => "the host did not answer in the time given".to_owned(),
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
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Status {
    /// Its name.
    pub name: String,
    /// `idle`, `thinking`, `working`, `waiting` or `ended`.
    pub state: String,
    /// Its hands that are connected.
    pub hands: Vec<String>,
    /// The hands its turn waits for.
    pub waiting: Vec<String>,
    /// How many items its history holds.
    pub length: u64,
}

#[derive(Deserialize)]
struct Page {
    items: Vec<Value>,
    next: Option<u64>,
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
            return Err("MIND_TOKEN holds a character a header cannot carry".to_owned());
        }
        if !base.contains("://") {
            return Err(format!("the policy's url {base:?} has no scheme"));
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

    /// One page of `GET /v1/minds/{m}/history?after=`: up to 512 items from index `from`, and the index after them.
    pub fn history(
        &self,
        mind: &str,
        from: u64,
        until: Instant,
    ) -> Result<(Vec<Entry>, u64), Failure> {
        let page: Page = self.call(
            "GET",
            &format!("/v1/minds/{mind}/history?after={from}"),
            None,
            until,
        )?;
        let mut index = from;
        let mut items = Vec::with_capacity(page.items.len());
        for item in page.items {
            items.push(Entry::new(index, item));
            index = index
                .checked_add(1)
                .ok_or_else(|| Failure::Garbled("past the last index".to_owned()))?;
        }
        Ok((items, page.next.unwrap_or(index).max(from)))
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

    /// One request: its body on a 2xx status, else why not.
    fn once(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        until: Instant,
    ) -> Result<Vec<u8>, Failure> {
        let left = until.saturating_duration_since(Instant::now()).min(REQUEST);
        if left < Duration::from_millis(100) {
            return Err(Failure::Late);
        }
        let mut config = "header = \"Accept: application/json\"\n".to_owned();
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
            .args(["--max-filesize", &ANSWER_MAX.to_string()])
            .args(["--request", method])
            .args(["--write-out", &format!("{STATUS_MARK}%{{http_code}}")])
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
                Failure::Unreached(harness_kit::reply::clip(why.trim(), 300).to_owned())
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
        let why = serde_json::from_slice::<Problem>(&stdout).map_or_else(
            |_| harness_kit::reply::clip(&String::from_utf8_lossy(&stdout), 300).to_owned(),
            |p| p.detail,
        );
        Err(Failure::Status(code, crate::history::line_of(&why, 300)))
    }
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
