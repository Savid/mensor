//! Amp's Threads API (`/api/v2`), reached through `curl`: TLS without a crate of its own, and no async runtime. The key
//! goes to `curl` on its standard input as a config line, never in its arguments or environment, and is cut out of any
//! text the API or `curl` answers with. Every request ends by a deadline.

use std::fmt::Write as _;
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

/// How long one HTTP request may take, its connection included.
const REQUEST: Duration = Duration::from_secs(30);
/// The most bytes of one answer kept.
const ANSWER_MAX: u64 = 8 * 1024 * 1024;
/// What follows an answer's body on `curl`'s output: the HTTP status.
const STATUS_MARK: &str = "\n@@amp-harness-status ";
/// A request that may be sent again is, this many more times, this far apart.
const RETRIES: u32 = 2;
const RETRY_DELAY: Duration = Duration::from_secs(1);
/// The environment `curl` keeps: where to find programs and trusted certificates. No proxy, no home, no key.
const KEPT_ENV: [&str; 4] = ["PATH", "SSL_CERT_FILE", "SSL_CERT_DIR", "CURL_CA_BUNDLE"];

/// Why a request got no answer it could use.
#[derive(Debug, PartialEq, Eq)]
pub enum Failure {
    /// No key was given to the harness.
    NoKey,
    /// The deadline passed before an answer came.
    Late,
    /// The API was not reached, or did not answer: `curl`'s own words.
    Unreached(String),
    /// The API answered with an error status and its `error`.
    Status(u16, String),
    /// The answer ran past `ANSWER_MAX` bytes, and was not read further.
    TooLong,
}

impl Failure {
    /// Whether the same request may be sent again: nothing came back, or the server failed or was busy.
    pub fn retriable(&self) -> bool {
        match self {
            Failure::Unreached(_) => true,
            Failure::Status(code, _) => matches!(code, 408 | 429) || *code >= 500,
            Failure::NoKey | Failure::Late | Failure::TooLong => false,
        }
    }

    /// One line for the caller.
    pub fn describe(&self) -> String {
        match self {
            Failure::NoKey => "AMP_API_KEY is not set for the harness".to_owned(),
            Failure::Late => "Amp did not answer in the time given".to_owned(),
            Failure::Unreached(why) => format!("Amp was not reached: {why}"),
            Failure::TooLong => format!("Amp answered more than {ANSWER_MAX} bytes"),
            Failure::Status(400, why) => {
                format!("Amp refused the request as malformed (400: {why})")
            }
            Failure::Status(402, why) => {
                format!("Amp: the token's owner is out of credits (402: {why})")
            }
            Failure::Status(409, why) => format!("the thread is archived (409: {why})"),
            Failure::Status(429, why) => format!("Amp: too many requests this minute (429: {why})"),
            Failure::Status(code, why) => format!("Amp answered {code}: {why}"),
        }
    }
}

/// A thread as the API describes it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Meta {
    /// Its id, `T-…`.
    pub id: String,
    /// `working`, `idle`, `awaiting_approval` or `error`; `None` until the agent first reports.
    pub state: Option<String>,
    /// When the agent reported `state`, in ms since the epoch.
    pub state_at: Option<u64>,
    /// When the thread was created, in ms since the epoch.
    pub created: Option<u64>,
    /// Its labels, as Amp keeps them.
    pub labels: Vec<String>,
}

impl Meta {
    fn from(value: &Value) -> Option<Meta> {
        let state = &value["agentState"];
        Some(Meta {
            id: value["id"].as_str()?.to_owned(),
            state: state["state"].as_str().map(str::to_owned),
            state_at: state["updatedAt"].as_str().and_then(crate::time::parse),
            created: value["createdAt"].as_str().and_then(crate::time::parse),
            labels: value["labels"]
                .as_array()
                .map(|l| {
                    l.iter()
                        .filter_map(|l| l.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default(),
        })
    }
}

/// A thread just created.
pub struct Created {
    /// Its id, `T-…`.
    pub id: String,
    /// Where a person opens it.
    pub url: String,
    /// The model it runs on, if the API says.
    pub model: Option<String>,
    /// Its agent mode, if the API says.
    pub mode: Option<String>,
}

/// One page of a list, and the cursor of the next.
pub(crate) struct Page<T> {
    pub items: Vec<T>,
    pub next: Option<String>,
}

/// Amp's API at one base URL, asked with one key, through `curl`.
pub struct Api {
    base: String,
    origin: String,
    key: Option<String>,
    curl: String,
}

impl Api {
    /// The API at `base`, such as `https://ampcode.com/api/v2`, asked with `key`. A base [`endpoint`] refuses, or a
    /// key holding a character a config line cannot carry, is refused.
    pub fn new(base: &str, key: Option<String>) -> Result<Api, String> {
        let carried = |c: char| c.is_ascii_graphic() && c != '"' && c != '\\';
        if key
            .as_ref()
            .is_some_and(|k| k.is_empty() || !k.chars().all(carried))
        {
            return Err("AMP_API_KEY holds a character a header cannot carry".to_owned());
        }
        let origin = endpoint(base)?;
        Ok(Api {
            base: base.trim_end_matches('/').to_owned(),
            origin,
            key,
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

    /// The scheme and host of the API, which serve the threads' own pages too.
    pub fn origin(&self) -> &str {
        &self.origin
    }

    /// `text` with the key cut out.
    pub fn scrub(&self, text: &str) -> String {
        match &self.key {
            Some(key) => text.replace(key.as_str(), "<key>"),
            None => text.to_owned(),
        }
    }

    /// `POST /threads`, never sent twice: the API has no idempotency key for it.
    pub fn create(&self, body: &Value, until: Instant) -> Result<Created, Failure> {
        let answer = self.call("POST", "/threads", Some(body), until, 0)?;
        let thread = &answer["thread"];
        let text = |name: &str| thread[name].as_str().map(str::to_owned);
        match (text("id"), text("url")) {
            (Some(id), Some(url)) => Ok(Created {
                id,
                url,
                model: text("model"),
                mode: text("agentMode"),
            }),
            _ => Err(Failure::Unreached(
                "the thread created has no id or url".to_owned(),
            )),
        }
    }

    /// `POST /threads/{id}/messages`: a follow-up, under the idempotency key in `body`.
    pub fn post(&self, thread: &str, body: &Value, until: Instant) -> Result<(), Failure> {
        let path = format!("/threads/{thread}/messages");
        self.call("POST", &path, Some(body), until, RETRIES)
            .map(drop)
    }

    /// `GET /threads/{id}/metadata`.
    pub fn metadata(&self, thread: &str, until: Instant) -> Result<Meta, Failure> {
        let path = format!("/threads/{thread}/metadata");
        let answer = self.call("GET", &path, None, until, RETRIES)?;
        Meta::from(&answer)
            .ok_or_else(|| Failure::Unreached("the thread's metadata has no id".to_owned()))
    }

    /// One page of `GET /threads/{id}/messages`, oldest first.
    pub(crate) fn messages(
        &self,
        thread: &str,
        cursor: Option<&str>,
        until: Instant,
    ) -> Result<Page<Value>, Failure> {
        let answer = self.page(
            &format!("/threads/{thread}/messages"),
            &[100, 20, 1],
            cursor,
            until,
        )?;
        let items = answer["messages"].as_array().cloned().unwrap_or_default();
        Ok(Page {
            items,
            next: next(&answer),
        })
    }

    /// One page of `GET /user/threads`, most recently updated first.
    pub(crate) fn threads(
        &self,
        cursor: Option<&str>,
        until: Instant,
    ) -> Result<Page<Meta>, Failure> {
        let answer = self.page("/user/threads", &[50, 10, 1], cursor, until)?;
        let items = answer["threads"]
            .as_array()
            .map(|t| t.iter().filter_map(Meta::from).collect())
            .unwrap_or_default();
        Ok(Page {
            items,
            next: next(&answer),
        })
    }

    /// One page of a listing, asked again for fewer items while its answer runs past `ANSWER_MAX`.
    fn page(
        &self,
        path: &str,
        limits: &[u32],
        cursor: Option<&str>,
        until: Instant,
    ) -> Result<Value, Failure> {
        for &limit in limits {
            match self.call("GET", &listing(path, limit, cursor), None, until, RETRIES) {
                Err(Failure::TooLong) => {}
                answer => return answer,
            }
        }
        Err(Failure::TooLong)
    }

    /// One request, sent up to `retries` more times while it fails retriably and time is left. The retries are here
    /// and not `curl --retry`'s, whose attempts each take their own `--max-time` and so can outlast the deadline.
    fn call(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        until: Instant,
        retries: u32,
    ) -> Result<Value, Failure> {
        let mut tries = 0;
        loop {
            match self.once(method, path, body, until) {
                Err(failure)
                    if failure.retriable()
                        && tries < retries
                        && until.saturating_duration_since(Instant::now()) > RETRY_DELAY =>
                {
                    tries += 1;
                    std::thread::sleep(RETRY_DELAY);
                }
                other => return other,
            }
        }
    }

    /// One request: its JSON answer on a 2xx status, else why not.
    fn once(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        until: Instant,
    ) -> Result<Value, Failure> {
        let key = self.key.as_deref().ok_or(Failure::NoKey)?;
        let left = until.saturating_duration_since(Instant::now()).min(REQUEST);
        if left < Duration::from_millis(100) {
            return Err(Failure::Late);
        }
        let mut config = format!(
            "header = \"Authorization: Bearer {key}\"\nheader = \"Accept: application/json\"\n"
        );
        if let Some(body) = body {
            config.push_str("header = \"Content-Type: application/json\"\n");
            let _ = writeln!(config, "data-binary = \"{}\"", quoted(&body.to_string()));
        }
        let mut command = Command::new(&self.curl);
        command.env_clear();
        for name in KEPT_ENV {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        // `-q` only works first: it keeps `curl` from reading a `.curlrc`.
        let mut child = command
            .args([
                "-q",
                "--globoff",
                "--config",
                "-",
                "--silent",
                "--show-error",
            ])
            .args(["--proto", "=https,http"])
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
                Ok(()) => Failure::TooLong,
            });
        }
        let mut out = child
            .wait_with_output()
            .map_err(|e| Failure::Unreached(format!("curl failed: {e}")))?;
        out.stdout = stdout;
        let unreached = || {
            if Instant::now() >= until {
                Failure::Late
            } else {
                let why = String::from_utf8_lossy(&out.stderr);
                Failure::Unreached(self.scrub(harness_kit::reply::clip(why.trim(), 300)))
            }
        };
        // 63: `--max-filesize` stopped it.
        if out.status.code() == Some(63) {
            return Err(Failure::TooLong);
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let Some((body, code)) = text.rsplit_once(STATUS_MARK) else {
            return Err(unreached());
        };
        let code: u16 = code.trim().parse().unwrap_or(0);
        if !out.status.success() || code == 0 {
            return Err(unreached());
        }
        let answer: Value = if body.trim().is_empty() {
            Value::Null
        } else {
            serde_json::from_str(body).unwrap_or(Value::Null)
        };
        if (200..300).contains(&code) {
            return Ok(answer);
        }
        let why = answer["error"].as_str().map_or_else(
            || harness_kit::reply::clip(body, 300).to_owned(),
            str::to_owned,
        );
        Err(Failure::Status(code, self.scrub(&why)))
    }
}

/// Checks an API base URL and gives its origin: `https` to any host, or `http` to loopback named exactly; with no
/// user, query or fragment, nothing `curl` would glob, and a numeric port if any.
pub fn endpoint(url: &str) -> Result<String, String> {
    let refuse = |why: &str| Err(format!("the policy's api {url:?} {why}"));
    if !url
        .chars()
        .all(|c| c.is_ascii_graphic() && !"\"\\'`<>{}|^?#".contains(c))
    {
        return refuse("holds a character a URL here may not");
    }
    let Some((scheme, rest)) = url.split_once("://") else {
        return refuse("has no scheme");
    };
    let authority = rest.split('/').next().unwrap_or_default();
    if authority.contains('@') {
        return refuse("names a user");
    }
    let (host, port) = if authority.starts_with('[') {
        match authority.find(']') {
            Some(end) => authority.split_at(end + 1),
            None => return refuse("has an unclosed IPv6 host"),
        }
    } else {
        authority.split_at(authority.find(':').unwrap_or(authority.len()))
    };
    let numeric = |p: &str| (1..=5).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit());
    if !port.is_empty() && !port.strip_prefix(':').is_some_and(numeric) {
        return refuse("has a port that is not a number");
    }
    match scheme {
        _ if host.is_empty() => return refuse("has no host"),
        "https" => {}
        "http" if ["127.0.0.1", "localhost", "[::1]"].contains(&host) => {}
        "http" => return refuse("is http to a host not loopback"),
        _ => return refuse("is not https"),
    }
    Ok(format!("{scheme}://{authority}"))
}

/// `path?limit=N[&cursor=C]`, the cursor escaped.
fn listing(path: &str, limit: u32, cursor: Option<&str>) -> String {
    let mut url = format!("{path}?limit={limit}");
    if let Some(cursor) = cursor {
        url.push_str("&cursor=");
        for b in cursor.bytes() {
            if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
                url.push(b as char);
            } else {
                let _ = write!(url, "%{b:02X}");
            }
        }
    }
    url
}

fn next(answer: &Value) -> Option<String> {
    answer["nextCursor"]
        .as_str()
        .filter(|c| !c.is_empty())
        .map(str::to_owned)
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

#[cfg(test)]
mod tests {
    use super::endpoint;

    #[test]
    fn an_api_is_https_or_http_to_loopback_named_exactly() {
        for (url, origin) in [
            ("https://ampcode.com/api/v2", "https://ampcode.com"),
            (
                "https://amp.acme.dev:8443/api/v2",
                "https://amp.acme.dev:8443",
            ),
            ("http://127.0.0.1:4000/api/v2", "http://127.0.0.1:4000"),
            ("http://localhost/api/v2", "http://localhost"),
            ("http://[::1]:9/api/v2", "http://[::1]:9"),
        ] {
            assert_eq!(endpoint(url).as_deref(), Ok(origin), "{url}");
        }
        for url in [
            "http://ampcode.com/api/v2",
            "http://127.0.0.1.evil.com/api/v2",
            "http://localhost.evil.com:80/api/v2",
            "http://127.0.0.1@evil.com/api/v2",
            "https://user:pw@ampcode.com/api/v2",
            "https://user@ampcode.com/api/v2",
            "http://127.0.0.1:80\\@evil.com/",
            "http://[::1].evil.com/",
            "http://127.0.0.1:x/",
            "ftp://ampcode.com/",
            "https:///api/v2",
            "https://ampcode.com/api/v2?x=1",
            "https://ampcode.com/{a,b}",
            "ampcode.com/api/v2",
        ] {
            assert!(endpoint(url).is_err(), "{url}");
        }
    }
}
