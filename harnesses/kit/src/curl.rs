//! A bearer-token HTTP API reached through `curl`: TLS without a crate, and no async runtime. The token and the body go
//! on its standard input, not in its arguments, and so does the URL, which may hold a password; every request ends by a deadline and every answer is read to a bound.

use std::fmt::Write as _;
use std::io::{Read, Write as _};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::caller;

/// How long one request may take, its connection included.
const REQUEST: Duration = Duration::from_secs(30);
/// The least time left a request is sent with.
const LEAST: Duration = Duration::from_millis(100);
/// The most bytes of one answer read.
pub const ANSWER_MAX: u64 = 8 * 1024 * 1024;
/// The variables `curl` is given: what it finds itself, a proxy and certificates by. No credential in this process's
/// environment is among them, as another process of its user could read it there.
const PASSED: [&str; 15] = [
    "PATH",
    "LD_LIBRARY_PATH",
    "HOME",
    "TMPDIR",
    "CURL_CA_BUNDLE",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "http_proxy",
    "https_proxy",
    "HTTPS_PROXY",
    "all_proxy",
    "ALL_PROXY",
    "no_proxy",
    "NO_PROXY",
    "ANDROID_ROOT",
];
/// What follows an answer's body on `curl`'s output: the HTTP status.
const STATUS_MARK: &str = "\n@@harness-status ";

/// Why a request got no answer.
#[derive(Debug, PartialEq, Eq)]
pub enum Failure {
    /// The deadline passed.
    Late,
    /// Nothing answered: `curl`'s own words.
    Unreached(String),
    /// The answer ran past `ANSWER_MAX`.
    TooLong,
    /// What was asked is known to have ended, so nothing was sent.
    Down,
}

/// Whether a request answered `code` may be sent again.
pub fn retriable(code: u16) -> bool {
    matches!(code, 408 | 429) || code >= 500
}

/// An API at one base URL, asked with a token if it has one.
pub struct Curl {
    base: String,
    token: Option<String>,
    program: String,
    up: Option<Box<dyn Fn() -> bool + Send>>,
}

impl Curl {
    /// The API at `base`; `None` for a token a header cannot carry.
    pub fn new(base: &str, token: Option<String>) -> Option<Curl> {
        let carried = |c: char| c.is_ascii_graphic() && c != '"' && c != '\\';
        if token
            .as_ref()
            .is_some_and(|t| t.is_empty() || !t.chars().all(carried))
        {
            return None;
        }
        Some(Curl {
            base: base.trim_end_matches('/').to_owned(),
            token,
            program: "curl".to_owned(),
            up: None,
        })
    }

    /// Another `curl`, for tests.
    #[doc(hidden)]
    pub fn program(&mut self, program: &str) {
        program.clone_into(&mut self.program);
    }

    /// Asks from now on only while `up` says what is asked still runs: past its end its port may be anyone's, who would
    /// be sent the token.
    pub fn only_while(&mut self, up: impl Fn() -> bool + Send + 'static) {
        self.up = Some(Box::new(up));
    }

    /// Whether the API is on this machine.
    fn local(&self) -> bool {
        ["http://127.", "http://localhost", "http://[::1]"]
            .iter()
            .any(|local| self.base.starts_with(local))
    }

    /// `curl` asking, its output piped, until `until`.
    pub fn spawn(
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
        if self.up.as_ref().is_some_and(|up| !up()) {
            return Err(Failure::Down);
        }
        let mut config = format!("url = \"{}\"\n", quoted(&format!("{}{path}", self.base)));
        if let Some(token) = &self.token {
            let _ = writeln!(config, "header = \"Authorization: Bearer {token}\"");
        }
        if let Some(body) = body {
            config.push_str("header = \"Content-Type: application/json\"\n");
            let _ = writeln!(config, "data-binary = \"{}\"", quoted(&body.to_string()));
        }
        let mut command = Command::new(&self.program);
        // No proxy reaches this machine from without, and a proxy's address may hold a password.
        let passed = PASSED
            .iter()
            .filter(|name| !self.local() || !name.to_ascii_lowercase().ends_with("proxy"));
        command
            .env_clear()
            .envs(passed.filter_map(|name| Some((name, std::env::var_os(name)?))));
        // `-q` only works first: it keeps `curl` from reading a `.curlrc`, which could change what it prints.
        command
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
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command
            .spawn()
            .map_err(|e| Failure::Unreached(format!("curl could not start: {e}")))?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(config.as_bytes())
                .map_err(|e| Failure::Unreached(format!("curl took no config: {e}")))?;
        }
        Ok(child)
    }

    /// One request, sent up to `retries` more times, `delay` apart, while it may be and time is left: the last try's
    /// status and body, and whether some try may have been carried out with nothing to say so: it was sent and got no
    /// answer, or a 408 or 5xx, as from a proxy that lost it. The retries are here and not `curl --retry`'s, whose
    /// attempts each take their own `--max-time` and so can outlast the deadline. A `GET` is not sent again once whoever
    /// asked the harness has gone or a `stop` waits.
    pub fn ask(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        until: Instant,
        retries: u32,
        delay: Duration,
    ) -> (Result<(u16, Vec<u8>), Failure>, bool) {
        let (mut tries, mut unsure) = (0, false);
        loop {
            let (answer, sent) = self.once(method, path, body, until);
            unsure |= sent
                && match &answer {
                    Ok((code, _)) => *code == 408 || *code >= 500,
                    Err(_) => true,
                };
            let again = match &answer {
                Ok((code, _)) => retriable(*code),
                Err(failure) => matches!(failure, Failure::Unreached(_)),
            };
            if !again
                || tries >= retries
                || until.saturating_duration_since(Instant::now()) <= delay
            {
                return (answer, unsure);
            }
            tries += 1;
            if method != "GET" {
                std::thread::sleep(delay);
            } else if caller::wait(delay) {
                return (answer, unsure);
            }
        }
    }

    /// One request, cut at `REQUEST`: one so cut with the caller's time left got no answer, and is not late. And whether
    /// it may have been sent.
    fn once(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        until: Instant,
    ) -> (Result<(u16, Vec<u8>), Failure>, bool) {
        let most = ANSWER_MAX + STATUS_MARK.len() as u64 + 3;
        let child = self.spawn(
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
        );
        let mut child = match child {
            Ok(child) => child,
            Err(failure) => return (Err(failure), false),
        };
        // `--max-filesize` misses an answer whose size is not given ahead, such as a chunked one, so the output is cut
        // here too: the body at its bound, the status mark and a status, and one byte more to tell it went past.
        let mut out = Vec::new();
        let read = child
            .stdout
            .take()
            .map_or(Ok(0), |pipe| pipe.take(most + 1).read_to_end(&mut out));
        if read.is_err() || out.len() as u64 > most {
            let _ = child.kill();
            let _ = child.wait();
            let failure = read.map_or_else(
                |e| Failure::Unreached(format!("curl's output was not read: {e}")),
                |_| Failure::TooLong,
            );
            return (Err(failure), true);
        }
        let ended = match child.wait_with_output() {
            Ok(ended) => ended,
            Err(e) => return (Err(Failure::Unreached(format!("curl failed: {e}"))), true),
        };
        // 63: past `--max-filesize`.
        if ended.status.code() == Some(63) {
            return (Err(Failure::TooLong), true);
        }
        // 5 to 7, 35 and 60: a name not resolved, no connection, or none that TLS trusts.
        let sent = !matches!(ended.status.code(), Some(5..=7 | 35 | 60));
        let mark = out
            .windows(STATUS_MARK.len())
            .rposition(|w| w == STATUS_MARK.as_bytes());
        let code = mark
            .and_then(|at| {
                std::str::from_utf8(&out[at + STATUS_MARK.len()..])
                    .ok()?
                    .trim()
                    .parse()
                    .ok()
            })
            .unwrap_or(0);
        let answer = match mark {
            Some(at) if ended.status.success() && code != 0 => {
                out.truncate(at);
                Ok((code, out))
            }
            _ if Instant::now() >= until => Err(Failure::Late),
            _ => Err(Failure::Unreached(
                String::from_utf8_lossy(&ended.stderr).trim().to_owned(),
            )),
        };
        (answer, sent)
    }
}

/// `text` inside a curl config's double quotes. JSON holds no raw line break or tab.
fn quoted(text: &str) -> String {
    text.replace('\\', "\\\\").replace('"', "\\\"")
}
