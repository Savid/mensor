//! Model APIs, as requests to send and answers to read.
//!
//! A host speaks a model's HTTP API itself: one request per model call.
//! This crate holds everything about that except the sending, for three
//! APIs: Claude's Messages API, the Chat Completions API that `OpenAI`,
//! `OpenRouter` and most other servers speak, and `OpenAI`'s Responses API.
//! An [`Exchange`] is one model call: it says what to post, is told what
//! came back, and answers with the reply or with how long to wait before
//! posting again.
//!
//! Every request asks for its reply as a stream of server-sent events. A
//! host hands the bytes of one to a [`Reading`] as they arrive, which says
//! what text the model has written so far, and at the end gives the body an
//! API that does not stream would have sent.
//!
//! ```
//! use mensor_mind::{Content, Message, ModelRequest, Role};
//! use mensor_model::{Answer, Config, Credential, Exchange, Next};
//!
//! let config = Config::messages(Credential::ApiKey("sk-…".into()), "claude-opus-5-5");
//! let request = ModelRequest {
//!     seen: 1,
//!     model: None,
//!     effort: None,
//!     system: None,
//!     messages: vec![Message { role: Role::User, content: vec![Content::Text("hi".into())] }],
//!     tools: Vec::new(),
//!     text_only: false,
//! };
//! let mut exchange = Exchange::new(&config, &request);
//!
//! let post = exchange.post();
//! assert_eq!(post.url, "https://api.anthropic.com/v1/messages");
//! // The host sends `post`, and says what came back.
//! let answer = Answer::Response {
//!     status: 200,
//!     retry_after: None,
//!     should_retry: None,
//!     request_id: None,
//!     body: r#"{"content":[{"type":"text","text":"hello"}],"stop_reason":"end_turn"}"#.into(),
//! };
//! assert!(matches!(exchange.answered(answer), Next::Done(Ok(_))));
//! ```
//!
//! A request is written straight from the conversation it borrows, so a long
//! history is copied once, into the bytes that are sent.
//!
//! This crate is pure: no I/O, no clock and no randomness.

mod chat;
mod messages;
mod responses;

use std::fmt::{self, Write as _};
use std::time::Duration;

use mensor_mind::{ModelError, ModelReply, ModelRequest, tidy_error};
use serde::Deserialize;

pub use messages::{BINDING_BETA, FALLBACK_BETA, VERSION};

/// The API a model is asked through.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Api {
    /// Claude's Messages API: `POST {base}/v1/messages`.
    Messages,
    /// Chat Completions: `POST {base}/chat/completions`.
    Chat,
    /// `OpenAI`'s Responses API: `POST {base}/responses`.
    Responses,
}

/// The efforts Claude's Messages API takes, from least to most.
pub const EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

impl Api {
    /// The API a model's name starts with, if any, and the name after it:
    /// `responses:gpt-6.2` is `gpt-6.2` through the Responses API.
    pub fn named(named: &str) -> (Option<Self>, &str) {
        match named.split_once(':') {
            Some(("messages", model)) => (Some(Self::Messages), model.trim()),
            Some(("chat", model)) => (Some(Self::Chat), model.trim()),
            Some(("responses", model)) => (Some(Self::Responses), model.trim()),
            _ => (None, named),
        }
    }

    /// Where it takes the images a tool returned, unless a host says: in
    /// the result for the Messages and Responses APIs, after the results
    /// for Chat Completions, whose `tool` messages carry text alone.
    pub fn tool_images(self) -> ToolImages {
        match self {
            Self::Messages | Self::Responses => ToolImages::InResult,
            Self::Chat => ToolImages::AfterResults,
        }
    }

    /// The efforts it takes: Claude's for the Messages API. Other servers
    /// and models differ in theirs, so any that is not empty is sent, and
    /// one a server does not take fails its request.
    pub fn efforts(self) -> Option<&'static [&'static str]> {
        match self {
            Self::Messages => Some(&EFFORTS),
            Self::Chat | Self::Responses => None,
        }
    }
}

/// Where the images a tool returned are put in a request. Each API has its
/// own default: [`Api::tool_images`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolImages {
    /// In the tool's result, after its text: as the Messages and Responses
    /// APIs take them.
    InResult,
    /// In the user's turn after the step's results, each image after a line
    /// that names the tool use it came from: as Chat Completions takes
    /// them, since the server refuses a request with an image in a `tool`
    /// message, and for a model that acts on what a user shows more than on
    /// what a tool returns.
    AfterResults,
}

/// An image as a `data:` URL, as Chat Completions and the Responses API
/// take one.
pub(crate) fn data_url(image: &mensor_mind::Media) -> String {
    format!("data:{};base64,{}", image.media_type, image.data)
}

/// The line before the images of one tool's result when they follow the
/// results: [`ToolImages::AfterResults`].
pub(crate) fn images_of(tool_use: &str) -> String {
    format!("(Images from the result of tool use {tool_use}:)")
}

/// How to prove who is asking.
#[derive(Clone)]
pub enum Credential {
    /// An API key. The Messages API takes it as `x-api-key`, the others as
    /// a bearer token.
    ApiKey(String),
    /// A token sent as a plain bearer, as a gateway in front of the API takes it.
    Token(String),
}

impl fmt::Debug for Credential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::ApiKey(_) => "ApiKey(..)",
            Self::Token(_) => "Token(..)",
        })
    }
}

/// How a model is asked.
#[derive(Clone, Debug)]
pub struct Config {
    /// The API the model is behind.
    pub api: Api,
    /// The API's address: without a path for the Messages API, and up to
    /// and including the version, such as `/v1`, for the others.
    pub base_url: String,
    /// The credential every request carries.
    pub credential: Credential,
    /// The model's id, such as `claude-opus-5-5`, unless a request names
    /// its own.
    pub model: String,
    /// The most tokens one reply through the Messages API may hold,
    /// reasoning included: that API needs a cap. A reply that reaches it is
    /// cut off: its last tool use does not run and the mind asks again, or
    /// its text is all the mind says. The other APIs are sent none.
    pub max_tokens: u32,
    /// How hard the model works, in the API's own words: for Claude `low`,
    /// `medium`, `high`, `xhigh` or `max`, unless a request says. `None`
    /// leaves the model's own default.
    pub effort: Option<String>,
    /// Whether a request Claude declines may be served by the fallback
    /// model the Messages API picks. Turn it off where the API does not
    /// offer it. The other APIs have none.
    pub fallbacks: bool,
    /// How many times a failed request is sent again.
    pub max_retries: u32,
    /// How long connecting may take, TLS included. Such a request never
    /// arrived, so it is sent again.
    pub connect_timeout: Duration,
    /// How long the server may send nothing at all, before the model begins
    /// to answer and after. Many send no sign of life while they load a
    /// model, read a long prompt or hold back a tool call, so set less only
    /// for a server that is known to, such as every 30 seconds.
    pub silence_timeout: Duration,
    /// How long the server may send only signs of life, and none of the
    /// answer, and how long an answer that is not streamed may take. Never
    /// less than `silence_timeout`. A model that keeps writing is never cut
    /// off.
    pub stall_timeout: Duration,
    /// Where the images a tool returned go: [`Api::tool_images`] unless a
    /// host says.
    pub tool_images: ToolImages,
    /// Whether every step's thinking goes back to the model, not only the
    /// newest's. Claude takes the newest without the older. A server that
    /// keeps a conversation's cache as it was sent, such as a local one,
    /// reads it only up to the first block that changed, and older
    /// thinking left out is such a change. Only the Messages API sends
    /// thinking back.
    pub all_thinking: bool,
}

impl Config {
    /// The [`silence_timeout`](Self::silence_timeout) unless a host says.
    pub const SILENCE_TIMEOUT: Duration = Duration::from_mins(10);

    /// The defaults for `model` behind the Messages API.
    pub fn messages(credential: Credential, model: impl Into<String>) -> Self {
        Self {
            api: Api::Messages,
            base_url: "https://api.anthropic.com".into(),
            credential,
            model: model.into(),
            max_tokens: 16_000,
            effort: None,
            fallbacks: true,
            max_retries: 4,
            connect_timeout: Duration::from_secs(10),
            silence_timeout: Self::SILENCE_TIMEOUT,
            stall_timeout: Duration::from_mins(10),
            tool_images: Api::Messages.tool_images(),
            all_thinking: false,
        }
    }

    /// The defaults for `model` behind Chat Completions.
    pub fn chat(key: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            api: Api::Chat,
            base_url: "https://api.openai.com/v1".into(),
            tool_images: Api::Chat.tool_images(),
            ..Self::messages(Credential::ApiKey(key.into()), model)
        }
    }

    /// The defaults for `model` behind the Responses API.
    pub fn responses(key: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            api: Api::Responses,
            tool_images: Api::Responses.tool_images(),
            ..Self::chat(key, model)
        }
    }

    /// The defaults for the model `named`, with the API, credential and
    /// address that `var` gives. A host passes its own source of variables:
    /// its environment, or the bindings a platform gives it.
    ///
    /// A name may start with the API it is asked through, `messages:`,
    /// `chat:` or `responses:`, as `responses:gpt-6.2`. Without one it is
    /// the Messages API if a Claude credential is set, else Chat
    /// Completions. `ANTHROPIC_API_KEY` or else `ANTHROPIC_AUTH_TOKEN`
    /// reaches the Messages API, at `ANTHROPIC_BASE_URL` when that is set,
    /// and `OPENAI_API_KEY` the others, at `OPENAI_BASE_URL`.
    pub fn from_vars(
        named: &str,
        var: impl Fn(&str) -> Option<String>,
    ) -> Result<Self, ModelError> {
        let set = |name: &str| var(name).filter(|value| !value.is_empty());
        let claude = match (set("ANTHROPIC_API_KEY"), set("ANTHROPIC_AUTH_TOKEN")) {
            (Some(key), _) => Some(Credential::ApiKey(key)),
            (None, Some(token)) => Some(Credential::Token(token)),
            (None, None) => None,
        };
        let (api, model) = match Api::named(named) {
            (Some(api), model) => (api, model),
            (None, model) if claude.is_some() => (Api::Messages, model),
            (None, model) if set("OPENAI_API_KEY").is_some() => (Api::Chat, model),
            (None, model) => {
                return Err(ModelError::new(format!(
                    "set ANTHROPIC_API_KEY (Claude) or OPENAI_API_KEY (Chat Completions) to reach \
                     {model}"
                )));
            }
        };
        if model.is_empty() {
            return Err(ModelError::new(format!("{named} names no model")));
        }
        let missing = |needs: &str| ModelError::new(format!("set {needs} to reach {model}"));
        let mut config = match api {
            Api::Messages => Self::messages(
                claude.ok_or_else(|| missing("ANTHROPIC_API_KEY or ANTHROPIC_AUTH_TOKEN"))?,
                model,
            ),
            Api::Chat => Self::chat(
                set("OPENAI_API_KEY").ok_or_else(|| missing("OPENAI_API_KEY"))?,
                model,
            ),
            Api::Responses => Self::responses(
                set("OPENAI_API_KEY").ok_or_else(|| missing("OPENAI_API_KEY"))?,
                model,
            ),
        };
        let address = match api {
            Api::Messages => "ANTHROPIC_BASE_URL",
            Api::Chat | Api::Responses => "OPENAI_BASE_URL",
        };
        if let Some(base_url) = set(address) {
            config.base_url = base_url;
        }
        Ok(config)
    }
}

/// One request for a host to send.
#[derive(Clone, PartialEq, Eq)]
pub struct Post {
    /// Where it goes.
    pub url: String,
    /// Its headers, besides `content-type`. One of them holds the
    /// credential, so a host never logs them.
    pub headers: Vec<(&'static str, String)>,
    /// Its body, which is JSON.
    pub body: String,
}

impl Post {
    /// The value of the header `name`.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(known, _)| *known == name)
            .map(|(_, value)| value.as_str())
    }
}

impl fmt::Debug for Post {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<&str> = self.headers.iter().map(|(name, _)| *name).collect();
        f.debug_struct("Post")
            .field("url", &self.url)
            .field("headers", &names)
            .finish_non_exhaustive()
    }
}

/// What came back from a [`Post`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    /// The API answered.
    Response {
        /// The HTTP status.
        status: u16,
        /// The `retry-after` header, if there was one.
        retry_after: Option<String>,
        /// The `x-should-retry` header, if there was one: `true` or `false`
        /// says whether the request is worth sending again, whatever its
        /// status.
        should_retry: Option<String>,
        /// The `request-id` or `x-request-id` header, if there was one.
        request_id: Option<String>,
        /// The body, whole.
        body: String,
    },
    /// Nothing came back before the model began to answer: the request did
    /// not arrive, or its answer was lost before any of it was written.
    Unreachable(String),
    /// The host stopped waiting for a server that sent nothing, or none of
    /// the answer, for as long as it may. The request may be billed, and
    /// each wait is long, so it is sent again once, within the call.
    Silent(String),
    /// The model began to answer, or may have, and no whole answer came:
    /// its stream broke off after it began, or the host stopped waiting.
    /// The request may be billed, so it is sent again only within the call.
    BrokeOff(String),
}

/// What a host does after an [`Answer`].
#[derive(Clone, Debug, PartialEq)]
pub enum Next {
    /// The call is over.
    Done(Result<ModelReply, ModelError>),
    /// Wait this long, then send [`Exchange::post`] again.
    Again {
        /// How long to wait.
        wait: Duration,
        /// Why the last request did not end the call, for a log.
        why: ModelError,
    },
}

/// One model call: a request, and the retries it may take.
#[derive(Clone, Debug)]
pub struct Exchange<'a> {
    config: &'a Config,
    request: &'a ModelRequest,
    attempt: u32,
    drop_reasoning: bool,
    /// Whether a request was given up as [`Answer::Silent`].
    silent: bool,
}

impl<'a> Exchange<'a> {
    /// A call that has sent nothing yet.
    pub fn new(config: &'a Config, request: &'a ModelRequest) -> Self {
        Self {
            config,
            request,
            attempt: 0,
            drop_reasoning: false,
            silent: false,
        }
    }

    /// The request to send now.
    pub fn post(&self) -> Post {
        match self.config.api {
            Api::Messages => messages::post(self.config, self.request, self.drop_reasoning),
            Api::Chat => chat::post(self.config, self.request),
            Api::Responses => responses::post(self.config, self.request, self.drop_reasoning),
        }
    }

    /// Reads the answer to the last [`Exchange::post`], when it comes as
    /// `text/event-stream`.
    pub fn reading(&self) -> Reading {
        Reading {
            line: Vec::new(),
            parts: match self.config.api {
                Api::Messages => Parts::Messages(messages::Parts::default()),
                Api::Chat => Parts::Chat(chat::Parts::default()),
                Api::Responses => Parts::Responses(responses::Parts::default()),
            },
            written: 0,
        }
    }

    /// Takes what came back from the last [`Exchange::post`].
    ///
    /// A request that never arrived, or that the API was too busy for, is
    /// worth sending again, up to [`Config::max_retries`] times, after the
    /// wait the API asks for or a short backoff. An API that asks to be
    /// left more than two minutes ends the call at once. Either way the
    /// error that ends it is [`transient`](ModelError::transient), with
    /// the wait asked for, and the mind waits longer itself. Claude
    /// refuses reasoning the history no longer matches: the mind never
    /// edits its history, but the system prompt or the body's tools can
    /// change between requests, so those blocks are dropped once and the
    /// request sent again. The Responses API refuses items it cannot read,
    /// such as another organization's encrypted reasoning: the request is
    /// sent again once without them.
    ///
    /// Every error this gives, of any kind and from any path, is first
    /// told the request's own images ([`tidy_error`]) and credential: an API
    /// may echo what it was sent in an error status, a reply that says it
    /// failed, or a stream, and only this request knows what it held.
    pub fn answered(&mut self, answer: Answer) -> Next {
        let images = self.request.image_data();
        let (Credential::ApiKey(secret) | Credential::Token(secret)) = &self.config.credential;
        let tidy = |error: ModelError| {
            // One this short is a placeholder for a server that takes any.
            let message = if secret.len() < 16 {
                error.message
            } else {
                error
                    .message
                    .replace(secret.as_str(), "[credential elided]")
            };
            ModelError {
                message: tidy_error(&message, &images),
                ..error
            }
        };
        match self.answered_as_told(answer) {
            Next::Done(Err(error)) => Next::Done(Err(tidy(error))),
            Next::Again { wait, why } => Next::Again {
                wait,
                why: tidy(why),
            },
            done @ Next::Done(Ok(_)) => done,
        }
    }

    /// [`answered`](Self::answered), the errors as they were told.
    fn answered_as_told(&mut self, answer: Answer) -> Next {
        let failure = match answer {
            Answer::Response { status, body, .. } if (200..300).contains(&status) => {
                let read = match self.config.api {
                    Api::Messages => messages::reply(&body),
                    Api::Chat => chat::reply(&body),
                    Api::Responses => responses::reply(&body),
                };
                return Next::Done(read.map_err(|error| {
                    ModelError::new(format!("the model's reply could not be read: {error}"))
                }));
            }
            Answer::Response {
                status,
                retry_after,
                should_retry,
                request_id,
                body,
            } => Failure {
                status: Some(status),
                wait: retry_after.as_deref().and_then(asked_wait),
                should_retry: match should_retry.as_deref().map(str::trim) {
                    Some("true") => Some(true),
                    Some("false") => Some(false),
                    _ => None,
                },
                detail: said(&body),
                request_id,
                spent: false,
                silent: false,
            },
            Answer::Unreachable(detail) => Failure::lost(detail),
            Answer::Silent(detail) => Failure {
                should_retry: std::mem::replace(&mut self.silent, true).then_some(false),
                spent: true,
                silent: true,
                ..Failure::lost(detail)
            },
            Answer::BrokeOff(detail) => Failure {
                spent: true,
                ..Failure::lost(detail)
            },
        };

        let unbound = match self.config.api {
            Api::Messages => messages::reasoning_is_unbound(&failure),
            Api::Responses => responses::items_are_refused(&failure),
            Api::Chat => false,
        };
        if unbound && !self.drop_reasoning {
            self.drop_reasoning = true;
            return Next::Again {
                wait: Duration::ZERO,
                why: failure.into(),
            };
        }
        // A longer wait than a call waits is the mind's to wait out.
        let long = failure.wait.is_some_and(|wait| wait > LONGEST_WAIT);
        if !failure.is_retryable() || long || self.attempt >= self.config.max_retries {
            return Next::Done(Err(failure.into()));
        }
        let wait = failure.wait.unwrap_or_else(|| backoff(self.attempt));
        self.attempt += 1;
        Next::Again {
            wait,
            why: failure.into(),
        }
    }
}

/// A reply that arrives as server-sent events, read as it comes.
#[derive(Debug)]
pub struct Reading {
    /// The bytes of a line that has not ended yet.
    line: Vec<u8>,
    parts: Parts,
    /// How many bytes of text the model has written.
    written: u64,
}

#[derive(Debug)]
enum Parts {
    Messages(messages::Parts),
    Chat(chat::Parts),
    Responses(responses::Parts),
}

/// Whether an event says only that the server is still there: `ping` in the
/// Messages API, `keepalive` in the Responses API. Other servers send a
/// comment, which is no event.
fn is_sign_of_life(data: &str) -> bool {
    #[derive(Deserialize)]
    struct Event<'a> {
        r#type: &'a str,
    }
    // Those are short, and most events need no second look.
    data.len() < 100
        && serde_json::from_str::<Event<'_>>(data)
            .is_ok_and(|event| matches!(event.r#type, "ping" | "keepalive"))
}

/// What is wrong with a stream that stops before its reply has ended.
const CUT_OFF: &str = "the reply was cut off before it ended";

/// What is wrong with a stream that holds an event no API writes.
pub(crate) const UNREADABLE: &str = "an event of the stream could not be read";

/// How long a host reads on for the end of the body once the reply in it has
/// [ended](Reading::ended). A connection read to its end is used again, and
/// some servers keep it open instead.
pub const BODY_END: Duration = Duration::from_secs(1);

/// The most bytes one line of a stream may have. A reply's longest, which
/// may hold all of it, is far shorter.
const LONGEST_LINE: usize = 32 * 1024 * 1024;

/// The types and codes of errors no retry mends, wherever they are told:
/// an account with nothing left, as Claude's tier spend cap says it, and a
/// request the API will never take.
const HOPELESS: [&str; 5] = [
    "insufficient_quota",
    "enforced_spend_limit_reached",
    "invalid_request_error",
    "context_length_exceeded",
    "invalid_prompt",
];

impl Reading {
    /// Takes the next bytes of the answer, however they are cut. If the
    /// model wrote text in them, `wrote` is told once: how many bytes of
    /// text came before it, and the text. Gives whether they ended an event
    /// that says more than that the server is still there.
    pub fn read(&mut self, bytes: &[u8], wrote: &mut dyn FnMut(u64, &str)) -> bool {
        self.line.extend_from_slice(bytes);
        let mut text = String::new();
        let mut read = 0;
        let mut more = false;
        while let Some(end) = self.line[read..].iter().position(|byte| *byte == b'\n') {
            // An event's `data` line holds it whole. The lines that name
            // the event, comment or end it say nothing more.
            let line = std::str::from_utf8(&self.line[read..read + end]).ok();
            let data = line.and_then(|line| line.trim_end_matches('\r').strip_prefix("data:"));
            if let Some(data) = data.map(str::trim_start) {
                match &mut self.parts {
                    Parts::Messages(parts) => parts.take(data, &mut text),
                    Parts::Chat(parts) => parts.take(data, &mut text),
                    Parts::Responses(parts) => parts.take(data, &mut text),
                }
                more = more || !is_sign_of_life(data);
            }
            read += end + 1;
        }
        self.line.drain(..read);
        if !text.is_empty() {
            wrote(self.written, &text);
            self.written += u64::try_from(text.len()).unwrap_or(u64::MAX);
        }
        more
    }

    /// What is wrong if a line of the stream has grown too long to be one of
    /// its events: stop reading, and give this to [`finish`](Self::finish).
    pub fn overlong(&self) -> Option<String> {
        (self.line.len() > LONGEST_LINE).then(|| format!("{UNREADABLE}: its line has no end"))
    }

    /// Whether the model has begun to answer: some of its reply, of any
    /// kind, has come, beyond the events that only open the stream.
    pub fn began(&self) -> bool {
        match &self.parts {
            Parts::Messages(parts) => parts.began(),
            Parts::Chat(parts) => parts.began(),
            Parts::Responses(parts) => parts.began(),
        }
    }

    /// Whether the reply has ended, or failed, and nothing more of it comes:
    /// read on only for the body's end, for [`BODY_END`] at most.
    pub fn ended(&self) -> bool {
        match &self.parts {
            Parts::Messages(parts) => parts.ended(),
            Parts::Chat(parts) => parts.ended(),
            Parts::Responses(parts) => parts.ended(),
        }
    }

    /// The body the stream amounts to, as an API that does not stream
    /// would have sent it, for [`Answer::Response`], or the answer that
    /// says none came: `lost` is why the connection broke, if it did.
    pub fn finish(self, lost: Option<String>) -> Result<String, Answer> {
        let began = self.began();
        let whole = match (lost, self.parts) {
            (Some(lost), _) => Err(lost),
            (None, Parts::Messages(parts)) => parts.finish(),
            (None, Parts::Chat(parts)) => parts.finish(),
            (None, Parts::Responses(parts)) => parts.finish(),
        };
        // An event the API wrote that cannot be read is the model's own.
        whole.map_err(|lost| {
            if began || lost.starts_with(UNREADABLE) {
                Answer::BrokeOff(lost)
            } else {
                Answer::Unreachable(lost)
            }
        })
    }

    /// As [`finish`](Self::finish), when the host stops waiting for more, and
    /// `why`. An answer may be whole though its last event never came, as not
    /// every server ends a stream with `[DONE]`.
    pub fn give_up(self, why: String) -> Result<String, Answer> {
        self.finish(None).map_err(|lost| match lost {
            Answer::BrokeOff(lost) | Answer::Unreachable(lost) if lost == CUT_OFF => {
                Answer::Silent(why)
            }
            lost => lost,
        })
    }
}

/// A request that did not end in a reply.
struct Failure {
    status: Option<u16>,
    wait: Option<Duration>,
    /// Whether the API said, in `x-should-retry`, that the request is
    /// worth sending again.
    should_retry: Option<bool>,
    detail: String,
    request_id: Option<String>,
    /// Whether the model may have spent tokens on it: it began to answer,
    /// or its host stopped waiting.
    spent: bool,
    /// Whether it was given up as [`Answer::Silent`].
    silent: bool,
}

impl Failure {
    /// A request whose answer never came, for this reason.
    fn lost(detail: String) -> Self {
        Self {
            status: None,
            wait: None,
            should_retry: None,
            detail,
            request_id: None,
            spent: false,
            silent: false,
        }
    }

    /// A request worth sending again within the call: the API says so, or
    /// says nothing and it never arrived, broke off, or the API was busy or
    /// failed.
    ///
    /// An account with nothing left to spend is answered as a busy API is,
    /// with 429, and a request the API cannot take may fail inside the
    /// stream, as a lost reply does: [`HOPELESS`] names those, which no
    /// retry mends. Nor does one [refused](Self::refused).
    fn is_retryable(&self) -> bool {
        if let Some(told) = self.should_retry {
            return told;
        }
        let hopeless = HOPELESS.iter().any(|kind| self.detail.contains(kind));
        !hopeless
            && !self.refused()
            && self
                .status
                .is_none_or(|status| matches!(status, 408 | 409 | 429 | 500..=599))
    }

    /// Whether the API refused what the request holds, as an image the
    /// model cannot read: 400, 413, 415 or 422, or a stream that failed
    /// with a code that names an image, as the Responses API's
    /// `invalid_image` or `image_too_large`. 401, 403, 404 and the rest are
    /// about the credential, the model or the route, and 408, 409 and 429
    /// about when.
    fn refused(&self) -> bool {
        match self.status {
            Some(status) => matches!(status, 400 | 413 | 415 | 422),
            None => self.detail.split_once(':').is_some_and(|(code, _)| {
                code.contains("image") && !code.contains(char::is_whitespace)
            }),
        }
    }

    /// Whether a later request, after a longer wait, may be answered: one
    /// worth sending again that cost nothing.
    fn may_pass(&self) -> bool {
        self.is_retryable() && !self.spent
    }
}

impl From<Failure> for ModelError {
    fn from(failure: Failure) -> Self {
        let (transient, refused) = (failure.may_pass(), failure.refused());
        let mut error = match failure.status {
            // Followed, it would take the key and the conversation along.
            Some(status @ 300..400) => format!(
                "the model answered {status}: it redirects, which is not followed: set its base URL to \
                 where it points"
            ),
            Some(status) => format!("the model answered {status}: {}", failure.detail),
            None if failure.silent => format!("the model was given up on: {}", failure.detail),
            None => format!("the model could not be reached: {}", failure.detail),
        };
        if let Some(request_id) = failure.request_id {
            let _ = write!(error, " (request {request_id})");
        }
        ModelError {
            message: error,
            refused,
            transient,
            silent: failure.silent,
            retry_after: failure.wait,
        }
    }
}

/// The longest wait a call waits before it sends its request again. An API
/// that asks for longer ends the call, and the mind waits that out itself.
const LONGEST_WAIT: Duration = Duration::from_mins(2);

/// The wait the API asks for in a `retry-after` header, in seconds.
fn asked_wait(header: &str) -> Option<Duration> {
    let seconds: f64 = header.trim().parse().ok()?;
    Duration::try_from_secs_f64(seconds).ok()
}

/// One second, doubling with each attempt up to thirty.
fn backoff(attempt: u32) -> Duration {
    Duration::from_secs(1 << attempt.min(5)).min(Duration::from_secs(30))
}

/// The message of an API error body, or the body itself when it is not one.
/// Both APIs write
/// `{"error": {"type", "message"}}`, the type sometimes left out. Claude
/// tells one cause of a type from another in `details.error_code`, as its
/// spend cap from a rate limit: the code follows the type.
fn said(body: &str) -> String {
    #[derive(Deserialize)]
    struct Body {
        error: Error,
    }
    #[derive(Deserialize)]
    struct Error {
        r#type: Option<String>,
        message: String,
        details: Option<Details>,
    }
    #[derive(Deserialize)]
    struct Details {
        error_code: Option<String>,
    }
    match serde_json::from_str::<Body>(body) {
        Ok(Body {
            error:
                Error {
                    r#type: Some(kind),
                    message,
                    details,
                },
        }) => {
            let code = details.and_then(|details| details.error_code);
            let kind = match code {
                Some(code) => format!("{kind} ({code})"),
                None => kind,
            };
            format!("{kind}: {message}")
        }
        Ok(Body { error }) => error.message,
        // A body that is no error of the API's, such as a proxy's page.
        Err(_) => body.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use mensor_mind::{Block, Content, Message, Role, Tool, Usage};
    use serde_json::{Value, json};

    use super::*;

    // One conversation for every API, so it holds blocks of each on purpose.
    pub(crate) fn request() -> ModelRequest {
        ModelRequest {
            seen: 3,
            model: None,
            effort: None,
            system: Some("Be brief.".into()),
            messages: vec![
                Message {
                    role: Role::User,
                    content: vec![Content::Text("list the files".into())],
                },
                Message {
                    role: Role::Assistant,
                    content: vec![
                        Content::Other(
                            json!({"type": "thinking", "thinking": "", "signature": "s"}),
                        ),
                        Content::Other(reasoning()),
                        Content::Text("Looking.".into()),
                        Content::Text(String::new()),
                        Content::ToolUse {
                            id: "tu_1".into(),
                            name: "bash".into(),
                            input: json!({"command": "ls"}),
                        },
                        Content::ToolUse {
                            id: "tu_2".into(),
                            name: "bash".into(),
                            input: json!({"command": "cat x"}),
                        },
                    ],
                },
                Message {
                    role: Role::User,
                    content: vec![
                        Content::ToolResult {
                            tool_use: "tu_1".into(),
                            text: String::new(),
                            error: false,
                            images: Vec::new(),
                        },
                        Content::ToolResult {
                            tool_use: "tu_2".into(),
                            text: "no".into(),
                            error: true,
                            images: Vec::new(),
                        },
                        Content::Text(String::new()),
                    ],
                },
            ],
            tools: vec![Tool {
                name: "bash".into(),
                description: "Run a command.".into(),
                input: json!({"type": "object"}),
            }],
            text_only: false,
        }
    }

    /// Reasoning the Responses API wrote, which the others leave out.
    pub(crate) fn reasoning() -> Value {
        json!({"type": "reasoning", "id": "rs_1", "summary": [], "encrypted_content": "enc"})
    }

    pub(crate) fn body_of(post: &Post) -> Value {
        serde_json::from_str(&post.body).expect("a request body is JSON")
    }

    fn config() -> Config {
        Config::messages(Credential::ApiKey("sk-test".into()), "claude-opus-5-5")
    }

    fn answer(status: u16, body: &Value) -> Answer {
        Answer::Response {
            status,
            retry_after: None,
            should_retry: None,
            request_id: None,
            body: body.to_string(),
        }
    }

    fn hello() -> Value {
        json!({
            "content": [{"type": "text", "text": "hello"}],
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 1, "output_tokens": 1},
        })
    }

    fn error(kind: &str, message: &str) -> Value {
        json!({"type": "error", "error": {"type": kind, "message": message}})
    }

    #[test]
    fn a_credential_is_never_printed() {
        let config = config();
        let request = request();
        let post = Exchange::new(&config, &request).post();
        assert_eq!(post.header("x-api-key"), Some("sk-test"));
        for printed in [format!("{config:?}"), format!("{post:?}")] {
            assert!(!printed.contains("sk-test"), "{printed}");
        }
    }

    /// A source of variables that holds `set`.
    fn vars<'a>(set: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |name| {
            let found = set.iter().find(|(known, _)| *known == name);
            found.map(|(_, value)| (*value).to_owned())
        }
    }

    #[test]
    fn variables_choose_the_api_the_credential_and_the_address() {
        let request = request();
        let url = |config: &Config| Exchange::new(config, &request).post().url;

        let claude = Config::from_vars(
            "claude-opus-5-5",
            vars(&[
                ("ANTHROPIC_AUTH_TOKEN", "tok"),
                ("ANTHROPIC_API_KEY", ""),
                ("ANTHROPIC_BASE_URL", "http://127.0.0.1:9/"),
                ("OPENAI_API_KEY", "sk-openai"),
            ]),
        )
        .unwrap();
        assert!(matches!(claude.credential, Credential::Token(_)));
        assert_eq!(url(&claude), "http://127.0.0.1:9/v1/messages");

        let chat = Config::from_vars("gpt", vars(&[("OPENAI_API_KEY", "sk-openai")])).unwrap();
        assert_eq!(url(&chat), "https://api.openai.com/v1/chat/completions");

        // A name that says its API is asked through it, whatever else is set.
        let both = [
            ("ANTHROPIC_API_KEY", "sk-claude"),
            ("OPENAI_API_KEY", "sk-openai"),
            ("OPENAI_BASE_URL", "http://127.0.0.1:9/v1"),
        ];
        let chosen = Config::from_vars("chat:gpt", vars(&both)).unwrap();
        assert_eq!(url(&chosen), "http://127.0.0.1:9/v1/chat/completions");
        let chosen = Config::from_vars("responses: openai/gpt-6.2", vars(&both)).unwrap();
        assert_eq!(
            (url(&chosen), chosen.model.as_str()),
            ("http://127.0.0.1:9/v1/responses".into(), "openai/gpt-6.2")
        );
        let chosen = Config::from_vars("messages:claude-opus-5-5", vars(&both)).unwrap();
        assert_eq!(chosen.api, Api::Messages);
        // A colon in a model's own name is no API.
        let free = Config::from_vars("vendor/model:free", vars(&both)).unwrap();
        assert_eq!(
            (free.api, free.model.as_str()),
            (Api::Messages, "vendor/model:free")
        );

        assert!(Config::from_vars("claude-opus-5-5", |_| None).is_err());
        assert!(Config::from_vars("responses:", vars(&both)).is_err());
        let claude_only = [("ANTHROPIC_API_KEY", "sk-claude")];
        for named in ["chat:gpt", "responses:gpt"] {
            let error = Config::from_vars(named, vars(&claude_only)).unwrap_err();
            assert!(error.message.contains("OPENAI_API_KEY"), "{error}");
        }
        let openai_only = [("OPENAI_API_KEY", "sk-openai")];
        assert!(Config::from_vars("messages:claude-opus-5-5", vars(&openai_only)).is_err());
    }

    #[test]
    fn a_busy_api_is_asked_again_after_the_wait_it_names() {
        let config = config();
        let request = request();
        let busy = |retry_after: Option<&str>| Answer::Response {
            status: 529,
            retry_after: retry_after.map(Into::into),
            should_retry: None,
            request_id: None,
            body: error("overloaded_error", "busy").to_string(),
        };
        // A wait it cannot name, as a negative one, is the backoff's.
        let wait = |header| match Exchange::new(&config, &request).answered(busy(header)) {
            Next::Again { wait, .. } => wait,
            Next::Done(done) => panic!("{done:?}"),
        };
        assert_eq!(wait(Some("-1")), wait(None));
        let mut exchange = Exchange::new(&config, &request);
        assert_eq!(
            exchange.answered(busy(Some("7"))),
            Next::Again {
                wait: Duration::from_secs(7),
                why: ModelError::transient(
                    "the model answered 529: overloaded_error: busy",
                    Some(Duration::from_secs(7))
                ),
            }
        );
        let Next::Done(Ok(reply)) = exchange.answered(answer(200, &hello())) else {
            panic!("the call should be over");
        };
        assert_eq!(
            reply.content,
            vec![Block::Text {
                text: "hello".into()
            }]
        );
    }

    #[test]
    fn retries_back_off_and_then_stop() {
        let config = Config {
            max_retries: 2,
            ..config()
        };
        let request = request();
        let mut exchange = Exchange::new(&config, &request);
        let lost = || Answer::Unreachable("connection reset".into());
        let waits: Vec<Duration> = (0..2)
            .map(|_| match exchange.answered(lost()) {
                Next::Again { wait, .. } => wait,
                Next::Done(done) => panic!("stopped early: {done:?}"),
            })
            .collect();
        assert_eq!(waits, [Duration::from_secs(1), Duration::from_secs(2)]);
        assert_eq!(
            exchange.answered(lost()),
            Next::Done(Err(ModelError::transient(
                "the model could not be reached: connection reset",
                None
            )))
        );
    }

    #[test]
    fn an_api_that_asks_for_a_longer_wait_than_a_call_waits_ends_it_at_once() {
        let config = config();
        let request = request();
        let limited = |seconds: &str| Answer::Response {
            status: 429,
            retry_after: Some(seconds.into()),
            should_retry: None,
            request_id: None,
            body: error("rate_limit_error", "slow down").to_string(),
        };
        let answered = Exchange::new(&config, &request).answered(limited("120"));
        assert!(matches!(answered, Next::Again { wait, .. } if wait == Duration::from_mins(2)));
        assert_eq!(
            Exchange::new(&config, &request).answered(limited("600")),
            Next::Done(Err(ModelError::transient(
                "the model answered 429: rate_limit_error: slow down",
                Some(Duration::from_mins(10))
            )))
        );
    }

    #[test]
    fn only_a_failure_a_later_request_may_mend_may_pass() {
        let request = request();
        let mut config = config();
        config.max_retries = 0;
        let transient = |answer: Answer| match Exchange::new(&config, &request).answered(answer) {
            Next::Done(Err(error)) => error.transient,
            next => panic!("not a failure: {next:?}"),
        };
        for status in [408, 409, 429, 500, 503, 529] {
            assert!(transient(answer(status, &json!({}))), "{status}");
        }
        assert!(transient(Answer::Unreachable(CUT_OFF.into())));
        for status in [400, 401, 403, 404, 413, 422] {
            assert!(!transient(answer(status, &json!({}))), "{status}");
        }
        let spent = error("insufficient_quota", "You have no credits remaining.");
        assert!(!transient(answer(429, &spent)));
        assert!(!transient(answer(200, &json!({"not": "a reply"}))));
        // What may have been billed: the model began, the host stopped
        // waiting, or it wrote what no retry reads differently.
        assert!(!transient(Answer::BrokeOff(CUT_OFF.into())));
        let mut reading = Exchange::new(&config, &request).reading();
        reading.read(b"data: {oops\n\n", &mut |_, _| {});
        assert!(!transient(reading.finish(None).unwrap_err()));
    }

    #[test]
    fn a_failure_that_may_have_been_billed_is_sent_again_only_within_the_call() {
        let (config, request) = (config(), request());
        let mut exchange = Exchange::new(&config, &request);
        let broke = || Answer::BrokeOff("no answer in 240 seconds".into());
        for _ in 0..config.max_retries {
            assert!(matches!(exchange.answered(broke()), Next::Again { .. }));
        }
        assert!(matches!(
            exchange.answered(broke()),
            Next::Done(Err(ModelError {
                transient: false,
                ..
            }))
        ));
    }

    #[test]
    fn a_model_that_fell_silent_is_asked_once_more_whatever_else_fails() {
        let (config, request) = (config(), request());
        let mut exchange = Exchange::new(&config, &request);
        let silent = || Answer::Silent("nothing came for 600s".into());
        assert!(matches!(exchange.answered(silent()), Next::Again { .. }));
        let lost = Answer::Unreachable("connection reset".into());
        assert!(matches!(exchange.answered(lost), Next::Again { .. }));
        let Next::Done(Err(error)) = exchange.answered(silent()) else {
            panic!("a silent model is asked a third time");
        };
        // Its server may have taken the request, and begun to answer.
        assert_eq!(
            error.message,
            "the model was given up on: nothing came for 600s"
        );
        assert!(error.silent && !error.transient);
    }

    #[test]
    fn what_a_stream_told_before_it_was_given_up_on_counts() {
        let request = request();
        let chat = Config::chat("key", "gpt-6.1");
        let responses = Config::responses("key", "gpt-6.2");
        let given_up = |config: &Config, stream: &str| {
            let mut reading = Exchange::new(config, &request).reading();
            reading.read(stream.as_bytes(), &mut |_, _| {});
            reading.give_up("waited".into())
        };
        let ended = [
            (&config(), "data: {\"type\":\"message_stop\"}\n"),
            (
                &chat,
                "data: {\"choices\":[{\"finish_reason\":\"stop\"}]}\n",
            ),
            (
                &responses,
                "data: {\"type\":\"response.completed\",\"response\":{}}\n",
            ),
        ];
        let error = "data: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"busy\"}}\n";
        for (config, stream) in ended {
            assert!(given_up(config, stream).is_ok(), "{stream}");
            let told = given_up(config, error);
            let busy = Answer::Unreachable("overloaded_error: busy".into());
            assert_eq!(told, Err(busy));
            let nothing = given_up(config, ": still here\n");
            assert_eq!(nothing, Err(Answer::Silent("waited".into())));
        }
    }

    #[test]
    fn a_reply_ends_at_its_last_event_or_at_an_error() {
        let request = request();
        let chat = Config::chat("key", "gpt-6.1");
        let responses = Config::responses("key", "gpt-6.2");
        let stop = "{\"choices\":[{\"finish_reason\":\"stop\"}]}";
        let error = "{\"type\":\"error\",\"error\":{\"message\":\"busy\"}}";
        // What comes before the last event, and that. The usage of a chat's
        // reply comes after its last text.
        for (config, before, last) in [
            (
                &config(),
                "{\"type\":\"message_delta\",\"delta\":{}}",
                "{\"type\":\"message_stop\"}",
            ),
            (&chat, stop, "[DONE]"),
            (
                &responses,
                "{\"type\":\"response.created\"}",
                "{\"type\":\"response.completed\",\"response\":{}}",
            ),
            (
                &responses,
                "{\"type\":\"response.created\"}",
                "{\"type\":\"response.incomplete\",\"response\":{}}",
            ),
        ] {
            for last in [last, error] {
                let mut reading = Exchange::new(config, &request).reading();
                let mut ended = |data: &str| {
                    reading.read(format!("data: {data}\n\n").as_bytes(), &mut |_, _| {});
                    reading.ended()
                };
                assert!(!ended(before), "{before}");
                assert!(ended(last), "{last}");
            }
        }
    }

    #[test]
    fn a_line_without_an_end_is_not_kept_for_ever() {
        let (config, request) = (config(), request());
        let mut reading = Exchange::new(&config, &request).reading();
        reading.read(&vec![b'a'; LONGEST_LINE], &mut |_, _| {});
        assert_eq!(reading.overlong(), None);
        reading.read(b"a", &mut |_, _| {});
        let why = reading.overlong();
        assert!(why.is_some());
        // What an API writes and nobody can read is the model's own.
        assert!(matches!(reading.finish(why), Err(Answer::BrokeOff(_))));
    }

    #[test]
    fn a_sign_of_life_is_none_of_the_answer() {
        let (config, request) = (config(), request());
        let read = |bytes: &str| {
            let mut reading = Exchange::new(&config, &request).reading();
            reading.read(bytes.as_bytes(), &mut |_, _| {})
        };
        assert!(!read(":\n\n"));
        assert!(!read("event: ping\ndata: {\"type\": \"ping\"}\n\n"));
        assert!(!read(
            "data: {\"type\":\"keepalive\",\"sequence_number\":3}\n\n"
        ));
        assert!(!read("data: {\"type\":\"message_st"));
        assert!(read("data: {\"type\":\"message_stop\"}\n\n:\n\n"));
    }

    #[test]
    fn claudes_spend_cap_is_never_asked_again() {
        let (config, request) = (config(), request());
        // As https://platform.claude.com/docs/en/api/rate-limits writes it.
        let capped = json!({"type": "error", "error": {
            "type": "rate_limit_error",
            "message": "You have reached your API usage limits.",
            "details": {"error_code": "enforced_spend_limit_reached"},
        }});
        let Next::Done(Err(error)) =
            Exchange::new(&config, &request).answered(answer(429, &capped))
        else {
            panic!("a spend cap is asked again");
        };
        assert!(!error.transient);
        assert_eq!(
            error.message,
            "the model answered 429: rate_limit_error (enforced_spend_limit_reached): You have \
             reached your API usage limits."
        );
    }

    #[test]
    fn the_api_says_whether_a_request_is_worth_sending_again() {
        let (config, request) = (config(), request());
        let told = |status, should_retry: &str| {
            let told = Answer::Response {
                status,
                retry_after: None,
                should_retry: Some(should_retry.into()),
                request_id: None,
                body: error("api_error", "it broke").to_string(),
            };
            Exchange::new(&config, &request).answered(told)
        };
        assert!(matches!(
            told(500, "false"),
            Next::Done(Err(ModelError {
                transient: false,
                ..
            }))
        ));
        assert!(matches!(told(400, "true"), Next::Again { .. }));
        assert!(matches!(told(500, "maybe"), Next::Again { .. }));
    }

    #[test]
    fn a_stream_that_fails_on_an_image_is_refused_at_once() {
        let request = request();
        for (code, refused) in [
            ("invalid_image: The image could not be read.", true),
            ("image_too_large: Too large.", true),
            ("server_error: An image of the stack broke.", false),
        ] {
            let config = Config::responses("sk-test", "gpt");
            let answered =
                Exchange::new(&config, &request).answered(Answer::Unreachable(code.into()));
            match answered {
                Next::Done(Err(error)) => {
                    assert!(refused && error.refused && !error.transient, "{code}");
                }
                Next::Again { .. } => assert!(!refused, "{code}"),
                Next::Done(Ok(_)) => panic!("{code} answered"),
            }
        }
    }

    #[test]
    fn unbound_reasoning_is_dropped_once() {
        let config = config();
        let request = request();
        let mut exchange = Exchange::new(&config, &request);
        let unbound = || {
            answer(
                400,
                &error(
                    "invalid_request_error",
                    "Invalid `signature` in `thinking` block. The block is bound to a different conversation.",
                ),
            )
        };
        assert_eq!(
            body_of(&exchange.post())["thinking"],
            json!({"type": "adaptive", "display": "summarized"})
        );
        assert!(matches!(
            exchange.answered(unbound()),
            Next::Again { wait, .. } if wait.is_zero()
        ));

        let post = exchange.post();
        assert_eq!(
            post.header("anthropic-beta"),
            Some(format!("{FALLBACK_BETA},{BINDING_BETA}").as_str())
        );
        assert_eq!(
            body_of(&post)["thinking"]["block_binding"]["prefix_mismatch_behavior"],
            json!("drop_block")
        );
        assert!(matches!(exchange.answered(unbound()), Next::Done(Err(_))));

        // The Responses API refuses an item it cannot read, such as another
        // organization's reasoning: it is asked once more without them. Any
        // other refusal, or the same words with another status, is final.
        let config = Config::responses("sk-test", "gpt");
        let verified = "The encrypted content for item rs_1 could not be verified.";
        for (status, said) in [(400, "Invalid model."), (401, verified)] {
            let refused = answer(status, &error("invalid_request_error", said));
            let answered = Exchange::new(&config, &request).answered(refused);
            assert!(matches!(answered, Next::Done(Err(_))), "{status}: {said}");
        }
        let mut exchange = Exchange::new(&config, &request);
        assert_eq!(body_of(&exchange.post())["input"][1], reasoning());
        let refused = answer(
            400,
            &error(
                "invalid_request_error",
                "The encrypted content for item rs_1 could not be verified. Reason: Encrypted \
                 content organization_id did not match the target organization.",
            ),
        );
        assert!(matches!(
            exchange.answered(refused),
            Next::Again { wait, .. } if wait.is_zero()
        ));
        let input = body_of(&exchange.post())["input"].clone();
        assert!(!input.as_array().unwrap().contains(&reasoning()));
        assert_eq!(input[2]["call_id"], json!("tu_1"));
        let replied = json!({"status": "completed", "output": []});
        assert!(matches!(
            exchange.answered(answer(200, &replied)),
            Next::Done(Ok(_))
        ));
    }

    #[test]
    fn a_request_the_api_rejects_is_not_sent_again() {
        let config = config();
        let request = request();
        let mut exchange = Exchange::new(&config, &request);
        let rejected = Answer::Response {
            status: 401,
            retry_after: None,
            should_retry: None,
            request_id: Some("req_1".into()),
            body: error("authentication_error", "bad key").to_string(),
        };
        assert_eq!(
            exchange.answered(rejected),
            Next::Done(Err(ModelError::new(
                "the model answered 401: authentication_error: bad key (request req_1)"
            )))
        );
    }

    #[test]
    fn only_a_request_whose_content_is_refused_is_refused() {
        let request = request();
        let mut config = config();
        config.max_retries = 0;
        let refused = |answer: Answer| {
            let mut exchange = Exchange::new(&config, &request);
            match exchange.answered(answer) {
                Next::Done(Err(error)) => error.refused,
                next => panic!("not a failure: {next:?}"),
            }
        };
        for status in [400, 413, 415, 422] {
            assert!(refused(answer(status, &json!({}))), "{status}");
        }
        for status in [401, 402, 403, 404, 405, 408, 409, 429, 500, 529] {
            assert!(!refused(answer(status, &json!({}))), "{status}");
        }
        assert!(!refused(Answer::Unreachable("reset".into())));
    }

    const PIXEL: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

    /// The test request, with the pixel in its first result.
    fn request_with_pixel() -> ModelRequest {
        let mut request = request();
        let Content::ToolResult { images, .. } = &mut request.messages[2].content[0] else {
            unreachable!()
        };
        images.push(mensor_mind::Media {
            media_type: "image/png".into(),
            width: 1,
            height: 1,
            data: PIXEL.into(),
        });
        request
    }

    #[test]
    fn an_error_that_echoes_the_requests_image_or_key_is_told_without_it() {
        let request = request_with_pixel();
        let mut config = config();
        config.credential = Credential::ApiKey("sk-ant-0123456789".into());
        config.max_retries = 0;
        let mut exchange = Exchange::new(&config, &request);
        let echoed = format!(
            "image source {PIXEL} is not valid, data:image/png;base64,{PIXEL}, \
             x-api-key: sk-ant-0123456789"
        );
        let rejected = answer(400, &error("invalid_request_error", &echoed));
        let Next::Done(Err(error)) = exchange.answered(rejected) else {
            panic!("the call should be over");
        };
        assert_eq!(
            error.message,
            "the model answered 400: invalid_request_error: image source [base64 elided] \
             is not valid, data:image/png;base64,[base64 elided], x-api-key: [credential elided]"
        );
        assert!(error.refused);

        // A page that is no error of the API's is not cut through the key.
        let Credential::ApiKey(key) = &config.credential else {
            unreachable!()
        };
        let page = Answer::Response {
            status: 502,
            retry_after: None,
            should_retry: None,
            request_id: None,
            body: format!("{} {key}", "x".repeat(495)),
        };
        let Next::Done(Err(error)) = Exchange::new(&config, &request).answered(page) else {
            panic!("the call should be over");
        };
        assert!(!error.message.contains(&key[..5]), "{error}");
    }

    #[test]
    fn no_error_of_any_kind_carries_the_requests_image() {
        let request = request_with_pixel();
        let echo = format!("could not read {PIXEL}");
        let failed_reply = json!({"id": "resp_1", "status": "failed", "output": [],
            "error": {"code": "invalid_image", "message": echo}});
        let cases = [
            // A Responses reply that says it failed, with 200.
            (Config::responses("sk", "gpt"), answer(200, &failed_reply)),
            // A reply that is not what the API writes, read back in part.
            (
                config(),
                Answer::Response {
                    status: 200,
                    retry_after: None,
                    should_retry: None,
                    request_id: None,
                    body: format!("{{\"content\": \"{PIXEL}\""),
                },
            ),
            // A stream that broke off saying why, and a server that is busy.
            (config(), Answer::Unreachable(echo.clone())),
            (config(), answer(529, &error("overloaded_error", &echo))),
            (
                Config::chat("sk", "gpt"),
                answer(500, &json!({"error": {"message": echo}})),
            ),
        ];
        for (mut config, answer) in cases {
            config.max_retries = 0;
            let mut exchange = Exchange::new(&config, &request);
            let told = match exchange.answered(answer.clone()) {
                Next::Done(Err(error)) | Next::Again { why: error, .. } => error.message,
                Next::Done(Ok(_)) => panic!("{answer:?} is no reply"),
            };
            assert!(!told.contains(&PIXEL[..8]), "{answer:?}: {told}");
        }
        // Asked again, the error it says why with is told so too.
        let config = config();
        let mut exchange = Exchange::new(&config, &request);
        let Next::Again { why, .. } = exchange.answered(Answer::Unreachable(echo)) else {
            panic!("a lost request is sent again");
        };
        assert!(!why.message.contains(&PIXEL[..8]), "{}", why.message);
    }

    #[test]
    fn an_error_with_no_type_is_told_by_its_message() {
        let config = Config::chat("sk-test", "gpt");
        let request = request();
        let mut exchange = Exchange::new(&config, &request);
        let rejected = answer(
            400,
            &json!({"error": {"message": "no such model", "code": 400}}),
        );
        assert_eq!(
            exchange.answered(rejected),
            Next::Done(Err(ModelError::refused(
                "the model answered 400: no such model"
            )))
        );
    }

    #[test]
    fn a_request_a_stream_says_can_never_be_taken_is_not_sent_again() {
        let config = Config::chat("sk-test", "gpt");
        let request = request();
        for said in [
            "invalid_request_error: Invalid prompt.",
            "Codex response failed: too long (code=context_length_exceeded, status=failed)",
        ] {
            let mut exchange = Exchange::new(&config, &request);
            let failed = Answer::Unreachable(said.into());
            assert!(matches!(exchange.answered(failed), Next::Done(Err(_))));
        }
    }

    /// Reads a stream cut into pieces of `size` bytes: what the model
    /// wrote, each piece with where it starts, and how the stream ended.
    fn read(
        config: &Config,
        stream: &str,
        size: usize,
    ) -> (Vec<(u64, String)>, Result<String, String>) {
        let request = request();
        let mut reading = Exchange::new(config, &request).reading();
        let mut written = Vec::new();
        for bytes in stream.as_bytes().chunks(size) {
            reading.read(bytes, &mut |at, text| written.push((at, text.to_owned())));
        }
        let whole = reading.finish(None).map_err(|lost| match lost {
            Answer::BrokeOff(lost) | Answer::Unreachable(lost) | Answer::Silent(lost) => lost,
            Answer::Response { .. } => unreachable!(),
        });
        (written, whole)
    }

    /// The Responses API's event for an output item that has ended.
    fn done(index: u64, item: &Value) -> Value {
        json!({"type": "response.output_item.done", "output_index": index, "item": item})
    }

    /// Server-sent events of these data.
    fn events(data: &[Value]) -> String {
        let events = data
            .iter()
            .map(|data| format!("event: x\ndata: {data}\n\n"));
        events.collect()
    }

    #[test]
    fn a_streamed_message_is_read_as_one_that_was_not() {
        let stream = events(&[
            json!({"type": "message_start", "message": {
                "role": "assistant", "content": [], "stop_reason": null,
                "usage": {"input_tokens": 10, "cache_creation_input_tokens": 5,
                          "cache_read_input_tokens": 90, "output_tokens": 1},
            }}),
            json!({"type": "ping"}),
            json!({"type": "content_block_start", "index": 0,
                   "content_block": {"type": "thinking", "thinking": "", "signature": ""}}),
            json!({"type": "content_block_delta", "index": 0,
                   "delta": {"type": "thinking_delta", "thinking": "Hm"}}),
            json!({"type": "content_block_delta", "index": 0,
                   "delta": {"type": "signature_delta", "signature": "sig"}}),
            json!({"type": "content_block_stop", "index": 0}),
            json!({"type": "content_block_start", "index": 1,
                   "content_block": {"type": "text", "text": ""}}),
            json!({"type": "content_block_delta", "index": 1,
                   "delta": {"type": "text_delta", "text": "Loo"}}),
            json!({"type": "content_block_delta", "index": 1,
                   "delta": {"type": "text_delta", "text": "king é."}}),
            json!({"type": "content_block_stop", "index": 1}),
            json!({"type": "content_block_start", "index": 2,
                   "content_block": {"type": "tool_use", "id": "tu_1", "name": "bash", "input": {}}}),
            json!({"type": "content_block_delta", "index": 2,
                   "delta": {"type": "input_json_delta", "partial_json": "{\"comm"}}),
            json!({"type": "content_block_delta", "index": 2,
                   "delta": {"type": "input_json_delta", "partial_json": "and\":\"ls\"}"}}),
            json!({"type": "content_block_stop", "index": 2}),
            json!({"type": "content_block_start", "index": 3,
                   "content_block": {"type": "tool_use", "id": "tu_2", "name": "bash", "input": {}}}),
            json!({"type": "content_block_delta", "index": 3,
                   "delta": {"type": "input_json_delta", "partial_json": "{\"command\": \\x"}}),
            json!({"type": "content_block_stop", "index": 3}),
            // Counts so far, each replacing the last, but for a null.
            json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"},
                   "usage": {"input_tokens": 12, "cache_creation_input_tokens": null,
                             "cache_read_input_tokens": 90, "output_tokens": 7}}),
            json!({"type": "message_stop"}),
        ]);
        let whole = json!({
            "role": "assistant",
            "content": [
                {"type": "thinking", "thinking": "Hm", "signature": "sig"},
                {"type": "text", "text": "Looking é."},
                {"type": "tool_use", "id": "tu_1", "name": "bash", "input": {"command": "ls"}},
                // What is not JSON is kept as it was written, not lost.
                {"type": "tool_use", "id": "tu_2", "name": "bash", "input": "{\"command\": \\x"},
            ],
            "stop_reason": "tool_use",
            "usage": {"input_tokens": 12, "cache_creation_input_tokens": 5,
                      "cache_read_input_tokens": 90, "output_tokens": 7},
        });

        // However the bytes are cut, even through a character.
        for size in [1, 7, 4096] {
            let (written, body) = read(&config(), &stream, size);
            let body = body.unwrap();
            assert_eq!(serde_json::from_str::<Value>(&body).unwrap(), whole);
            let text: String = written.iter().map(|(_, text)| text.as_str()).collect();
            assert_eq!(text, "Looking é.");
            let mut at = 0;
            for (starts, text) in &written {
                assert_eq!(*starts, at);
                at += text.len() as u64;
            }
        }

        let mut exchange_request = request();
        exchange_request.messages.truncate(1);
        let config = config();
        let mut exchange = Exchange::new(&config, &exchange_request);
        let (_, body) = read(&config, &stream, 4096);
        let Next::Done(Ok(reply)) = exchange.answered(answer_of(body.unwrap())) else {
            panic!("the call should be over");
        };
        assert_eq!(reply.content.len(), 4);
        assert_eq!(
            reply.usage,
            Usage {
                input: 12,
                cache_read: 90,
                cache_written: 5,
                output: 7,
                ..Usage::default()
            }
        );
    }

    fn answer_of(body: String) -> Answer {
        Answer::Response {
            status: 200,
            retry_after: None,
            should_retry: None,
            request_id: None,
            body,
        }
    }

    #[test]
    fn a_streamed_completion_is_read_as_one_that_was_not() {
        let delta = |delta: Value| json!({"choices": [{"index": 0, "delta": delta}]});
        let call = |index: u64, call: Value| {
            let mut call = call;
            call["index"] = json!(index);
            delta(json!({"tool_calls": [call]}))
        };
        let mut stream = String::from(": processing\n\n");
        stream.push_str(&events(&[
            delta(
                json!({"role": "assistant", "content": "", "reasoning_details": [
                    {"type": "reasoning.text", "text": "Let me ", "signature": null, "index": 0},
                ]}),
            ),
            delta(json!({"reasoning_details": [
                {"type": "reasoning.text", "text": "see.", "signature": "sig", "index": 0},
            ]})),
            delta(json!({"reasoning_details": [
                {"type": "reasoning.encrypted", "data": "abc", "index": 1},
                {"type": "reasoning.encrypted", "data": "def", "index": 2},
            ]})),
            delta(json!({"content": "Loo"})),
            delta(json!({"content": "king."})),
            call(
                0,
                json!({"id": "call_1", "type": "function",
                           "function": {"name": "bash", "arguments": ""}}),
            ),
            call(0, json!({"function": {"arguments": "{\"command\":"}})),
            call(0, json!({"function": {"arguments": "\"ls\"}"}})),
            call(
                1,
                json!({"id": "call_2", "type": "function",
                           "function": {"name": "list", "arguments": "{}"}}),
            ),
            // A server that numbers every call 0 gives each its own id.
            call(
                0,
                json!({"id": "call_3", "type": "function",
                           "function": {"name": "bash", "arguments": "{}"}}),
            ),
            json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]}),
            json!({"choices": [], "usage": {"prompt_tokens": 100, "completion_tokens": 7}}),
        ]));
        stream.push_str("data: [DONE]\n\n");

        let config = Config::chat("sk-test", "gpt");
        let (written, body) = read(&config, &stream, 5);
        let text: String = written.iter().map(|(_, text)| text.as_str()).collect();
        assert_eq!(text, "Looking.");

        let request = request();
        let mut exchange = Exchange::new(&config, &request);
        let Next::Done(Ok(reply)) = exchange.answered(answer_of(body.unwrap())) else {
            panic!("the call should be over");
        };
        let tool_use = |id: &str, name: &str, input: Value| Block::ToolUse {
            id: id.into(),
            name: name.into(),
            input,
        };
        assert_eq!(
            reply.content,
            vec![
                Block::Other {
                    value: json!({"type": "reasoning_details", "details": [
                        {"type": "reasoning.text", "text": "Let me see.", "signature": "sig", "index": 0},
                        {"type": "reasoning.encrypted", "data": "abc", "index": 1},
                        {"type": "reasoning.encrypted", "data": "def", "index": 2},
                    ]})
                },
                Block::Text {
                    text: "Looking.".into()
                },
                tool_use("call_1", "bash", json!({"command": "ls"})),
                tool_use("call_2", "list", json!({})),
                tool_use("call_3", "bash", json!({})),
            ]
        );
        assert_eq!(reply.stop, mensor_mind::Stop::ToolUse);
        assert_eq!((reply.usage.input, reply.usage.output), (100, 7));
    }

    #[test]
    fn a_streamed_response_is_read_as_one_that_was_not() {
        let said = |id: &str, text: &str| {
            json!({"type": "message", "id": id, "role": "assistant", "status": "completed",
                   "phase": "commentary",
                   "content": [{"type": "output_text", "annotations": [], "text": text}]})
        };
        let call = json!({"type": "function_call", "id": "fc_1", "status": "completed",
                          "call_id": "call_1", "name": "bash", "arguments": "{\"command\":\"ls\"}"});
        let text = |index: u64, delta: &str| json!({"type": "response.output_text.delta", "output_index": index, "delta": delta});
        let stream = events(&[
            json!({"type": "response.created", "response": {"status": "in_progress"}}),
            json!({"type": "response.reasoning_summary_text.delta", "output_index": 0,
                   "delta": "Hm."}),
            done(0, &reasoning()),
            text(1, "Loo"),
            text(1, "king."),
            done(1, &said("msg_1", "Looking.")),
            text(2, "Listing."),
            done(2, &said("msg_2", "Listing.")),
            json!({"type": "response.function_call_arguments.delta", "output_index": 3,
                   "delta": "{\"command\":"}),
            done(3, &call),
            // The items as each ended are the ones to send back, whatever
            // the response lists, if it lists any.
            json!({"type": "response.completed", "response": {
                "model": "gpt-6.1", "status": "completed", "output": [{"type": "reasoning"}],
                "usage": {"input_tokens": 100, "input_tokens_details": {"cached_tokens": 80},
                          "output_tokens": 7, "output_tokens_details": {"reasoning_tokens": 5}},
            }}),
        ]);

        let config = Config::responses("sk-test", "gpt");
        let (written, body) = read(&config, &stream, 5);
        let text: String = written.iter().map(|(_, text)| text.as_str()).collect();
        assert_eq!(text, "Looking.\n\nListing.");

        let request = request();
        let mut exchange = Exchange::new(&config, &request);
        let Next::Done(Ok(reply)) = exchange.answered(answer_of(body.unwrap())) else {
            panic!("the call should be over");
        };
        let kept = |value: Value| Block::Other { value };
        let text = |text: &str| Block::Text { text: text.into() };
        assert_eq!(
            reply.content,
            vec![
                kept(reasoning()),
                kept(said("msg_1", "Looking.")),
                text("Looking."),
                kept(said("msg_2", "Listing.")),
                text("Listing."),
                kept(call),
                Block::ToolUse {
                    id: "call_1".into(),
                    name: "bash".into(),
                    input: json!({"command": "ls"}),
                },
            ]
        );
        assert_eq!(reply.stop, mensor_mind::Stop::ToolUse);
        assert_eq!(reply.model.as_deref(), Some("gpt-6.1"));
        assert_eq!(
            reply.usage,
            Usage {
                input: 20,
                cache_read: 80,
                cache_written: 0,
                output: 7,
                ..Usage::default()
            }
        );

        // A reply cut off says so in its event, if not in its response.
        let cut = events(&[
            done(0, &said("msg_1", "Par")),
            json!({"type": "response.incomplete",
                   "response": {"incomplete_details": {"reason": "max_output_tokens"}}}),
        ]);
        let (_, body) = read(&config, &cut, 4096);
        let mut exchange = Exchange::new(&config, &request);
        let Next::Done(Ok(reply)) = exchange.answered(answer_of(body.unwrap())) else {
            panic!("the call should be over");
        };
        assert_eq!(
            (reply.content, reply.stop),
            (vec![text("Par")], mensor_mind::Stop::MaxTokens)
        );
    }

    #[test]
    fn a_stream_that_fails_or_stops_short_is_no_reply() {
        let begun = json!({"type": "message_start", "message": {"content": []}});
        let (_, cut) = read(&config(), &events(std::slice::from_ref(&begun)), 4096);
        assert_eq!(cut, Err(CUT_OFF.into()));

        let busy = json!({"type": "error",
                          "error": {"type": "overloaded_error", "message": "Overloaded"}});
        let (_, failed) = read(&config(), &events(&[begun, busy]), 4096);
        assert_eq!(failed, Err("overloaded_error: Overloaded".into()));

        let chat = Config::chat("sk-test", "gpt");
        let said = json!({"choices": [{"delta": {"content": "Good"}}]});
        let (written, cut) = read(&chat, &events(std::slice::from_ref(&said)), 4096);
        assert_eq!(written, [(0, "Good".to_owned())]);
        assert_eq!(cut, Err(CUT_OFF.into()));

        let failed = json!({"error": {"code": 502, "message": "the provider failed"},
                            "choices": [{"delta": {"content": ""}, "finish_reason": "error"}]});
        let (_, failed) = read(&chat, &events(&[said, failed]), 4096);
        assert_eq!(failed, Err("the provider failed".into()));

        let responses = Config::responses("sk-test", "gpt");
        let said = json!({"type": "response.output_text.delta", "output_index": 0, "delta": "Go"});
        let (_, cut) = read(&responses, &events(&[said]), 4096);
        assert_eq!(cut, Err(CUT_OFF.into()));
        // A Responses stream whose items skip one lost it on the way.
        let empty = json!({"type": "message", "content": []});
        let ended = json!({"type": "response.completed", "response": {"status": "completed"}});
        let gap = events(&[done(0, &empty), done(2, &empty), ended]);
        let (_, gap) = read(&responses, &gap, 4096);
        assert_eq!(gap, Err(CUT_OFF.into()));
        // So did one with fewer items ended than its response lists.
        let listed = |output: Value| {
            let ended = json!({"type": "response.completed",
                               "response": {"status": "completed", "output": output}});
            read(&responses, &events(&[done(0, &empty), ended]), 4096).1
        };
        assert_eq!(listed(json!([empty, empty])), Err(CUT_OFF.into()));
        assert!(listed(json!([empty])).is_ok());
        for (event, said) in [
            (
                json!({"type": "error", "error": {"type": "invalid_request_error",
                       "code": "context_length_exceeded", "message": "Too long."}}),
                "invalid_request_error: Too long.",
            ),
            (
                json!({"type": "response.failed", "response": {"error": null}}),
                "the response failed and said nothing of why",
            ),
            (
                json!({"type": "response.failed", "response": {
                       "error": {"code": "server_error", "message": "it broke"}}}),
                "server_error: it broke",
            ),
        ] {
            let said_before = json!({"type": "response.output_text.delta",
                                     "output_index": 0, "delta": "Go"});
            let (_, failed) = read(&responses, &events(&[said_before, event]), 4096);
            assert_eq!(failed, Err(said.into()));
        }

        // The lost reply is asked for again.
        let (config, request) = (config(), request());
        let mut exchange = Exchange::new(&config, &request);
        let lost = Answer::Unreachable(CUT_OFF.into());
        assert!(matches!(exchange.answered(lost), Next::Again { .. }));
    }

    #[test]
    fn a_reply_has_begun_at_its_first_piece_not_at_the_events_that_open_its_stream() {
        let began = |config: &Config, data: &[Value]| {
            let request = request();
            let mut reading = Exchange::new(config, &request).reading();
            reading.read(events(data).as_bytes(), &mut |_, _| {});
            reading.began()
        };
        let opened = json!({"type": "message_start", "message": {"content": []}});
        let block = json!({"type": "content_block_start", "index": 0,
                           "content_block": {"type": "text", "text": ""}});
        assert!(!began(&config(), std::slice::from_ref(&opened)));
        assert!(began(&config(), &[opened, block]));

        let chat = Config::chat("sk-test", "gpt");
        let delta = |delta: Value| json!({"choices": [{"index": 0, "delta": delta}]});
        let role = delta(json!({"role": "assistant", "content": ""}));
        assert!(!began(&chat, std::slice::from_ref(&role)));
        let reasoned =
            json!({"reasoning_details": [{"type": "reasoning.text", "text": "Hm", "index": 0}]});
        assert!(began(&chat, &[role, delta(reasoned)]));

        let responses = Config::responses("sk-test", "gpt");
        let created = json!({"type": "response.created", "response": {"status": "in_progress"}});
        let added = json!({"type": "response.output_item.added", "output_index": 0,
                           "item": {"type": "message"}});
        assert!(!began(&responses, std::slice::from_ref(&created)));
        assert!(began(&responses, &[created, added]));
    }
}
