//! A model behind an HTTP API.
//!
//! [`mensor_model`] decides what to send and what an answer means. This is
//! the sending: one HTTP request per attempt, read as it streams, with the
//! waits it asks for.

use std::time::{Duration, Instant};

use mensor_mind::{ModelReply, ModelRequest};
use mensor_model::{Answer, BODY_END, Config, Exchange, Next, Post};
use reqwest::header::{CONTENT_TYPE, HeaderValue, RETRY_AFTER};
use reqwest::{Client, RequestBuilder, Response};
use tokio::time::timeout;

use crate::model::{Model, ModelError, ModelFuture, Wrote};

/// How long the body of an error may take once its status is there, which
/// says most of it.
const ERROR_BODY: Duration = Duration::from_secs(10);

/// The most bytes an answer that is not streamed may have.
const LONGEST_BODY: usize = 32 * 1024 * 1024;

/// A model reached over HTTP, as a [`Model`].
#[derive(Clone, Debug)]
pub struct Provider {
    http: Client,
    config: Config,
}

impl Provider {
    /// A client for the API `config` names.
    pub fn new(config: Config) -> Result<Self, ModelError> {
        // The cryptography TLS uses. The first choice in a process stands,
        // so a hand in this process and its mind's host share one.
        let _ = rustls::crypto::ring::default_provider().install_default();
        let http = Client::builder()
            .connect_timeout(config.connect_timeout)
            // Followed, one would take the credential and the conversation
            // wherever it says.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| {
                ModelError::new(format!("the HTTP client could not be made: {error}"))
            })?;
        Ok(Self { http, config })
    }

    async fn ask(
        &self,
        request: &ModelRequest,
        wrote: &mut Wrote,
    ) -> Result<ModelReply, ModelError> {
        let mut exchange = Exchange::new(&self.config, request);
        loop {
            let (answer, (first, took)) = self.send(&exchange, wrote).await?;
            match exchange.answered(answer) {
                Next::Done(done) => {
                    return done.map(|mut reply| {
                        let ms = |time: Duration| u64::try_from(time.as_millis()).ok();
                        reply.usage.first_token_ms = first.and_then(ms);
                        reply.usage.took_ms = ms(took);
                        reply
                    });
                }
                Next::Again { wait, why } => {
                    tracing::warn!(error = %why, ?wait, "the model request failed: trying again");
                    tokio::time::sleep(wait).await;
                }
            }
        }
    }

    /// A request, ready to send.
    fn sending(&self, post: Post) -> Result<RequestBuilder, ModelError> {
        let mut sending = self
            .http
            .post(&post.url)
            .header(CONTENT_TYPE, "application/json")
            .body(post.body);
        for (name, value) in &post.headers {
            let mut value = HeaderValue::from_str(value)
                .map_err(|_| ModelError::new(format!("{name} is not a valid header")))?;
            value.set_sensitive(true);
            sending = sending.header(*name, value);
        }
        Ok(sending)
    }

    /// Sends one request and reads what comes back: a stream of events as
    /// it arrives, and anything else whole. Says too how long the model
    /// took to begin its streamed answer, and how long the request took.
    async fn send(
        &self,
        exchange: &Exchange<'_>,
        wrote: &mut Wrote,
    ) -> Result<(Answer, (Option<Duration>, Duration)), ModelError> {
        let mut first = None;
        let limits = &self.config;
        let lost = |error: reqwest::Error| {
            Answer::Unreachable(if error.is_connect() && error.is_timeout() {
                format!("no connection in {:?}", limits.connect_timeout)
            } else {
                error.without_url().to_string()
            })
        };
        let silence = limits.silence_timeout;
        let stall = limits.stall_timeout.max(silence);
        let sent = Instant::now();
        let mut response = match timeout(silence, self.sending(exchange.post())?.send()).await {
            Ok(Ok(response)) => response,
            Ok(Err(error)) => return Ok((lost(error), (None, sent.elapsed()))),
            Err(_) => {
                let silent = Answer::Silent(format!("its server sent nothing for {silence:?}"));
                return Ok((silent, (None, sent.elapsed())));
            }
        };
        let status = response.status();
        let header = |name: &str| {
            let value = response.headers().get(name)?.to_str().ok()?;
            Some(value.to_owned())
        };
        let retry_after = header(RETRY_AFTER.as_str());
        let should_retry = header("x-should-retry");
        let request_id = header("request-id").or_else(|| header("x-request-id"));
        let kind = header(CONTENT_TYPE.as_str()).unwrap_or_default();
        let streams = status.is_success() && kind.starts_with("text/event-stream");
        let mut reading = exchange.reading();
        let mut whole = Vec::new();
        // When some of the answer last came, and not only a sign of life. An
        // answer that is not streamed is some only once it is whole, and an
        // error's body gets less time.
        let (mut told, stall) = if status.is_success() {
            (sent, stall)
        } else {
            (Instant::now(), ERROR_BODY.min(silence))
        };
        let body = loop {
            let left = stall.saturating_sub(told.elapsed());
            // Bytes that are there would win over a wait of no time.
            let next = if left.is_zero() {
                None
            } else {
                timeout(silence.min(left), response.chunk()).await.ok()
            };
            match next {
                Some(Ok(Some(bytes))) if streams => {
                    if reading.read(&bytes, wrote) {
                        told = Instant::now();
                    }
                    if reading.began() {
                        first.get_or_insert_with(|| sent.elapsed());
                    }
                    if reading.ended() {
                        read_on(&mut response).await;
                        break reading.finish(None);
                    }
                    if let Some(why) = reading.overlong() {
                        break reading.finish(Some(why));
                    }
                }
                Some(Ok(Some(bytes))) => {
                    whole.extend_from_slice(&bytes);
                    if whole.len() > LONGEST_BODY {
                        let why = "its answer is longer than 32 MiB";
                        break Err(Answer::BrokeOff(why.into()));
                    }
                }
                Some(Ok(None)) if streams => break reading.finish(None),
                Some(Err(error)) if streams => {
                    break reading.finish(Some(error.without_url().to_string()));
                }
                Some(Err(error)) if status.is_success() => break Err(lost(error)),
                None if status.is_success() => {
                    let why = if left < silence {
                        format!("none of the answer came for {stall:?}")
                    } else {
                        format!("its server sent nothing for {silence:?}")
                    };
                    break if streams {
                        reading.give_up(why)
                    } else {
                        Err(Answer::Silent(why))
                    };
                }
                // Whole, or as much of an error as came.
                _ => break Ok(String::from_utf8_lossy(&whole).into_owned()),
            }
        };
        let answer = match body {
            Ok(body) => Answer::Response {
                status: status.as_u16(),
                retry_after,
                should_retry,
                request_id,
                body,
            },
            Err(lost) => lost,
        };
        Ok((answer, (first, sent.elapsed())))
    }
}

impl Model for Provider {
    fn call(&self, request: ModelRequest, mut wrote: Wrote) -> ModelFuture<'_> {
        Box::pin(async move { self.ask(&request, &mut wrote).await })
    }

    fn name(&self) -> &str {
        &self.config.model
    }

    fn efforts(&self) -> Option<&'static [&'static str]> {
        self.config.api.efforts()
    }
}

/// Reads on for the body's end, so that the next request uses the connection again.
async fn read_on(response: &mut Response) {
    let rest = async { while let Ok(Some(_)) = response.chunk().await {} };
    let _ = timeout(BODY_END, rest).await;
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    use axum::Json;
    use axum::extract::State;
    use axum::http::{HeaderMap as Headers, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::post;
    use axum::serve::ListenerExt as _;
    use mensor_mind::{Block, Content, Message, Role};
    use mensor_model::{BINDING_BETA, Credential, FALLBACK_BETA, VERSION};
    use serde_json::{Value, json};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;
    use tokio::sync::Mutex;

    use super::*;

    fn config() -> Config {
        Config::messages(Credential::ApiKey("sk-test".into()), "claude-opus-5-5")
    }

    fn request() -> ModelRequest {
        ModelRequest {
            seen: 1,
            model: None,
            effort: None,
            system: Some("Be brief.".into()),
            messages: vec![Message {
                role: Role::User,
                content: vec![Content::Text("say hello".into())],
            }],
            tools: Vec::new(),
            text_only: false,
        }
    }

    /// The requests an API was sent.
    type Seen = Arc<Mutex<Vec<(Headers, Value)>>>;

    #[derive(Clone, Default)]
    struct Api {
        calls: Arc<AtomicU32>,
        seen: Seen,
    }

    /// An API that is overloaded once, then refuses bound reasoning once,
    /// then answers.
    async fn messages(
        State(api): State<Api>,
        headers: Headers,
        Json(body): Json<Value>,
    ) -> axum::response::Response {
        api.seen.lock().await.push((headers, body));
        match api.calls.fetch_add(1, Ordering::SeqCst) {
            0 => (
                StatusCode::from_u16(529).unwrap(),
                [("retry-after", "0")],
                Json(json!({"type": "error", "error": {"type": "overloaded_error", "message": "busy"}})),
            )
                .into_response(),
            1 => (
                StatusCode::BAD_REQUEST,
                Json(json!({"type": "error", "error": {
                    "type": "invalid_request_error",
                    "message": "Invalid `signature` in `thinking` block. The block is bound to a different conversation.",
                }})),
            )
                .into_response(),
            _ => Json(json!({
                "content": [{"type": "text", "text": "hello"}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 1, "output_tokens": 1},
            }))
            .into_response(),
        }
    }

    /// Serves `router` on a port of its own, and gives its address.
    async fn serve(router: axum::Router) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router).await });
        format!("http://{address}")
    }

    #[tokio::test]
    async fn a_busy_api_is_asked_again_and_unbound_reasoning_is_dropped_once() {
        let api = Api::default();
        let router = axum::Router::new()
            .route("/v1/messages", post(messages))
            .with_state(api.clone());
        let base_url = serve(router).await;
        let model = Provider::new(Config {
            base_url,
            ..config()
        })
        .unwrap();
        let reply = model.call(request(), Box::new(|_, _| {})).await.unwrap();
        assert_eq!(
            reply.content,
            vec![Block::Text {
                text: "hello".into()
            }]
        );

        let seen = api.seen.lock().await;
        assert_eq!(seen.len(), 3);
        let (headers, body) = &seen[0];
        assert_eq!(headers["content-type"], "application/json");
        assert_eq!(headers["x-api-key"], "sk-test");
        assert_eq!(headers["anthropic-version"], VERSION);
        assert_eq!(headers["anthropic-beta"], FALLBACK_BETA);
        assert_eq!(
            body["thinking"],
            json!({"type": "adaptive", "display": "summarized"})
        );

        let (headers, body) = &seen[2];
        assert_eq!(
            headers["anthropic-beta"],
            format!("{FALLBACK_BETA},{BINDING_BETA}").as_str()
        );
        assert_eq!(
            body["thinking"]["block_binding"]["prefix_mismatch_behavior"],
            json!("drop_block")
        );
    }

    #[tokio::test]
    async fn a_reply_that_streams_is_told_as_it_comes() {
        let events = [
            json!({"type": "message_start", "message": {
                "content": [], "usage": {"input_tokens": 9, "output_tokens": 1},
            }}),
            json!({"type": "content_block_start", "index": 0,
                   "content_block": {"type": "text", "text": ""}}),
            json!({"type": "content_block_delta", "index": 0,
                   "delta": {"type": "text_delta", "text": "good "}}),
            json!({"type": "content_block_delta", "index": 0,
                   "delta": {"type": "text_delta", "text": "day"}}),
            json!({"type": "content_block_stop", "index": 0}),
            json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"},
                   "usage": {"output_tokens": 2}}),
            json!({"type": "message_stop"}),
        ];
        let events = events.map(|event| format!("event: {}\ndata: {event}\n\n", event["type"]));
        let stream = events.concat();
        let router = axum::Router::new().route(
            "/v1/messages",
            post(|Json(body): Json<Value>| async move {
                assert_eq!(body["stream"], json!(true));
                ([("content-type", "text/event-stream")], stream)
            }),
        );
        let model = Provider::new(Config {
            base_url: serve(router).await,
            ..config()
        })
        .unwrap();

        let written = Arc::new(std::sync::Mutex::new(String::new()));
        let wrote = {
            let written = Arc::clone(&written);
            move |at: u64, text: &str| {
                let mut written = written.lock().unwrap();
                assert_eq!(at, written.len() as u64);
                written.push_str(text);
            }
        };
        let reply = model.call(request(), Box::new(wrote)).await.unwrap();
        assert_eq!(*written.lock().unwrap(), "good day");
        assert_eq!(
            reply.content,
            vec![Block::Text {
                text: "good day".into()
            }]
        );
        assert_eq!((reply.usage.input, reply.usage.output), (9, 2));
        assert!(reply.usage.first_token_ms.is_some());
    }

    #[tokio::test]
    async fn a_stream_cut_off_after_the_model_began_may_have_been_billed() {
        let started = json!({"type": "message_start", "message": {"content": []}});
        let began = json!({"type": "content_block_start", "index": 0,
                           "content_block": {"type": "text", "text": ""}});
        let cut = |events: &[&Value]| {
            let events: Vec<String> = (events.iter())
                .map(|event| format!("event: {}\ndata: {event}\n\n", event["type"]))
                .collect();
            events.concat()
        };
        for (stream, may_pass) in [(cut(&[&started]), true), (cut(&[&started, &began]), false)] {
            let router = axum::Router::new().route(
                "/v1/messages",
                post(move || async move { ([("content-type", "text/event-stream")], stream) }),
            );
            let model = Provider::new(Config {
                base_url: serve(router).await,
                max_retries: 0,
                ..config()
            })
            .unwrap();
            let error = (model.call(request(), Box::new(|_, _| {})).await).unwrap_err();
            assert_eq!(error.transient, may_pass, "{error}");
        }
    }

    /// Sends each piece after a pause of 20 ms, as a body of this type.
    async fn paced(pieces: Vec<String>, kind: &'static str) -> String {
        serve(pacing(pieces, kind)).await
    }

    fn pacing(pieces: Vec<String>, kind: &'static str) -> axum::Router {
        let answer = move || {
            let pieces = pieces.clone().into_iter();
            async move {
                let stream = futures_util::stream::unfold(pieces, move |mut pieces| async move {
                    let piece = pieces.next()?;
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    Some((Ok::<_, std::io::Error>(piece), pieces))
                });
                let body = axum::body::Body::from_stream(stream);
                ([("content-type", kind)], body)
            }
        };
        axum::Router::new().route("/v1/messages", post(answer))
    }

    fn event(event: &Value) -> String {
        format!("event: {}\ndata: {event}\n\n", event["type"])
    }

    /// The events of a reply: up to and including the text's beginning, one
    /// piece of the text, and those that end it.
    fn hello() -> (String, String, String) {
        let begins = event(&json!({"type": "message_start", "message": {"content": []}}))
            + &event(&json!({"type": "content_block_start", "index": 0,
                             "content_block": {"type": "text", "text": ""}}));
        let piece = event(&json!({"type": "content_block_delta", "index": 0,
                                  "delta": {"type": "text_delta", "text": "a"}}));
        let ends = event(&json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}}))
            + &event(&json!({"type": "message_stop"}));
        (begins, piece, ends)
    }

    const PING: &str = "event: ping\ndata: {\"type\": \"ping\"}\n\n";

    /// Why the model at `config` gave no reply, asked once.
    async fn fails(config: Config) -> ModelError {
        let model = Provider::new(Config {
            max_retries: 0,
            ..config
        });
        let asked = model.unwrap();
        let asked = asked.call(request(), Box::new(|_, _| {}));
        let limit = Duration::from_secs(20);
        timeout(limit, asked).await.expect("a limit").unwrap_err()
    }

    #[tokio::test]
    async fn a_server_that_never_connects_is_given_up_on_and_may_be_asked_later() {
        // The kernel takes the connection, and nobody the handshake.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let error = fails(Config {
            base_url: format!("https://{}", listener.local_addr().unwrap()),
            connect_timeout: Duration::from_millis(50),
            ..config()
        });
        let error = error.await;
        assert_eq!(
            error.message,
            "the model could not be reached: no connection in 50ms"
        );
        assert!(error.transient);
    }

    /// Sends `head` and then nothing more, however often it is asked, and
    /// counts that.
    async fn hangs(head: String) -> (String, Arc<AtomicU32>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let calls = Arc::new(AtomicU32::new(0));
        let asked = Arc::clone(&calls);
        tokio::spawn(async move {
            let mut open = Vec::new();
            while let Ok((mut stream, _)) = listener.accept().await {
                asked.fetch_add(1, Ordering::SeqCst);
                // No client takes an answer to what it has not asked yet.
                stream.read_u8().await.unwrap();
                stream.write_all(head.as_bytes()).await.unwrap();
                open.push(stream);
            }
        });
        (address, calls)
    }

    const STREAMS: &str = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n";

    #[tokio::test]
    async fn a_silent_model_is_asked_once_more_before_it_begins_or_after() {
        let (begins, piece, _) = hello();
        for head in [String::new(), STREAMS.to_owned() + &begins + &piece] {
            let (base_url, calls) = hangs(head).await;
            let model = Provider::new(Config {
                base_url,
                silence_timeout: Duration::from_millis(300),
                ..config()
            });
            let asked = (model.unwrap()).call(request(), Box::new(|_, _| {})).await;
            let why = "the model was given up on: its server sent nothing for 300ms";
            assert_eq!(asked.unwrap_err().message, why);
            assert_eq!(calls.load(Ordering::SeqCst), 2);
        }
    }

    #[tokio::test]
    async fn an_answer_that_ended_is_not_waited_on_though_its_connection_stays_open() {
        let (begins, piece, ends) = hello();
        let (base_url, calls) = hangs(STREAMS.to_owned() + &begins + &piece + &ends).await;
        let model = Provider::new(Config {
            base_url,
            ..config()
        });
        let model = model.unwrap();
        let reply = model.call(request(), Box::new(|_, _| {}));
        let reply = timeout(Duration::from_secs(20), reply).await;
        assert_eq!(
            reply.expect("no wait").unwrap().content,
            vec![Block::Text { text: "a".into() }]
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn one_connection_is_used_again_for_request_after_request() {
        let (begins, piece, ends) = hello();
        // What ends the body comes a little after the last event.
        let pieces = vec![begins + &piece, ends, ":\n\n".into()];
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let opened = Arc::new(AtomicU32::new(0));
        let count = Arc::clone(&opened);
        let listener = listener.tap_io(move |_| {
            count.fetch_add(1, Ordering::SeqCst);
        });
        let router = pacing(pieces, "text/event-stream");
        tokio::spawn(async move { axum::serve(listener, router).await });
        let model = Provider::new(Config {
            base_url,
            ..config()
        });
        let model = model.unwrap();
        for _ in 0..5 {
            model.call(request(), Box::new(|_, _| {})).await.unwrap();
        }
        assert_eq!(opened.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn an_error_whose_body_never_ends_still_says_what_it_is() {
        let head = "HTTP/1.1 429 Too Many Requests\r\nretry-after: 600\r\n\
                    content-length: 99\r\n\r\nslow down";
        let (base_url, _) = hangs(head.into()).await;
        let error = fails(Config {
            base_url,
            silence_timeout: Duration::from_millis(300),
            ..config()
        });
        let wait = Some(Duration::from_mins(10));
        assert_eq!(
            error.await,
            ModelError::transient("the model answered 429: slow down", wait)
        );
    }

    #[tokio::test]
    async fn a_model_that_only_seems_to_be_there_is_given_up_on() {
        let limits = Config {
            silence_timeout: Duration::from_millis(300),
            stall_timeout: Duration::from_millis(500),
            ..config()
        };
        // Pings, before the model begins and after, and an answer that is
        // not streamed and drips.
        let pings = vec![PING.into(); 10_000];
        let mut midway = pings.clone();
        midway.insert(0, hello().0);
        let drips = vec![" ".into(); 10_000];
        for (pieces, kind) in [
            (pings, "text/event-stream"),
            (midway, "text/event-stream"),
            (drips, "application/json"),
        ] {
            let error = fails(Config {
                base_url: paced(pieces, kind).await,
                ..limits.clone()
            });
            assert_eq!(
                error.await.message,
                "the model was given up on: none of the answer came for 500ms"
            );
        }
    }

    #[tokio::test]
    async fn a_flood_of_signs_of_life_does_not_outrun_the_limit() {
        let flood = || async {
            let pings =
                futures_util::stream::repeat_with(|| Ok::<_, std::io::Error>(PING.repeat(2000)));
            let body = axum::body::Body::from_stream(pings);
            ([("content-type", "text/event-stream")], body)
        };
        let error = fails(Config {
            base_url: serve(axum::Router::new().route("/v1/messages", post(flood))).await,
            silence_timeout: Duration::from_millis(200),
            stall_timeout: Duration::from_millis(200),
            ..config()
        });
        let why = "the model was given up on: none of the answer came for 200ms";
        assert_eq!(error.await.message, why);
    }

    #[tokio::test]
    async fn a_model_that_keeps_sending_is_never_cut_off() {
        let (begins, piece, ends) = hello();
        // Longer than each limit in all: signs of life, and then the text.
        let mut pieces = vec![PING.to_owned(); 40];
        pieces.push(begins);
        pieces.extend(std::iter::repeat_n(piece, 80));
        pieces.push(ends);
        let model = Provider::new(Config {
            base_url: paced(pieces, "text/event-stream").await,
            silence_timeout: Duration::from_millis(700),
            stall_timeout: Duration::from_millis(1500),
            max_retries: 0,
            ..config()
        })
        .unwrap();
        let reply = model.call(request(), Box::new(|_, _| {})).await.unwrap();
        let text = "a".repeat(80);
        assert_eq!(reply.content, vec![Block::Text { text }]);
        assert!(reply.usage.took_ms > Some(1500));
    }

    #[tokio::test]
    async fn an_answer_without_an_end_is_not_kept_for_ever() {
        let much = " ".repeat(LONGEST_BODY / 8);
        let error = fails(Config {
            base_url: paced(vec![much; 9], "application/json").await,
            ..config()
        });
        let why = "the model could not be reached: its answer is longer than 32 MiB";
        assert_eq!(error.await, ModelError::new(why));
    }

    #[tokio::test]
    async fn an_api_that_says_not_to_retry_is_asked_once_and_told_of_by_its_request_id() {
        let calls = Arc::new(AtomicU32::new(0));
        let router = axum::Router::new()
            .route(
                "/v1/messages",
                post(|State(calls): State<Arc<AtomicU32>>| async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        [("x-should-retry", "false"), ("request-id", "req_1")],
                        Json(json!({"type": "error", "error": {"type": "api_error", "message": "broke"}})),
                    )
                }),
            )
            .with_state(Arc::clone(&calls));
        let model = Provider::new(Config {
            base_url: serve(router).await,
            ..config()
        })
        .unwrap();
        let error = (model.call(request(), Box::new(|_, _| {})).await).unwrap_err();
        assert!(!error.transient);
        assert_eq!(
            error.message,
            "the model answered 500: api_error: broke (request req_1)"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}
