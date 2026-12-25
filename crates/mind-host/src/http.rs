use std::collections::{BTreeMap, VecDeque};
use std::convert::Infallible;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Extension, FromRequest, FromRequestParts, Path, RawQuery, Request, State};
use axum::http::header::{CONTENT_TYPE, ETAG, IF_NONE_MATCH};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use futures_util::stream::{self, Stream};
use futures_util::{SinkExt, StreamExt};
use mensor_api::{
    Access, History, Listed, MEDIA_HEADERS, MakeBody, MindStatus, PAGE, Problem, PromptBody,
    PromptReply, ReleaseBody, SwitchBody, TrimBody, Writing, media_place,
};
use mensor_mind::{Item, MindSettings, StoreError};
use mensor_protocol::{FromHand, Hello, MAX_FRAME_BYTES, Name, Refusal};
use serde::de::DeserializeOwned;
use tokio::sync::broadcast::error::RecvError;
use tokio::time::{Instant, sleep, timeout, timeout_at};

use crate::host::{Host, HostError, Rejected};
use crate::task::{Outgoing, Told, stopped};

impl Host {
    /// The attach endpoint and the API as an [`axum`] router.
    pub fn router(&self) -> Router {
        Router::new()
            .route("/v1/attach", get(attach))
            .route("/v1/minds", get(minds))
            .route("/v1/minds/{name}", get(mind).put(make).delete(delete))
            .route("/v1/minds/{name}/prompt", post(prompt))
            .route("/v1/minds/{name}/interrupt", post(interrupt))
            .route("/v1/minds/{name}/release", post(release))
            .route("/v1/minds/{name}/trim", post(trim))
            .route("/v1/minds/{name}/model", put(switch))
            .route("/v1/minds/{name}/end", post(end))
            .route("/v1/minds/{name}/history", get(history))
            .route("/v1/minds/{name}/events", get(events))
            .route("/v1/minds/{name}/media/{at}/{index}", get(media))
            .fallback(async |uri: Uri| {
                let detail = format!("nothing is served at {}", uri.path());
                problem(StatusCode::NOT_FOUND, detail)
            })
            .method_not_allowed_fallback(async |method: Method, uri: Uri| {
                let detail = format!("{} takes no {method}", uri.path());
                problem(StatusCode::METHOD_NOT_ALLOWED, detail)
            })
            .layer(middleware::from_fn_with_state(self.clone(), guard))
            .with_state(self.clone())
    }
}

fn problem(status: StatusCode, detail: impl Into<String>) -> Response {
    let body = Problem::new(status.as_u16(), detail);
    let mut response = (status, Json(body)).into_response();
    response.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static(Problem::CONTENT_TYPE),
    );
    response
}

impl IntoResponse for HostError {
    fn into_response(self) -> Response {
        let status = match &self {
            Self::Missing(_) | Self::Name(_) | Self::NoHand(_) => StatusCode::NOT_FOUND,
            Self::NotRoot(_) | Self::NotOffered(_) | Self::Unbranched(_) => StatusCode::BAD_REQUEST,
            Self::Conflict(_)
            | Self::Exists(_)
            | Self::Live(_)
            | Self::Store(StoreError::Shared { .. }) => StatusCode::CONFLICT,
            Self::Stopped(_) | Self::Store(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        if status.is_server_error() {
            tracing::error!(error = %self, "a request failed");
        }
        problem(status, self.to_string())
    }
}

/// Finds what a request reaches, and turns away one that reaches nothing.
///
/// With a token, a request carries it, or one made from it for one mind
/// ([`mensor_api::mind_token`]), as a bearer token. A host with no token trusts
/// whoever reaches it, so it serves only requests from its own machine
/// ([`Access::of_request`]).
async fn guard(State(host): State<Host>, mut request: Request, next: Next) -> Response {
    let header = |name: &str| request.headers().get(name)?.to_str().ok();
    match Access::of_request(host.config().token.as_ref(), now(), header) {
        Ok(access) => {
            request.extensions_mut().insert(access);
            next.run(request).await
        }
        Err(refused) => refused_with(&refused),
    }
}

/// Now, in seconds since 1970, as a token's expiry is told.
fn now() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.unwrap_or_default().as_secs()
}

/// Resolves once what `access` reaches is over: never, for a token that does
/// not expire. The clock may be set meanwhile, so it is read again each
/// hour.
async fn over(access: Access) {
    let Some(until) = access.until() else {
        return std::future::pending().await;
    };
    while let Some(left) = until.checked_sub(now()).filter(|left| *left > 0) {
        sleep(Duration::from_secs(left.min(3600))).await;
    }
}

/// A request's JSON body. One that cannot be read as it, for a missing
/// content type, malformed JSON or a field it does not have, is refused
/// with a 400 problem, as every other refusal is a problem.
struct Body<T>(T);

impl<S: Send + Sync, T: DeserializeOwned> FromRequest<S> for Body<T> {
    type Rejection = Response;

    async fn from_request(request: Request, state: &S) -> Result<Self, Response> {
        match Json::<T>::from_request(request, state).await {
            Ok(Json(body)) => Ok(Self(body)),
            Err(rejection) => Err(problem(StatusCode::BAD_REQUEST, rejection.body_text())),
        }
    }
}

/// The mind a request's path names, which its token reaches.
struct Reached(Name);

impl<S: Send + Sync> FromRequestParts<S> for Reached {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Response> {
        let Path(mut path) = Path::<BTreeMap<String, String>>::from_request_parts(parts, state)
            .await
            .map_err(IntoResponse::into_response)?;
        let name = path.remove("name").unwrap_or_default();
        let name = Name::new(name).map_err(|error| HostError::from(error).into_response())?;
        let access = parts.extensions.get::<Access>();
        if !access.is_some_and(|access| access.reaches(&name)) {
            let detail = format!("this token does not reach the mind {name}");
            return Err(problem(StatusCode::FORBIDDEN, detail));
        }
        Ok(Self(name))
    }
}

/// Every mind the request reaches that has not ended. Each is listed
/// without its system prompt, which a fork's children share with it: `GET`
/// one mind for that.
async fn minds(
    State(host): State<Host>,
    Extension(access): Extension<Access>,
) -> Result<Json<Vec<MindStatus>>, HostError> {
    let mut minds = host.minds().await?;
    minds.retain(|status| access.reaches(&status.mind.name));
    for status in &mut minds {
        let settings = &status.mind.settings;
        status.mind.settings = Arc::new(MindSettings {
            system: None,
            model: settings.model.clone(),
            effort: settings.effort.clone(),
            trim: settings.trim,
        });
    }
    Ok(Json(minds))
}

async fn mind(
    State(host): State<Host>,
    Reached(name): Reached,
) -> Result<Json<MindStatus>, HostError> {
    Ok(Json(host.mind(&name).await?))
}

/// Makes a mind. One made from another's history needs a token that
/// reaches that mind too.
async fn make(
    State(host): State<Host>,
    Extension(access): Extension<Access>,
    Reached(name): Reached,
    Body(body): Body<MakeBody>,
) -> Result<Response, HostError> {
    if let Some(from) = &body.from
        && !access.reaches(&from.mind)
    {
        let detail = format!("this token does not reach the mind {}", from.mind);
        return Ok(problem(StatusCode::FORBIDDEN, detail));
    }
    let settings = body.settings();
    let made = host.make(&name, settings, body.from).await?;
    let status = host.mind(&name).await?;
    let code = StatusCode::from_u16(made.status()).unwrap_or(StatusCode::OK);
    Ok((code, Json(status)).into_response())
}

async fn end(
    State(host): State<Host>,
    Reached(name): Reached,
) -> Result<Json<MindStatus>, HostError> {
    Ok(Json(host.end(&name).await?))
}

async fn delete(
    State(host): State<Host>,
    Extension(access): Extension<Access>,
    Reached(name): Reached,
) -> Result<Response, HostError> {
    if !access.may_delete() {
        let detail = "only the host's own token deletes a mind";
        return Ok(problem(StatusCode::FORBIDDEN, detail));
    }
    Ok(Json(host.delete(&name).await?).into_response())
}

async fn prompt(
    State(host): State<Host>,
    Reached(name): Reached,
    Body(body): Body<PromptBody>,
) -> Result<Response, HostError> {
    let status = host.prompt(&name, body.key, body.text).await?;
    let code = StatusCode::from_u16(status.status()).unwrap_or(StatusCode::OK);
    Ok((code, Json(PromptReply { status })).into_response())
}

async fn interrupt(
    State(host): State<Host>,
    Reached(name): Reached,
) -> Result<Json<MindStatus>, HostError> {
    Ok(Json(host.interrupt(&name).await?))
}

async fn release(
    State(host): State<Host>,
    Reached(name): Reached,
    Body(body): Body<ReleaseBody>,
) -> Result<Json<MindStatus>, HostError> {
    Ok(Json(host.release(&name, body.hand).await?))
}

async fn trim(
    State(host): State<Host>,
    Reached(name): Reached,
    Body(body): Body<TrimBody>,
) -> Result<Json<MindStatus>, HostError> {
    Ok(Json(host.trim(&name, body.keep).await?))
}

async fn switch(
    State(host): State<Host>,
    Reached(name): Reached,
    Body(body): Body<SwitchBody>,
) -> Result<Json<MindStatus>, HostError> {
    Ok(Json(host.switch(&name, body.model, body.effort).await?))
}

async fn history(
    State(host): State<Host>,
    Reached(name): Reached,
    RawQuery(query): RawQuery,
) -> Result<Response, HostError> {
    let after = match mensor_api::after(query.as_deref()) {
        Ok(after) => after,
        Err(refused) => return Ok(refused_with(&refused)),
    };
    let items = read(&host, &name, after).await?;
    Ok(Json(History::from(after, &items)).into_response())
}

/// One image of an outcome, by the outcome's index in the history and the
/// image's place in it: the bytes a history describes, with
/// [`MEDIA_HEADERS`].
async fn media(
    State(host): State<Host>,
    Reached(name): Reached,
    Path((_, at, index)): Path<(String, String, String)>,
    headers: HeaderMap,
) -> Result<Response, HostError> {
    let (at, index) = match media_place(&at, &index) {
        Ok(place) => place,
        Err(refused) => return Ok(refused_with(&refused)),
    };
    let (reader, named) = (host.clone(), name.clone());
    let read = tokio::task::spawn_blocking(move || reader.item(&named, at)).await;
    let item =
        read.unwrap_or_else(|error| Err(HostError::Store(StoreError::Backend(error.to_string()))))?;
    let if_none_match = headers
        .get(IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok());
    Ok(
        match mensor_api::image(item.as_ref(), (at, index), if_none_match) {
            Ok(served) => {
                let mut response = match served.bytes {
                    Some(bytes) => bytes.into_response(),
                    None => StatusCode::NOT_MODIFIED.into_response(),
                };
                let headers = response.headers_mut();
                if let Ok(media_type) = HeaderValue::from_str(&served.media_type) {
                    headers.insert(CONTENT_TYPE, media_type);
                }
                if let Ok(etag) = HeaderValue::from_str(&served.etag) {
                    headers.insert(ETAG, etag);
                }
                for (name, value) in MEDIA_HEADERS {
                    headers.insert(name, HeaderValue::from_static(value));
                }
                response
            }
            Err(refused) => refused_with(&refused),
        },
    )
}

/// A problem as the response that says it.
fn refused_with(refused: &Problem) -> Response {
    let status = StatusCode::from_u16(refused.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    if status.is_server_error() {
        tracing::error!(error = %refused.detail, "a request failed");
    }
    problem(status, refused.detail.clone())
}

/// Reads a mind's history off the runtime's own threads, because a store
/// may wait on a disk.
async fn read(host: &Host, name: &Name, from: u64) -> Result<Vec<Item>, HostError> {
    let (host, name) = (host.clone(), name.clone());
    let read = tokio::task::spawn_blocking(move || host.history(&name, from)).await;
    read.unwrap_or_else(|error| Err(HostError::Store(StoreError::Backend(error.to_string()))))
}

/// A mind's history as server-sent events: every item from the cursor, then
/// each new one as it is stored. An event's id is its item's index, so a
/// client that reconnects resumes with `after` set to the last id plus one.
///
/// Between the items come `writing` events, which have no id: the text of
/// the reply the model is writing, as a [`mensor_api::Writing`]. They are
/// told in the order they happened, so the text of a reply always comes
/// before the step that holds it. A follower that falls behind reads the
/// history ahead of what was told, and skips the text of a request that
/// was answered or given up once it has told an item that may have ended
/// it: it never tells text after the items that ended its request. The
/// step holds what the text said, and a request given up is in no step.
/// They end when the request's token expires.
async fn events(
    State(host): State<Host>,
    Extension(access): Extension<Access>,
    Reached(name): Reached,
    RawQuery(query): RawQuery,
) -> Result<Response, HostError> {
    let after = match mensor_api::after(query.as_deref()) {
        Ok(after) => after,
        Err(refused) => return Ok(refused_with(&refused)),
    };
    let told = host.follow(&name).await?;
    // The history is read once at the start, and again whenever it grew.
    let state = (host, name, after, VecDeque::new(), told, true);
    let events = stream::unfold(
        state,
        |(host, name, mut next, mut ready, mut told, mut grew)| async move {
            loop {
                if let Some((index, item)) = ready.pop_front() {
                    let event = Event::default()
                        .id(u64::to_string(&index))
                        .json_data(Listed(&item))
                        .ok()?;
                    return Some((Ok(event), (host, name, next, ready, told, grew)));
                }
                if grew {
                    let page = read(&host, &name, next).await.ok()?;
                    // A full page may not be the last.
                    grew = page.len() == PAGE;
                    for item in page {
                        ready.push_back((next, item));
                        next += 1;
                    }
                    continue;
                }
                match told.recv().await {
                    // Text of a request given up, or of a reply now stored,
                    // is told to nobody once this follower has told an item
                    // that may have ended it: one that fell behind reads
                    // those from the history ahead of what was told.
                    Ok(Told::Wrote { seen, live, .. })
                        if next > seen && !live.load(std::sync::atomic::Ordering::Acquire) => {}
                    Ok(Told::Wrote { writing, .. }) => {
                        let event = Event::default().event(Writing::EVENT).data(&*writing);
                        return Some((Ok(event), (host, name, next, ready, told, grew)));
                    }
                    // One that fell behind has missed some of what was
                    // told, and reads the history to find what is new.
                    Ok(Told::Grew) | Err(RecvError::Lagged(_)) => grew = true,
                    Err(RecvError::Closed) => return None,
                }
            }
        },
    );
    Ok(sse(events.take_until(Box::pin(over(access)))).into_response())
}

fn sse(
    events: impl Stream<Item = Result<Event, Infallible>> + Send + 'static,
) -> Sse<impl Stream<Item = Result<Event, Infallible>> + Send + 'static> {
    Sse::new(events).keep_alive(KeepAlive::default())
}

async fn attach(
    State(host): State<Host>,
    Extension(access): Extension<Access>,
    upgrade: WebSocketUpgrade,
) -> Response {
    upgrade
        .max_message_size(MAX_FRAME_BYTES)
        .max_frame_size(MAX_FRAME_BYTES)
        .on_upgrade(move |socket| serve(host, socket, access))
}

/// Serves one hand's connection: reads its `hello`, joins it to the mind it
/// names if its token reaches that mind, then carries messages both ways
/// until either end is gone.
async fn serve(host: Host, mut socket: WebSocket, access: Access) {
    let hello = match timeout(host.config().hello_timeout, hello(&mut socket)).await {
        Ok(Ok(hello)) => hello,
        Ok(Err(refusal)) => return close(socket, refusal.code(), refusal.reason()).await,
        Err(_) => {
            let refusal = Refusal::Protocol;
            return close(socket, refusal.code(), "no hello in time").await;
        }
    };
    let (mind, hand) = (hello.mind.clone(), hello.hand.clone());
    if !access.reaches(&mind) {
        let refusal = Refusal::Forbidden;
        tracing::debug!(%mind, %hand, reason = refusal.reason(), "a hand was refused");
        return close(socket, refusal.code(), refusal.reason()).await;
    }
    let mut connection = match host.connect(hello).await {
        Ok(connection) => connection,
        Err(Rejected::Refused(refusal)) => {
            return close(socket, refusal.code(), refusal.reason()).await;
        }
        Err(Rejected::Failed(_)) => return close(socket, 1011, "the host failed").await,
    };

    let idle = host.config().idle_timeout;
    let mut stopping = host.stopping();
    let over = over(access);
    tokio::pin!(over);
    let (mut sink, mut frames) = socket.split();
    let mut heard = Instant::now();
    // What ends the connection, unless the hand has gone. A hand that takes
    // nothing for as long as it may say nothing has gone too.
    let last = loop {
        tokio::select! {
            () = stopped(&mut stopping) => break Some((1001, "the host stopped")),
            // Dialling again tells the hand so.
            () = &mut over => break Some((1008, "this hand's token has expired")),
            out = connection.next() => match out {
                Some(Outgoing::Message(message)) => {
                    let sent = timeout(idle, sink.send(Message::Text(message.encode().into())));
                    if !matches!(sent.await, Ok(Ok(()))) {
                        break None;
                    }
                }
                Some(Outgoing::Close(refusal)) => break Some((refusal.code(), refusal.reason())),
                None => break None,
            },
            frame = timeout_at(heard + idle, frames.next()) => {
                heard = Instant::now();
                match frame {
                    Ok(Some(Ok(Message::Text(text)))) => match FromHand::decode(&text) {
                        Ok(message) => {
                            if !connection.send(message) {
                                break None;
                            }
                        }
                        Err(error) => {
                            tracing::warn!(%mind, %hand, %error, "a hand sent what the protocol does not define");
                            break Some((Refusal::Protocol.code(), Refusal::Protocol.reason()));
                        }
                    },
                    Ok(Some(Ok(Message::Close(_)) | Err(_)) | None) | Err(_) => break None,
                    Ok(Some(Ok(_))) => {}
                }
            }
        }
    };
    if let Some((code, reason)) = last {
        let frame = CloseFrame {
            code,
            reason: reason.into(),
        };
        let _ = timeout(idle, sink.send(Message::Close(Some(frame)))).await;
    }
}

/// Reads a connection's first message, which must be a `hello`.
async fn hello(socket: &mut WebSocket) -> Result<Hello, Refusal> {
    loop {
        match socket.recv().await {
            Some(Ok(Message::Text(text))) => {
                return match FromHand::decode(&text) {
                    Ok(FromHand::Hello(hello)) => Ok(*hello),
                    _ => Err(Refusal::Protocol),
                };
            }
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
            _ => return Err(Refusal::Protocol),
        }
    }
}

async fn close(mut socket: WebSocket, code: u16, reason: &'static str) {
    let frame = CloseFrame {
        code,
        reason: reason.into(),
    };
    let _ = socket.send(Message::Close(Some(frame))).await;
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    use mensor_mind::{
        Block, MemoryStore, MindRecord, ModelReply, ModelRequest, Origin, State as MindState, Stop,
        Store, Usage,
    };

    use super::*;
    use crate::{Config, Model, ModelFuture, Wrote};

    /// A model that writes `STALEOLD` for its first request and never
    /// answers it, then writes `NEWREPLY` for the next and answers with it.
    #[derive(Debug, Default)]
    struct Overtaken {
        asked: Mutex<u32>,
        wrote_first: AtomicBool,
    }

    impl Model for Overtaken {
        fn call(&self, _: ModelRequest, mut wrote: Wrote) -> ModelFuture<'_> {
            let first = {
                let mut asked = self.asked.lock().unwrap();
                *asked += 1;
                *asked == 1
            };
            Box::pin(async move {
                if first {
                    wrote(0, "STALEOLD");
                    self.wrote_first.store(true, Ordering::SeqCst);
                    std::future::pending::<()>().await;
                }
                wrote(0, "NEWREPLY");
                Ok(ModelReply {
                    model: None,
                    content: vec![Block::Text {
                        text: "NEWREPLY".into(),
                    }],
                    stop: Stop::EndTurn,
                    usage: Usage::default(),
                })
            })
        }

        fn name(&self) -> &'static str {
            "overtaken"
        }
    }

    #[tokio::test]
    async fn a_follower_that_falls_behind_tells_no_text_after_the_items_that_ended_it() {
        let name = Name::new("m").unwrap();
        // A mind whose one hand was let go asks its model without it.
        let store = Arc::new(MemoryStore::new());
        let record = MindRecord {
            name: name.clone(),
            origin: Origin::Root,
            settings: Arc::new(MindSettings::default()),
        };
        let items = [
            Item::Attached {
                hand: Name::new("vm").unwrap(),
                boot: "b".into(),
                capabilities: Vec::new(),
            },
            Item::Released {
                hand: Name::new("vm").unwrap(),
                reason: "gone".into(),
            },
        ];
        store.create(&record, &items).unwrap();
        let model = Arc::new(Overtaken::default());
        let host = Host::open(
            store,
            Arc::clone(&model) as Arc<dyn Model>,
            Config::default(),
        )
        .await
        .unwrap();

        // A follower that reads nothing of its events until the turn is
        // over: everything told meanwhile waits for it.
        let response = events(
            State(host.clone()),
            Extension(Access::Host),
            Reached(name.clone()),
            RawQuery(None),
        )
        .await
        .unwrap();
        host.prompt(&name, None, "first".into()).await.unwrap();
        for _ in 0..400 {
            if model.wrote_first.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(model.wrote_first.load(Ordering::SeqCst));
        // A prompt mid-request gives it up, and the next is answered.
        host.prompt(&name, None, "second".into()).await.unwrap();
        let mut status = host.mind(&name).await.unwrap();
        for _ in 0..400 {
            if status.state == MindState::Idle {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
            status = host.mind(&name).await.unwrap();
        }
        assert_eq!(status.state, MindState::Idle);

        // It reads the history, the step included, and then whatever was
        // told: none of it is text, given up or answered, after that step.
        let last = status.length - 1;
        let mut body = response.into_body().into_data_stream();
        let mut stream = String::new();
        while !stream.contains(&format!("id: {last}\n")) {
            let chunk = tokio::time::timeout(Duration::from_secs(5), body.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            stream.push_str(std::str::from_utf8(&chunk).unwrap());
        }
        while let Ok(Some(chunk)) =
            tokio::time::timeout(Duration::from_millis(300), body.next()).await
        {
            stream.push_str(std::str::from_utf8(&chunk.unwrap()).unwrap());
        }
        assert!(!stream.contains("STALEOLD"), "{stream}");
        let after = &stream[stream.find(&format!("id: {last}\n")).unwrap()..];
        assert!(!after.contains("event: writing"), "{stream}");
    }
}
