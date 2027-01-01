//! Amp's Threads API (`/api/v2`), reached through `curl`: TLS without a crate of its own, and no async runtime. The key
//! goes to `curl` on its standard input as a config line, not in its arguments. Every request ends by a deadline.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Read};
use std::time::{Duration, Instant};

use harness_kit::curl::{self, ANSWER_MAX, Curl};
use serde_json::{Value, json};

use crate::state::State;

/// A request that may be sent again is, this many more times, this far apart.
pub(crate) const RETRIES: u32 = 2;
const RETRY_DELAY: Duration = Duration::from_secs(1);
/// How long reading what an event stream opens with may take.
pub(crate) const LIVE: Duration = Duration::from_secs(10);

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
    /// The last allowed page still had a successor.
    HistoryLimit,
    /// Threads came without their labels.
    NoLabels,
    /// The harness did not ask: why not.
    Refused(String),
}

impl Failure {
    /// Whether the same request may be sent again: nothing came back, or the server failed or was busy.
    pub fn retriable(&self) -> bool {
        match self {
            Failure::Unreached(_) => true,
            Failure::Status(code, _) => curl::retriable(*code),
            Failure::NoKey
            | Failure::Late
            | Failure::TooLong
            | Failure::HistoryLimit
            | Failure::NoLabels
            | Failure::Refused(_) => false,
        }
    }

    /// One line for the caller.
    pub fn describe(&self) -> String {
        match self {
            Failure::NoKey => {
                "AMP_API_KEY was not set when the harness's daemon started: stop it, and start it \
with the key set"
                    .to_owned()
            }
            Failure::Late => "Amp did not answer in the time given".to_owned(),
            Failure::Unreached(why) => format!("Amp gave no usable answer: {why}"),
            Failure::NoLabels => {
                "AMP_API_KEY may not read labels, so a key's thread cannot be found: it needs \
amp.api:threads.contents:read"
                    .to_owned()
            }
            Failure::HistoryLimit => "message history exceeds the page limit".to_owned(),
            Failure::TooLong => format!("Amp answered more than {ANSWER_MAX} bytes"),
            Failure::Refused(why) => why.clone(),
            Failure::Status(400, why) => {
                format!("Amp refused the request as malformed (400: {why})")
            }
            Failure::Status(401, why) => format!("Amp refused AMP_API_KEY (401: {why})"),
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
    pub state: Option<State>,
    /// When the agent reported `state`, in ms since the epoch.
    pub state_at: Option<u64>,
    /// When the thread was created, in ms since the epoch.
    pub created: Option<u64>,
    /// When it was last updated, in ms since the epoch.
    pub updated: Option<u64>,
    /// Its direct parent as reported by Amp, if any.
    pub parent: Option<String>,
    /// Whether it is archived: its agent is stopped and it takes no message.
    pub archived: bool,
    /// Its labels, as Amp keeps them; `None` if the key may not read them.
    pub labels: Option<Vec<String>>,
}

impl Meta {
    fn from(value: &Value) -> Option<Meta> {
        let state = &value["agentState"];
        let parent = match &value["parentThreadID"] {
            Value::Null => None,
            Value::String(id) if !id.is_empty() => Some(id.clone()),
            _ => return None,
        };
        Some(Meta {
            id: value["id"].as_str().filter(|s| !s.is_empty())?.to_owned(),
            state: state["state"].as_str().map(State::from),
            state_at: state["updatedAt"].as_str().and_then(crate::time::parse),
            created: value["createdAt"].as_str().and_then(crate::time::parse),
            updated: value["updatedAt"].as_str().and_then(crate::time::parse),
            parent,
            archived: value["archived"] == true,
            labels: value["labels"].as_array().map(|l| {
                l.iter()
                    .filter_map(|l| l.as_str().map(str::to_owned))
                    .collect()
            }),
        })
    }
}

/// What a thread's agent last reported.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Turn {
    pub state: State,
    /// When, in ms since the epoch.
    pub at: u64,
}

impl Turn {
    /// Whether the turn has not ended.
    pub(crate) fn works(&self) -> bool {
        !matches!(self.state, State::Idle | State::Error)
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
}

/// One page of a list, and the cursor of the next.
pub(crate) struct Page<T> {
    pub items: Vec<T>,
    pub next: Option<String>,
    /// Of a thread's messages: the thread's last event as of this page.
    pub event: Option<u64>,
}

/// Why what was to change something got no answer, and whether it may have been done all the same.
type Unsure = (Failure, bool);

/// Amp's API at one base URL, asked with one key, through `curl`.
pub struct Api {
    origin: String,
    /// `None` without a key.
    curl: Option<Curl>,
}

impl Api {
    /// The API at `base`, such as `https://ampcode.com/api/v2`, asked with `key`. A base with no scheme, or a key
    /// holding a character a config line cannot carry, is refused.
    pub fn new(base: &str, key: Option<String>) -> Result<Api, String> {
        let curl = match key {
            None => None,
            Some(key) => Some(
                Curl::new(base, Some(key))
                    .ok_or("AMP_API_KEY holds a character a header cannot carry")?,
            ),
        };
        let origin = origin(base)?;
        Ok(Api { origin, curl })
    }

    /// The same API through another `curl`, for tests that look at how it is run.
    #[doc(hidden)]
    #[must_use]
    pub fn with_curl(mut self, curl: &str) -> Api {
        if let Some(ours) = &mut self.curl {
            ours.program(curl);
        }
        self
    }

    /// The scheme and host of the API, which serve the threads' own pages too.
    pub fn origin(&self) -> &str {
        &self.origin
    }

    /// `POST /threads`, never sent twice: the API has no idempotency key for it.
    pub fn create(&self, body: &Value, until: Instant) -> Result<Created, Unsure> {
        let answer = self.send("POST", "/threads", Some(body), until, 0)?;
        let thread = &answer["thread"];
        let text = |name: &str| thread[name].as_str().map(str::to_owned);
        let (Some(id), Some(url)) = (text("id"), text("url")) else {
            let why = "the thread created has no id or url".to_owned();
            return Err((Failure::Unreached(why), true));
        };
        Ok(Created {
            id,
            url,
            model: text("model"),
        })
    }

    /// `POST /threads/{id}/messages`: a follow-up, under the idempotency key in `body`.
    pub fn post(&self, thread: &str, body: &Value, until: Instant) -> Result<(), Unsure> {
        let path = format!("/threads/{thread}/messages");
        self.send("POST", &path, Some(body), until, RETRIES)
            .map(drop)
    }

    /// Interrupt only the current turn. A retry after a lost response could stop the next turn.
    pub fn interrupt(&self, thread: &str, until: Instant) -> Result<(), Unsure> {
        let path = format!("/threads/{thread}/interrupt");
        self.send("POST", &path, None, until, 0).map(drop)
    }

    /// Archives a thread, by `PATCH /experimental/threads/{id}`: that stops its agent, and its schedules wake it no more.
    pub(crate) fn archive(&self, thread: &str, until: Instant) -> Result<(), Failure> {
        let path = format!("/experimental/threads/{thread}");
        self.call(
            "PATCH",
            &path,
            Some(&json!({"archived": true})),
            until,
            RETRIES,
        )
        .map(drop)
    }

    /// `GET /threads/{id}/metadata`.
    pub fn metadata(&self, thread: &str, until: Instant) -> Result<Meta, Failure> {
        self.meta(thread, until, RETRIES)
    }

    /// The same, asked for once, by who looks again anyway.
    pub(crate) fn glance(&self, thread: &str, until: Instant) -> Result<Meta, Failure> {
        self.meta(thread, until, 0)
    }

    fn meta(&self, thread: &str, until: Instant, retries: u32) -> Result<Meta, Failure> {
        let path = format!("/threads/{thread}/metadata");
        let answer = self.call("GET", &path, None, until, retries)?;
        Meta::from(&answer)
            .filter(|meta| meta.id == thread)
            .ok_or_else(|| {
                Failure::Unreached("the metadata does not identify this thread".to_owned())
            })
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
        let items = answer["messages"]
            .as_array()
            .cloned()
            .ok_or_else(|| Failure::Unreached("Amp returned no messages page".to_owned()))?;
        Ok(Page {
            items,
            next: next(&answer)?,
            event: answer["eventCursor"].as_u64(),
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
            .and_then(|threads| threads.iter().map(Meta::from).collect::<Option<Vec<_>>>())
            .ok_or_else(|| Failure::Unreached("invalid threads page".to_owned()))?;
        Ok(Page {
            items,
            next: next(&answer)?,
            event: None,
        })
    }

    /// What the agents of the owner's threads do now, by id: the snapshot that `GET /user/threads/events` opens with.
    /// Unlike the metadata and the plain list it does not trail them. A thread is not on it before its first report, nor
    /// once archived.
    pub(crate) fn live(
        &self,
        until: Instant,
        retries: u32,
    ) -> Result<BTreeMap<String, Turn>, Failure> {
        self.snapshot(
            "/user/threads/events",
            until,
            retries,
            |live: &mut BTreeMap<_, _>, event| {
                if event["type"] != "thread" {
                    return Ok(());
                }
                let meta = Meta::from(&event["thread"]);
                let Some((meta, state)) = meta.and_then(|m| Some((m.clone(), m.state?))) else {
                    return Err(broken("holds a thread with no id or state"));
                };
                if meta.archived {
                    live.remove(&meta.id);
                } else {
                    let at = meta.state_at.unwrap_or(0);
                    live.insert(meta.id, Turn { state, at });
                }
                Ok(())
            },
        )
    }

    /// The error that stopped the agent of `thread`, in Amp's words, as the thread's events tell it after `event`; empty
    /// if none did. Amp gives it nowhere else. It repeats it on every connect, though its documentation does not say so.
    pub(crate) fn error(
        &self,
        thread: &str,
        event: Option<u64>,
        until: Instant,
    ) -> Result<String, Failure> {
        let path = format!("/threads/{thread}/events?cursor={}", event.unwrap_or(0));
        let until = until.min(Instant::now() + LIVE);
        self.snapshot(&path, until, RETRIES, |error: &mut String, event| {
            if event["type"] == "agent_state" {
                let said = event["error"].as_str().unwrap_or_default();
                harness_kit::reply::clip(said, 300).clone_into(error);
            }
            Ok(())
        })
    }

    /// What `take` makes of the events that the stream at `path` opens with.
    fn snapshot<T: Default>(
        &self,
        path: &str,
        until: Instant,
        retries: u32,
        take: impl Fn(&mut T, &Value) -> Result<(), Failure>,
    ) -> Result<T, Failure> {
        let curl = self.curl.as_ref().ok_or(Failure::NoKey)?;
        let mut tries = 0;
        loop {
            let mut child = curl.spawn(
                "GET",
                path,
                None,
                until.min(Instant::now() + LIVE),
                &["--no-buffer", "--write-out", "\n%{http_code}"],
            )?;
            let answer = child.stdout.take().map_or_else(
                || Err(Failure::Unreached("curl gave no output".to_owned())),
                |pipe| opening(BufReader::new(pipe.take(ANSWER_MAX)), &take),
            );
            // The stream goes on after its snapshot.
            let _ = child.kill();
            let _ = child.wait();
            match answer {
                Err(_) if Instant::now() >= until => return Err(Failure::Late),
                Err(failure)
                    if failure.retriable()
                        && tries < retries
                        && until.saturating_duration_since(Instant::now()) > RETRY_DELAY =>
                {
                    tries += 1;
                    std::thread::sleep(RETRY_DELAY);
                }
                answer => return answer,
            }
        }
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

    /// One request, sent up to `retries` more times while it may be: its JSON answer on a 2xx status, else why not.
    fn call(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        until: Instant,
        retries: u32,
    ) -> Result<Value, Failure> {
        self.send(method, path, body, until, retries)
            .map_err(|(failure, _)| failure)
    }

    /// The same, and if it failed, whether it may have been carried out.
    fn send(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        until: Instant,
        retries: u32,
    ) -> Result<Value, Unsure> {
        let curl = self.curl.as_ref().ok_or((Failure::NoKey, false))?;
        let (answer, unsure) = curl.ask(method, path, body, until, retries, RETRY_DELAY);
        let (code, body) = answer.map_err(|failure| (failure.into(), unsure))?;
        if !(200..300).contains(&code) {
            // Amp gives a 503 when it could not check the rate limit, and has done nothing. A try before may have.
            return Err((refusal(code, &body), unsure && (code != 503 || retries > 0)));
        }
        match serde_json::from_slice(&body).or_else(|_| serde_json::from_slice(&mended(&body))) {
            Err(_) if !body.is_empty() => {
                let why = "the answer is not JSON".to_owned();
                Err((Failure::Unreached(why), true))
            }
            answer => Ok(answer.unwrap_or(Value::Null)),
        }
    }
}

/// An error status, with Amp's words for it in `body`.
fn refusal(code: u16, body: &[u8]) -> Failure {
    let answer: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    let why = answer["error"].as_str().map_or_else(
        || harness_kit::reply::clip(&String::from_utf8_lossy(body), 300).to_owned(),
        str::to_owned,
    );
    Failure::Status(code, why)
}

fn broken(why: &str) -> Failure {
    Failure::Unreached(format!("Amp's event stream {why}"))
}

/// Reads a stream's events up to `ready`, which ends its snapshot. An error's body and status come instead of it.
fn opening<T: Default>(
    stream: impl BufRead,
    take: impl Fn(&mut T, &Value) -> Result<(), Failure>,
) -> Result<T, Failure> {
    let mut taken = T::default();
    let (mut body, mut last) = (String::new(), String::new());
    for read in stream.lines() {
        let read = read.map_err(|e| broken(&format!("was not read: {e}")))?;
        let Some(data) = read.strip_prefix("data:") else {
            body.push_str(&std::mem::replace(&mut last, read));
            continue;
        };
        let event: Value = serde_json::from_slice(&mended(data.trim().as_bytes()))
            .map_err(|_| broken("holds an event that is not JSON"))?;
        if event["type"] == "ready" {
            return Ok(taken);
        }
        take(&mut taken, &event)?;
    }
    match last.parse() {
        Ok(code @ 300..) => Err(refusal(code, body.as_bytes())),
        _ => Err(broken("ended before it was whole")),
    }
}

impl From<curl::Failure> for Failure {
    fn from(failure: curl::Failure) -> Failure {
        match failure {
            curl::Failure::Late => Failure::Late,
            curl::Failure::Unreached(why) => {
                Failure::Unreached(harness_kit::reply::clip(&why, 300).to_owned())
            }
            curl::Failure::TooLong => Failure::TooLong,
            curl::Failure::Down => Failure::Unreached("it has ended".to_owned()),
        }
    }
}

/// The scheme and host of an API base URL, which serve the threads' own pages too.
fn origin(url: &str) -> Result<String, String> {
    let Some((scheme, rest)) = url.split_once("://") else {
        return Err(format!("the policy's api {url:?} has no scheme"));
    };
    Ok(format!(
        "{scheme}://{}",
        rest.split('/').next().unwrap_or_default()
    ))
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

/// `json` with each half of a surrogate pair that stands alone replaced: text cut inside an emoji is written so, as
/// `"\ud83d"`, and does not parse.
fn mended(json: &[u8]) -> Vec<u8> {
    let unit = |at: usize| {
        let digits = json.get(at..at + 6)?.strip_prefix(b"\\u")?;
        u16::from_str_radix(std::str::from_utf8(digits).ok()?, 16).ok()
    };
    let mut out = Vec::with_capacity(json.len());
    let mut at = 0;
    while at < json.len() {
        let paired = || matches!(unit(at + 6), Some(0xDC00..=0xDFFF));
        let len = match unit(at) {
            Some(0xD800..=0xDBFF) if paired() => 12,
            Some(0xD800..=0xDFFF) => {
                out.extend_from_slice(b"\\ufffd");
                at += 6;
                continue;
            }
            // An escaped character is no start of an escape.
            _ if json[at] == b'\\' => 2,
            _ => 1,
        };
        out.extend_from_slice(&json[at..json.len().min(at + len)]);
        at += len;
    }
    out
}

fn next(answer: &Value) -> Result<Option<String>, Failure> {
    match &answer["nextCursor"] {
        Value::Null => Ok(None),
        Value::String(c) => Ok((!c.is_empty()).then(|| c.clone())),
        _ => Err(Failure::Unreached("invalid page cursor".into())),
    }
}

#[cfg(test)]
mod tests {
    use super::{mended, origin};

    #[test]
    fn half_a_surrogate_pair_is_replaced_and_nothing_else_is() {
        for (json, want) in [
            (r#""\ud83d\ud83d\ude00\ude00""#, "\u{fffd}\u{1f600}\u{fffd}"),
            (r#""a \\ud83d path \n""#, "a \\ud83d path \n"),
        ] {
            let text: String = serde_json::from_slice(&mended(json.as_bytes())).unwrap();
            assert_eq!(text, want);
        }
    }

    #[test]
    fn an_api_gives_its_origin() {
        for (url, want) in [
            ("https://ampcode.com/api/v2", "https://ampcode.com"),
            ("http://127.0.0.1:4000/api/v2", "http://127.0.0.1:4000"),
        ] {
            assert_eq!(origin(url).as_deref(), Ok(want), "{url}");
        }
        assert!(origin("ampcode.com/api/v2").is_err());
    }
}
