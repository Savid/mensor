//! A model behind an HTTP API.
//!
//! [`mensor_model`] decides what to send and what an answer means. This is
//! the sending: one HTTP request per attempt, read as it streams, with the
//! waits it asks for.

use std::time::{Duration, Instant};

use mensor_mind::{ModelReply, ModelRequest};
use mensor_model::{Answer, Config, Exchange, Next};
use reqwest::Client;
use reqwest::header::{CONTENT_TYPE, HeaderValue, RETRY_AFTER};
use tokio::time::timeout;

use crate::model::{Model, ModelError, ModelFuture, Wrote};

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

    /// Sends one request and reads what comes back: a stream of events as
    /// it arrives, and anything else whole. Says too how long the model
    /// took to begin its streamed answer, and how long the request took.
    async fn send(
        &self,
        exchange: &Exchange<'_>,
        wrote: &mut Wrote,
    ) -> Result<(Answer, (Option<Duration>, Duration)), ModelError> {
        let mut first = None;
        let post = exchange.post();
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
        let limits = &self.config;
        let lost = |error: reqwest::Error| {
            Answer::Unreachable(if error.is_connect() && error.is_timeout() {
                format!("no connection in {:?}", limits.connect_timeout)
            } else {
                error.without_url().to_string()
            })
        };
        let sent = Instant::now();
        let begins = limits.first_timeout.min(limits.timeout);
        let mut response = match timeout(begins, sending.send()).await {
            Ok(Ok(response)) => response,
            Ok(Err(error)) => return Ok((lost(error), (None, sent.elapsed()))),
            Err(_) => {
                let silent = Answer::Silent(format!("no answer began in {begins:?}"));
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
        // When some of the answer last came, and not only a sign of life.
        let mut told = Instant::now();
        let body = loop {
            let began = reading.began();
            let quiet = if began {
                limits.idle_timeout
            } else {
                limits.first_timeout
            };
            let left = limits.timeout.saturating_sub(told.elapsed());
            match timeout(quiet.min(left), response.chunk()).await {
                Ok(Ok(Some(bytes))) => {
                    if !streams {
                        whole.extend_from_slice(&bytes);
                        told = Instant::now();
                    } else if reading.read(&bytes, wrote) {
                        told = Instant::now();
                    }
                    if reading.began() {
                        first.get_or_insert_with(|| sent.elapsed());
                    }
                }
                Ok(Ok(None)) if streams => break reading.finish(None),
                Ok(Ok(None)) => break Ok(String::from_utf8_lossy(&whole).into_owned()),
                Ok(Err(error)) if streams => {
                    break reading.finish(Some(error.without_url().to_string()));
                }
                Ok(Err(error)) => break Err(lost(error)),
                Err(_) => {
                    let why = if left < quiet {
                        let limit = limits.timeout;
                        format!("its server is there, but none of the answer came for {limit:?}")
                    } else {
                        format!("its server sent nothing for {quiet:?}")
                    };
                    break Err(if began {
                        Answer::BrokeOff(why)
                    } else {
                        Answer::Silent(why)
                    });
                }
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

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    use axum::Json;
    use axum::extract::State;
    use axum::http::{HeaderMap as Headers, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::post;
    use mensor_mind::{Block, Content, Message, Role};
    use mensor_model::{BINDING_BETA, Credential, FALLBACK_BETA, VERSION};
    use serde_json::{Value, json};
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

    /// Sends each piece after a pause of 20 ms, as a stream of events.
    async fn paced(pieces: Vec<String>, hangs: bool) -> String {
        let answer = move || {
            let pieces = pieces.clone().into_iter();
            async move {
                let stream = futures_util::stream::unfold(pieces, move |mut pieces| async move {
                    match pieces.next() {
                        Some(piece) => {
                            tokio::time::sleep(Duration::from_millis(20)).await;
                            Some((Ok::<_, std::io::Error>(piece), pieces))
                        }
                        None if hangs => std::future::pending().await,
                        None => None,
                    }
                });
                let body = axum::body::Body::from_stream(stream);
                ([("content-type", "text/event-stream")], body)
            }
        };
        serve(axum::Router::new().route("/v1/messages", post(answer))).await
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

    #[tokio::test]
    async fn a_model_that_says_nothing_is_given_up_on_and_asked_once() {
        let calls = Arc::new(AtomicU32::new(0));
        let router = axum::Router::new()
            .route(
                "/v1/messages",
                post(|State(calls): State<Arc<AtomicU32>>| async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    std::future::pending::<()>().await;
                }),
            )
            .with_state(Arc::clone(&calls));
        let model = Provider::new(Config {
            base_url: serve(router).await,
            first_timeout: Duration::from_millis(500),
            ..config()
        })
        .unwrap();
        let error = (model.call(request(), Box::new(|_, _| {})).await).unwrap_err();
        assert_eq!(
            error.message,
            "the model could not be reached: no answer began in 500ms"
        );
        assert!(!error.transient);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_model_that_stops_is_given_up_on_by_the_limit_it_reached() {
        let (begins, piece, _) = hello();
        let limits = Config {
            idle_timeout: Duration::from_millis(100),
            ..config()
        };
        let stopped = fails(Config {
            base_url: paced(vec![begins.clone() + &piece], true).await,
            ..limits.clone()
        });
        let opened = fails(Config {
            base_url: paced(vec![PING.into()], true).await,
            first_timeout: Duration::from_millis(500),
            ..limits.clone()
        });
        // A server that is there, before a model that is stuck.
        let mut pings = vec![PING.into(); 10_000];
        let stuck = fails(Config {
            base_url: paced(pings.clone(), true).await,
            timeout: Duration::from_millis(500),
            idle_timeout: Duration::from_secs(10),
            ..limits.clone()
        });
        pings.insert(0, begins);
        let stuck_midway = fails(Config {
            base_url: paced(pings, true).await,
            timeout: Duration::from_millis(500),
            idle_timeout: Duration::from_secs(10),
            ..limits
        });
        let (stopped, opened, stuck, stuck_midway) =
            tokio::join!(stopped, opened, stuck, stuck_midway);
        let why = |why: &str| ModelError::new(format!("the model could not be reached: {why}"));
        assert_eq!(stopped, why("its server sent nothing for 100ms"));
        assert_eq!(opened, why("its server sent nothing for 500ms"));
        let pinged = "its server is there, but none of the answer came for 500ms";
        assert_eq!(stuck, why(pinged));
        assert_eq!(stuck_midway, why(pinged));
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
            base_url: paced(pieces, false).await,
            first_timeout: Duration::from_millis(700),
            idle_timeout: Duration::from_millis(700),
            timeout: Duration::from_millis(1500),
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
