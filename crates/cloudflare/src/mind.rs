//! One mind and its hands as one Durable Object.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, VecDeque};
use std::rc::Rc;
use std::time::Duration;

use futures_channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
use futures_channel::oneshot;
use futures_util::future::{Either, select};
use futures_util::{StreamExt, stream};
use mensor_api::{
    Access, History, MEDIA_HEADERS, Made, MakeBody, MindStatus, PAGE, Problem, PromptBody,
    PromptReply, Prompted, ReleaseBody, TokenName,
};
use mensor_hand::{Capabilities, Files};
use mensor_mind::{Conflict, Item, MindSettings, Settings, Trim, offers};
use mensor_object::{Object, Outgoing, PromptError, Storage, StorageError, step};
use mensor_protocol::{
    CallId, CallResult, FromHand, Hello, MAX_FRAME_BYTES, Name, PING, PONG, Refusal,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
// The object's attribute expands to code that names this crate.
use worker::wasm_bindgen::{self, JsCast, JsValue};
use worker::{
    Date, Delay, DurableObject, Env, Request, Response, Result, State, WebSocket,
    WebSocketIncomingMessage, WebSocketPair, WebSocketRequestResponsePair, console_error,
    console_log, durable_object, js_sys,
};

use crate::api::{self, Route};
use crate::provider::{self, Provider};
use crate::sql::{self, ObjectSql, SqlFiles, SqlStore};
use crate::web::Web;
use crate::{access, index, json, now, problem};

/// How long after an object starts work it is woken again if that work
/// never ended, because the object was stopped under it. `MENSOR_RECOVERY_MS`
/// sets another.
const RECOVERY: Duration = Duration::from_secs(30);

/// How many pieces of work one wake does before it sets the alarm and
/// returns, so that no wake outgrows the requests the platform allows one.
const STEPS_PER_WAKE: usize = 32;

/// How long a wake goes on starting new work. The platform interrupts an alarm
/// after fifteen minutes, and a model request may take four
/// ([`crate::provider::TIMEOUT`]), so a wake that starts nothing after eight
/// ends in time. One that is stopped anyway carries on as after any stop.
const WAKE: Duration = Duration::from_mins(8);

/// The most bytes of images a mind here holds and sends its model. An object has
/// 128 MB of memory, and a request is written out more than once in it.
const MAX_IMAGE_BYTES: usize = 8 * 1024 * 1024;

/// The most bytes of a request's body, as `mensor serve` takes.
const MAX_BODY: usize = 2 * 1024 * 1024;

/// How long a hand that pings may say nothing before its connection is ended,
/// as on `mensor serve`. `MENSOR_IDLE_MS` sets another.
const IDLE: Duration = Duration::from_mins(1);

/// How a connection ends whose token does. Dialling again tells the hand why.
const OVER: (u16, &str) = (1008, "this hand's token is no longer good");

type Shared = Rc<RefCell<Object<SqlStore<ObjectSql>>>>;

/// One mind: its history, its own hand and that hand's files, in this
/// object's database. Other hands dial in.
///
/// The alarm is the object's only worker. A prompt is stored and sets the
/// alarm; the alarm asks the model and runs the hand's calls until the mind
/// is idle. An object that is stopped mid-work wakes on the same alarm and
/// carries on from what it stored.
///
/// The platform keeps the hands' connections, and answers their pings, while
/// the object is out of memory, as it is whenever it has nothing to do: a call
/// may run on a hand for hours meanwhile. What a hand sends wakes it.
#[durable_object]
pub(crate) struct Mind {
    state: State,
    env: Env,
    capabilities: Capabilities,
    /// The mind, once a request or an alarm has needed it.
    object: RefCell<Option<Shared>>,
    /// Whether an alarm is doing the object's work now.
    working: Cell<bool>,
    /// Whether this object has set an alarm that is still to fire, so that
    /// it need not set another.
    armed: Cell<bool>,
    /// Those following the mind, each until the token it came by ends.
    watchers: RefCell<Vec<Watcher>>,
    /// Tells the alarm that is working to give up what it waits for.
    stopper: RefCell<Option<UnboundedSender<()>>>,
}

impl DurableObject for Mind {
    fn new(state: State, env: Env) -> Self {
        let storage = state.storage();
        if let Err(error) = sql::prepare(&storage.sql()) {
            console_error!("the object's tables could not be made: {error}");
        }
        // Answered with the object out of memory too, and not billed.
        match WebSocketRequestResponsePair::new(PING, PONG) {
            Ok(pair) => state.set_websocket_auto_response(&pair),
            Err(error) => console_error!("pings are not answered: {error:?}"),
        }
        let capabilities = Capabilities::new()
            .with(Files::new(SqlFiles::new(storage.sql())))
            .with(Web::default());
        Self {
            state,
            env,
            capabilities,
            object: RefCell::new(None),
            working: Cell::new(false),
            armed: Cell::new(false),
            watchers: RefCell::new(Vec::new()),
            stopper: RefCell::new(None),
        }
    }

    async fn fetch(&self, request: Request) -> Result<Response> {
        let url = request.url()?;
        let route = match api::route(request.method().as_ref(), url.path()) {
            Ok(route) => route,
            Err(refused) => return problem(&refused),
        };
        let access = match access(&request, &self.env)? {
            Ok(access) => access,
            Err(refused) => return problem(&refused),
        };
        if let Err(ended) = self.good(&access) {
            return problem(&ended);
        }
        self.end_what_is_over();
        let served = match route {
            // The worker asks each mind for its status instead.
            Route::List => Err(Problem::new(404, "a mind lists no others").into()),
            Route::Make(name) => self.make(name, &access, request).await,
            Route::End(name) => self.end(&name).await,
            Route::Delete(name) => self.delete(&name).await,
            Route::Prompt(name) => self.prompt(name, &access, request).await,
            Route::Interrupt(name) => self.interrupt(&name).await,
            Route::Status(name) => self.status(&name).await,
            Route::History(name) => self.history(&name, url.query()).await,
            Route::Events(name) => self.events(&name, access, url.query()).await,
            Route::Media(name, place) => self.media(&name, place, &request),
            Route::Attach(name) => self.dialled(name, &access, &request).await,
            Route::Release(name) => self.release(&name, &access, request).await,
            Route::Revoke(token) => self.revoke(&token),
        };
        match served {
            Ok(response) => Ok(response),
            Err(Unserved::Problem(refused)) => problem(&refused),
            Err(Unserved::Platform(error)) => Err(error),
        }
    }

    async fn websocket_message(
        &self,
        socket: WebSocket,
        message: WebSocketIncomingMessage,
    ) -> Result<()> {
        let Some(link) = Link::of(&socket) else {
            return Ok(());
        };
        if self.good(&link.access).is_err() {
            self.hang_up(&socket, OVER);
            return Ok(());
        }
        let message = match &message {
            WebSocketIncomingMessage::String(text) if text.len() > MAX_FRAME_BYTES => {
                self.hang_up(&socket, (1009, "the message is too long"));
                return Ok(());
            }
            WebSocketIncomingMessage::String(text) => FromHand::decode(text).ok(),
            WebSocketIncomingMessage::Binary(_) => None,
        };
        let heard = match (link.hand.clone(), message) {
            (None, Some(FromHand::Hello(hello))) => self.joins(&socket, link, *hello).await,
            (Some(hand), Some(FromHand::Result(result))) => {
                self.answered(&link.mind, &hand, result).await
            }
            _ => {
                self.hang_up(&socket, refused(Refusal::Protocol));
                Ok(())
            }
        };
        // Said again once the hand has dialled again.
        if heard.is_err() {
            self.forget();
        }
        heard.map_err(Into::into)
    }

    async fn websocket_close(
        &self,
        socket: WebSocket,
        _code: usize,
        _reason: String,
        _clean: bool,
    ) -> Result<()> {
        self.left(&socket);
        Ok(())
    }

    async fn websocket_error(&self, socket: WebSocket, _error: worker::Error) -> Result<()> {
        self.left(&socket);
        Ok(())
    }

    async fn alarm(&self) -> Result<Response> {
        self.armed.set(false);
        self.end_what_is_over();
        match self.work().await {
            Ok(()) => Response::empty(),
            Err(Unserved::Problem(refused)) => {
                // The platform runs a failed alarm again, a little later.
                console_error!("the object's work stopped: {}", refused.detail);
                Err(refused.detail.into())
            }
            Err(Unserved::Platform(error)) => Err(error),
        }
    }
}

/// What a hand's connection keeps while the object is out of memory.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Link {
    /// The mind it dialled.
    mind: Name,
    /// The hand, once it has said hello, until its connection ends or another
    /// takes its place.
    hand: Option<Name>,
    /// The last call it said it had read then.
    last_id: CallId,
    /// What it came by.
    access: Access,
}

impl Link {
    /// What `socket` keeps: nothing, once it was closed here.
    fn of(socket: &WebSocket) -> Option<Self> {
        socket.deserialize_attachment().ok().flatten()
    }
}

/// Someone following the mind.
struct Watcher {
    access: Access,
    told: UnboundedSender<Told>,
    /// Ends the stream as it is dropped, whatever is still to be sent.
    _open: oneshot::Sender<()>,
}

/// Ends a connection. The platform names it among those open until the hand
/// answers, which one that vanished never does: it keeps nothing from now on.
fn close(socket: &WebSocket, (code, reason): (u16, &str)) {
    let _ = socket.serialize_attachment(None::<Link>);
    let _ = socket.close(Some(code), Some(reason));
}

/// How a connection that is refused ends.
fn refused(refusal: Refusal) -> (u16, &'static str) {
    (refusal.code(), refusal.reason())
}

/// What those following a mind are told.
#[derive(Clone)]
enum Told {
    /// The history grew.
    Grew,
    /// The model wrote this of a reply that is not stored yet: a `writing`
    /// event, of the request that carried `seen`.
    Wrote { seen: u64, event: Vec<u8> },
}

/// Why a request was not served.
enum Unserved {
    Problem(Problem),
    Platform(worker::Error),
}

impl From<Unserved> for worker::Error {
    fn from(unserved: Unserved) -> Self {
        match unserved {
            Unserved::Problem(problem) => problem.detail.into(),
            Unserved::Platform(error) => error,
        }
    }
}

impl From<worker::Error> for Unserved {
    fn from(error: worker::Error) -> Self {
        Self::Platform(error)
    }
}

impl From<Problem> for Unserved {
    fn from(refused: Problem) -> Self {
        Self::Problem(refused)
    }
}

impl From<StorageError> for Unserved {
    fn from(error: StorageError) -> Self {
        Self::Problem(Problem::new(
            500,
            format!("the history could not be stored: {error}"),
        ))
    }
}

impl Mind {
    fn store(&self) -> SqlStore<ObjectSql> {
        SqlStore::new(ObjectSql::new(&self.state))
    }

    /// What a mind is told but for what it was made with: the model it asks,
    /// and the others it may be made with, `MENSOR_SYSTEM`,
    /// `MENSOR_COMPACT_AT` in tokens, where 0 never sums a conversation up,
    /// `MENSOR_TRIM_KEEP` and `MENSOR_TRIM_AT`, its trim, and
    /// `MENSOR_MAX_RETRIES`, how many times in a row it asks a model that
    /// may come back again.
    /// It is offered none of its own tools: it has no kin to talk to.
    fn settings(&self) -> Settings {
        let var = |name: &str| self.env.var(name).ok().map(|value| value.to_string());
        let models = provider::offered(&self.env);
        let mut settings = Settings {
            own: MindSettings {
                model: models.first().map(|own| own.name.clone()),
                system: var("MENSOR_SYSTEM").filter(|system| !system.is_empty()),
                ..MindSettings::default()
            },
            tools: Vec::new(),
            models,
            max_image_bytes: MAX_IMAGE_BYTES,
            ..Settings::default()
        };
        if let Some(tokens) = var("MENSOR_COMPACT_AT").and_then(|tokens| tokens.parse().ok()) {
            settings.compact_at = (tokens > 0).then_some(tokens);
        }
        if let Some(keep) = var("MENSOR_TRIM_KEEP").and_then(|keep| keep.parse().ok()) {
            let at = var("MENSOR_TRIM_AT").and_then(|tokens| tokens.parse().ok());
            settings.own.trim = Some(Trim { keep, at });
        }
        if let Some(retries) = var("MENSOR_MAX_RETRIES").and_then(|retries| retries.parse().ok()) {
            settings.max_retries = retries;
        }
        settings
    }

    /// The time `var` sets in milliseconds, or else `unset`.
    fn time(&self, var: &str, unset: Duration) -> Duration {
        let set = self.env.var(var).ok();
        set.and_then(|millis| millis.to_string().parse().ok())
            .map_or(unset, Duration::from_millis)
    }

    /// The mind stored here, if one has started.
    fn open(&self) -> std::result::Result<Option<Shared>, StorageError> {
        if let Some(object) = self.object.borrow().clone() {
            return Ok(Some(object));
        }
        let sockets = self.state.get_websockets();
        let links = sockets.iter().filter_map(Link::of);
        let connected: Vec<(Name, CallId)> = links
            .filter_map(|link| Some((link.hand?, link.last_id)))
            .collect();
        let declared = self.capabilities.declare();
        let opened = Object::open(declared, &connected, self.settings(), self.store())?;
        Ok(opened.map(|object| self.hold(object)))
    }

    /// The mind stored here, or a new one named `name`, which the index
    /// [has](Self::indexed).
    fn start(&self, name: Name) -> std::result::Result<Shared, StorageError> {
        match self.open()? {
            Some(object) => Ok(object),
            None => self.start_with(name, MindSettings::default()),
        }
    }

    /// A new mind named `name`, made with `made`.
    fn start_with(
        &self,
        name: Name,
        made: MindSettings,
    ) -> std::result::Result<Shared, StorageError> {
        let (declared, settings) = (self.capabilities.declare(), self.settings());
        let object = Object::start(name, boot(), made, declared, settings, self.store())?;
        Ok(self.hold(object))
    }

    /// Has the index hold `name` before its mind starts, so that none runs
    /// unlisted. Others may be served meanwhile, and start the mind or end the
    /// token `access` came by, which is refused then.
    async fn indexed(&self, name: &Name, access: &Access) -> std::result::Result<(), Unserved> {
        if self.open()?.is_none() {
            index::add(&self.env, name).await?;
            self.good(access)?;
        }
        Ok(())
    }

    fn hold(&self, object: Object<SqlStore<ObjectSql>>) -> Shared {
        let object = Rc::new(RefCell::new(object));
        self.object.replace(Some(Rc::clone(&object)));
        object
    }

    /// Lets go of the mind in memory after its storage failed, so the next
    /// request reads what was really stored. Those following it are cut
    /// off, and follow again from their cursors. So are its hands, which may
    /// not have been sent what was stored: each says hello again. A wake that
    /// is working stops, and the next does the work of what was stored.
    fn forget(&self) {
        self.object.replace(None);
        self.watchers.borrow_mut().clear();
        self.stop_waiting();
        for socket in self.state.get_websockets() {
            self.hang_up(&socket, (1011, "the mind failed"));
        }
    }

    /// The mind `name` asks about, which must be the one stored here.
    fn known(&self, name: &Name) -> std::result::Result<Shared, Unserved> {
        match self.open()? {
            Some(object) if object.borrow().name() == name => Ok(object),
            _ => Err(Problem::new(404, format!("no mind is named {name}")).into()),
        }
    }

    /// Tells everyone following the history that it grew.
    fn publish(&self) {
        self.tell(&Told::Grew);
    }

    /// Whether `object` is the mind in memory still, not one let go of.
    fn holds(&self, object: &Shared) -> bool {
        let held = self.object.borrow();
        held.as_ref().is_some_and(|held| Rc::ptr_eq(held, object))
    }

    /// Has a wake that is working stop waiting for what it waits for.
    fn stop_waiting(&self) {
        if let Some(stopper) = &*self.stopper.borrow() {
            let _ = stopper.unbounded_send(());
        }
    }

    /// Tells everyone following the mind, and forgets those who have gone or
    /// whose token has expired, which nothing else may have seen yet.
    fn tell(&self, told: &Told) {
        let mut watchers = self.watchers.borrow_mut();
        watchers.retain(|watcher| {
            watcher.access.good(now(), &BTreeSet::new()).is_ok()
                && watcher.told.unbounded_send(told.clone()).is_ok()
        });
    }

    /// Tells everyone following the mind the text its model has written
    /// for the request that carried `seen`.
    fn wrote(&self, seen: u64, at: u64, text: &str) {
        if !self.watchers.borrow().is_empty() {
            let event = api::writing(at, text);
            self.tell(&Told::Wrote { seen, event });
        }
    }

    /// Sets the alarm for now if the mind has work, and no alarm is doing
    /// it or is set to.
    async fn wake(&self, object: &Shared) -> Result<()> {
        if object.borrow().has_work() && !self.working.get() && !self.armed.replace(true) {
            let set = self.state.storage().set_alarm(Duration::ZERO).await;
            // Tried again when the mind is next asked anything.
            set.inspect_err(|_| self.armed.set(false))?;
        }
        Ok(())
    }

    /// Whether the token `access` came by is good now.
    fn good(&self, access: &Access) -> std::result::Result<(), Problem> {
        if access.is_host() {
            return Ok(());
        }
        let revoked = sql::revoked(&self.state.storage().sql());
        access.good(now(), &revoked.map_err(|error| Problem::new(500, error))?)
    }

    /// Takes `token` no longer, and ends what it opened. Nothing it asked is
    /// still to be done: each request is done, or given up, before the next.
    fn revoke(&self, token: &TokenName) -> std::result::Result<Response, Unserved> {
        sql::revoke(&self.state.storage().sql(), token).map_err(StorageError)?;
        console_log!("the token {token} was revoked");
        self.end_what_is_over();
        Ok(Response::empty()?.with_status(204))
    }

    /// Ends the connections and event streams whose token has ended, and the
    /// connections of hands that went quiet: the platform finds one whose
    /// machine vanished long after. It is looked for whenever the mind is asked
    /// anything, so that nothing wakes the object to look.
    fn end_what_is_over(&self) {
        let idle = self.time("MENSOR_IDLE_MS", IDLE);
        for socket in self.state.get_websockets() {
            let Some(link) = Link::of(&socket) else {
                continue;
            };
            if self.good(&link.access).is_err() {
                self.hang_up(&socket, OVER);
            } else if self.quiet_for(&socket).is_some_and(|quiet| quiet > idle) {
                self.hang_up(&socket, (1001, "nothing was heard from this hand"));
            }
        }
        let mut watchers = self.watchers.borrow_mut();
        watchers.retain(|watcher| self.good(&watcher.access).is_ok());
    }

    /// How long ago the platform last answered a ping on `socket`. None for a
    /// hand that never sent one, which it cannot tell from one that is there.
    fn quiet_for(&self, socket: &WebSocket) -> Option<Duration> {
        let state = self.state.as_raw();
        let name = JsValue::from_str("getWebSocketAutoResponseTimestamp");
        let last = js_sys::Reflect::get(state, &name).ok()?;
        let last = last.dyn_into::<js_sys::Function>().ok()?;
        let socket: &worker::web_sys::WebSocket = socket.as_ref();
        let last = last.call1(state, socket).ok()?;
        let last = last.dyn_into::<js_sys::Date>().ok()?.get_time();
        let now = js_sys::Date::now();
        Some(Duration::try_from_secs_f64((now - last) / 1000.0).unwrap_or_default())
    }

    /// Ends what is over within a second of when it is, for as long as this is
    /// awaited: the alarm does not come while a wake is working.
    async fn keep_ending(&self) -> std::convert::Infallible {
        loop {
            Delay::from(Duration::from_secs(1)).await;
            if self.next_expiry().is_some_and(|until| until <= now()) {
                self.end_what_is_over();
            }
        }
    }

    /// Sets the alarm for the end of `wait`, or of the first token to expire of
    /// those that opened something, or for neither.
    async fn arm(&self, wait: Option<Duration>) -> Result<()> {
        let left = self
            .next_expiry()
            .map(|until| Duration::from_secs(until.saturating_sub(now())));
        match wait.into_iter().chain(left).min() {
            Some(wait) => self.state.storage().set_alarm(wait).await,
            None => self.state.storage().delete_alarm().await,
        }
    }

    /// When the first of the tokens that opened something expires.
    fn next_expiry(&self) -> Option<u64> {
        let sockets = self.state.get_websockets();
        let links = sockets.iter().filter_map(Link::of);
        let watchers = self.watchers.borrow();
        let watching = watchers.iter().map(|watcher| watcher.access.clone());
        let opened = links.map(|link| link.access).chain(watching);
        let expires = opened.filter_map(|access| match access {
            Access::Root { until, .. } => until,
            Access::Host => None,
        });
        expires.min()
    }

    /// What is left of the mind's `wait` since its model failed.
    fn left_of(&self, wait: Duration) -> std::result::Result<Duration, StorageError> {
        let failed = sql::failed_at(&self.state.storage().sql()).map_err(StorageError)?;
        let over = u64::try_from(failed)
            .unwrap_or(0)
            .saturating_add(u64::try_from(wait.as_millis()).unwrap_or(u64::MAX));
        let now = Date::now().as_millis();
        Ok(Duration::from_millis(over.saturating_sub(now)))
    }

    /// Has the alarm come by the time `access` expires, if that is sooner.
    async fn arm_for(&self, access: &Access) -> Result<()> {
        let Access::Root {
            until: Some(until), ..
        } = access
        else {
            return Ok(());
        };
        let storage = self.state.storage();
        let left = until.saturating_sub(now());
        let set = storage.get_alarm().await?;
        let set = set.and_then(|at| u64::try_from(at / 1000).ok());
        if set.is_none_or(|at| at > *until) {
            storage.set_alarm(Duration::from_secs(left)).await?;
        }
        Ok(())
    }

    /// Takes a hand's dial. The connection is the platform's to keep, whether
    /// the object is in memory or not.
    async fn dialled(
        &self,
        name: Name,
        access: &Access,
        request: &Request,
    ) -> std::result::Result<Response, Unserved> {
        let upgrade = request.headers().get("upgrade")?;
        if !upgrade.is_some_and(|to| to.eq_ignore_ascii_case("websocket")) {
            return Err(Problem::new(426, "a hand dials with a WebSocket").into());
        }
        let WebSocketPair { client, server } = WebSocketPair::new()?;
        // Its mind would start from nothing, so it has a root name.
        if !name.is_root() {
            server.accept()?;
            close(&server, refused(Refusal::Name));
            return Ok(Response::from_websocket(client)?);
        }
        self.indexed(&name, access).await?;
        self.state.accept_web_socket(&server);
        server.serialize_attachment(Link {
            mind: name,
            hand: None,
            last_id: 0,
            access: access.clone(),
        })?;
        self.arm_for(access).await?;
        Ok(Response::from_websocket(client)?)
    }

    /// Joins the hand that said `hello` on `socket` to the mind, which its
    /// first hand may start. A newer connection of a hand replaces the older.
    async fn joins(
        &self,
        socket: &WebSocket,
        link: Link,
        hello: Hello,
    ) -> std::result::Result<(), Unserved> {
        let object = self.start(link.mind.clone())?;
        let (hand, last_id) = (hello.hand.clone(), hello.last_id);
        let joined = object.borrow_mut().attach(hello)?;
        if let Err(refusal) = joined {
            self.hang_up(socket, refused(refusal));
            return Ok(());
        }
        if let Some((older, _)) = self.link_of(&hand) {
            close(&older, refused(Refusal::Replaced));
        }
        let by = match &link.access {
            Access::Host => "the worker's own".to_owned(),
            Access::Root { token, .. } => token.to_string(),
        };
        console_log!("the hand {hand} joined {} with the token {by}", link.mind);
        socket.serialize_attachment(Link {
            hand: Some(hand),
            last_id,
            ..link
        })?;
        Ok(self.after(&object).await?)
    }

    /// Takes a result from `hand`.
    async fn answered(
        &self,
        mind: &Name,
        hand: &Name,
        result: CallResult,
    ) -> std::result::Result<(), Unserved> {
        let object = self.known(mind)?;
        let stored = object.borrow_mut().result(hand, result);
        stored?;
        Ok(self.after(&object).await?)
    }

    /// The connection of `hand`, and what it keeps.
    fn link_of(&self, hand: &Name) -> Option<(WebSocket, Link)> {
        let sockets = self.state.get_websockets().into_iter();
        let mut links = sockets.filter_map(|socket| {
            let link = Link::of(&socket)?;
            Some((socket, link))
        });
        links.find(|(_, link)| link.hand.as_ref() == Some(hand))
    }

    /// Ends a connection and tells the mind its hand is gone.
    fn hang_up(&self, socket: &WebSocket, why: (u16, &str)) {
        if let Some(Link { mind, hand, .. }) = Link::of(socket) {
            let hand = hand.map_or("a hand yet to say hello".into(), |hand| {
                format!("the hand {hand}")
            });
            console_log!("{hand} of {mind} was closed: {} {}", why.0, why.1);
        }
        self.gone(socket);
        close(socket, why);
    }

    /// The connection of a hand ended from its side, or was cut.
    fn left(&self, socket: &WebSocket) {
        if let Some(Link {
            mind,
            hand: Some(hand),
            ..
        }) = Link::of(socket)
        {
            console_log!("the hand {hand} of {mind} is gone");
        }
        self.gone(socket);
    }

    /// Tells the mind that the hand of `socket`, if it is still a hand's, is
    /// gone. A mind out of memory learns it as it is opened: the connection is
    /// not among those open then.
    fn gone(&self, socket: &WebSocket) {
        let hand = Link::of(socket).and_then(|link| link.hand);
        if let (Some(hand), Some(object)) = (hand, &*self.object.borrow()) {
            object.borrow_mut().detach(&hand);
        }
    }

    /// Does what follows a change to the mind: sends its hands what it has for
    /// them, stops the request it gave up, tells those who follow it, and has
    /// its work done.
    async fn after(&self, object: &Shared) -> Result<()> {
        self.send(object);
        // The wake stops waiting for a request the mind gave up, and goes on.
        if object.borrow().abandoned() {
            self.stop_waiting();
        }
        self.publish();
        self.wake(object).await
    }

    /// Sends the hands what the mind has for them. A hand that is not connected
    /// is told what it needs when it next says hello.
    fn send(&self, object: &Shared) {
        let outgoing = object.borrow_mut().outgoing();
        for (hand, outgoing) in outgoing {
            let Some((socket, link)) = self.link_of(&hand) else {
                continue;
            };
            match outgoing {
                Outgoing::Close(refusal) => self.hang_up(&socket, refused(refusal)),
                Outgoing::Message(_) if self.good(&link.access).is_err() => {
                    self.hang_up(&socket, OVER);
                }
                Outgoing::Message(message) => {
                    if socket.send_with_str(message.encode()).is_err() {
                        self.hang_up(&socket, (1011, "the hand could not be sent to"));
                    }
                }
            }
        }
    }

    /// A request's JSON body, once it has all come, if the request's token is
    /// good still.
    async fn body<T: DeserializeOwned>(
        &self,
        mut request: Request,
        access: &Access,
        shape: &str,
    ) -> std::result::Result<T, Problem> {
        // As the native host reads it: `request.json` takes fields it does not know.
        let unread = || Problem::new(400, shape);
        let mut chunks = request.stream().map_err(|_| unread())?;
        let mut body = Vec::new();
        while let Some(chunk) = chunks.next().await {
            body.extend(chunk.map_err(|_| unread())?);
            if body.len() > MAX_BODY {
                let detail = format!("a body is at most {MAX_BODY} bytes");
                return Err(Problem::new(400, detail));
            }
        }
        self.good(access)?;
        serde_json::from_slice(&body).map_err(|_| unread())
    }

    /// Lets a hand go, as `mensor serve` does.
    async fn release(
        &self,
        name: &Name,
        access: &Access,
        request: Request,
    ) -> std::result::Result<Response, Unserved> {
        let shape = "a release is JSON with a hand";
        let body: ReleaseBody = self.body(request, access, shape).await?;
        let object = self.known(name)?;
        let released = object.borrow_mut().release(&body.hand);
        match released {
            Ok(Ok(())) => {}
            Ok(Err(none)) => return Err(Problem::new(404, none.to_string()).into()),
            Err(error) => {
                self.forget();
                return Err(error.into());
            }
        }
        self.after(&object).await?;
        self.status(name).await
    }

    /// One image of an outcome, with [`MEDIA_HEADERS`].
    fn media(
        &self,
        name: &Name,
        place: (u64, usize),
        request: &Request,
    ) -> std::result::Result<Response, Unserved> {
        let item = self.known(name)?.borrow().item(place.0)?;
        let if_none_match = request.headers().get("if-none-match")?;
        let served = mensor_api::image(item.as_ref(), place, if_none_match.as_deref())?;
        let mut response = match served.bytes {
            Some(bytes) => Response::from_bytes(bytes)?,
            None => Response::empty()?.with_status(304),
        };
        let headers = response.headers_mut();
        headers.set("content-type", &served.media_type)?;
        headers.set("etag", &served.etag)?;
        for (name, value) in MEDIA_HEADERS {
            headers.set(name, value)?;
        }
        Ok(response)
    }

    async fn prompt(
        &self,
        name: Name,
        access: &Access,
        request: Request,
    ) -> std::result::Result<Response, Unserved> {
        nameable(&name)?;
        let shape = "a prompt is JSON with a text, and may have a key";
        let body: PromptBody = self.body(request, access, shape).await?;
        self.indexed(&name, access).await?;
        let object = self.start(name)?;
        let prompted = object.borrow_mut().prompt(body.key, body.text);
        let existing = match prompted {
            Ok(existing) => existing,
            Err(PromptError::Conflict(conflict)) => {
                return Err(Problem::new(409, conflict.to_string()).into());
            }
            Err(PromptError::Storage(error)) => {
                self.forget();
                return Err(error.into());
            }
        };
        self.after(&object).await?;
        let status = if existing {
            Prompted::Existing
        } else {
            Prompted::Accepted
        };
        Ok(json(status.status(), &PromptReply { status })?)
    }

    /// Makes a mind with settings of its own, as `mensor serve` does but from no
    /// other's history, which another object has.
    async fn make(
        &self,
        name: Name,
        access: &Access,
        request: Request,
    ) -> std::result::Result<Response, Unserved> {
        nameable(&name)?;
        let shape = "a mind is made with JSON that may have a model, effort, system and trim";
        let body: MakeBody = self.body(request, access, shape).await?;
        if body.from.is_some() {
            let detail = "a mind here is not made from another's history";
            return Err(Problem::new(501, detail).into());
        }
        let asked = body.settings();
        if self.open()?.is_none() {
            let settings = self.settings();
            let model = asked.model.as_deref().or(settings.own.model.as_deref());
            let model = model.unwrap_or_default();
            offers(&settings.models, model, asked.effort.as_deref())
                .map_err(|refused| Problem::new(400, refused.to_string()))?;
            if let Some(error) = provider::unaskable(&self.env, model) {
                return Err(Problem::new(400, error.to_string()).into());
            }
            self.indexed(&name, access).await?;
        }
        let made = if let Some(object) = self.open()? {
            let object = object.borrow();
            // One that was deleted left its name, used up.
            if object.read(0, 1)? == [Item::Ended] {
                return Err(Problem::new(409, Conflict::Ended(name).to_string()).into());
            }
            if *object.record().settings != asked {
                let detail = format!("a mind named {name} was made with other settings");
                return Err(Problem::new(409, detail).into());
            }
            Made::Existing
        } else {
            self.start_with(name.clone(), asked)?;
            Made::Made
        };
        Ok(self.status(&name).await?.with_status(made.status()))
    }

    /// Ends the mind, and then takes its name out of the index: one it could
    /// not be taken out of is listed no more all the same.
    async fn end(&self, name: &Name) -> std::result::Result<Response, Unserved> {
        let object = self.known(name)?;
        let ended = object.borrow_mut().end();
        if let Err(error) = ended {
            self.forget();
            return Err(error.into());
        }
        self.stop_waiting();
        self.after(&object).await?;
        if let Err(error) = index::remove(&self.env, name).await {
            console_error!("the mind {name} ended, and is in the index still: {error}");
        }
        self.status(name).await
    }

    /// Deletes a mind that has ended, all but its name. Whoever follows it hears
    /// no more.
    async fn delete(&self, name: &Name) -> std::result::Result<Response, Unserved> {
        let deleted = self.known(name)?.borrow_mut().delete(boot())?;
        if !deleted {
            let detail = format!("the mind {name} has not ended: end it first");
            return Err(Problem::new(409, detail).into());
        }
        console_log!("the mind {name} was deleted");
        self.object.replace(None);
        self.watchers.borrow_mut().clear();
        self.status(name).await
    }

    /// Stops the mind's turn, and whatever the alarm waits on for it.
    async fn interrupt(&self, name: &Name) -> std::result::Result<Response, Unserved> {
        let object = self.known(name)?;
        let interrupted = object.borrow_mut().interrupt();
        if let Err(error) = interrupted {
            self.forget();
            return Err(error.into());
        }
        self.stop_waiting();
        self.after(&object).await?;
        self.status(name).await
    }

    async fn status(&self, name: &Name) -> std::result::Result<Response, Unserved> {
        let object = self.known(name)?;
        self.wake(&object).await?;
        let object = object.borrow();
        let now = object.status();
        // A mind here is never a fork, and is offered none of its own tools.
        let status = MindStatus {
            mind: object.record().clone(),
            state: now.state,
            hands: object.connected(),
            waiting: now.waiting,
            watching: Vec::new(),
            background: Vec::new(),
            held: 0,
            length: now.length,
            report: now.report,
            retrying: now.retrying,
            switched: None,
        };
        Ok(json(200, &status)?)
    }

    async fn history(
        &self,
        name: &Name,
        query: Option<&str>,
    ) -> std::result::Result<Response, Unserved> {
        let after = mensor_api::after(query)?;
        let object = self.known(name)?;
        self.wake(&object).await?;
        let items = object.borrow().read(after, PAGE)?;
        Ok(json(200, &History::from(after, &items))?)
    }

    /// The history as server-sent events: every item from the cursor, then
    /// each new one as it is stored. An event's id is its item's index.
    /// Between them come `writing` events, with no id: the text of the
    /// reply the model is writing.
    async fn events(
        &self,
        name: &Name,
        access: Access,
        query: Option<&str>,
    ) -> std::result::Result<Response, Unserved> {
        let after = mensor_api::after(query)?;
        let object = self.known(name)?;
        self.wake(&object).await?;
        self.arm_for(&access).await?;
        let (sender, told) = unbounded();
        let (open, ended) = oneshot::channel();
        self.watchers.borrow_mut().push(Watcher {
            access,
            told: sender,
            _open: open,
        });

        let events = stream::unfold((object, after, told, true, VecDeque::new()), follow);
        let mut response = Response::from_stream(events.take_until(ended))?;
        let headers = response.headers_mut();
        headers.set("content-type", "text/event-stream")?;
        headers.set("cache-control", "no-store")?;
        Ok(response)
    }

    /// Does the mind's work until none is left, or this wake has done its
    /// share.
    async fn work(&self) -> std::result::Result<(), Unserved> {
        let Some(object) = self.open()? else {
            return Ok(self.arm(None).await?);
        };
        if self.working.get() {
            return Ok(());
        }
        // An alarm may come for a token that expired, before the mind has waited
        // out its model's failure.
        let retrying = object.borrow().retrying();
        if let Some(wait) = retrying {
            let left = self.left_of(wait)?;
            if !left.is_zero() {
                return Ok(self.arm(Some(left)).await?);
            }
        }
        self.working.set(true);
        if let Err(error) = self
            .arm(Some(self.time("MENSOR_RECOVERY_MS", RECOVERY)))
            .await
        {
            self.working.set(false);
            return Err(error.into());
        }
        self.armed.set(true);
        if retrying.is_some()
            && let Err(error) = object.borrow_mut().retry()
        {
            self.working.set(false);
            self.forget();
            return Err(error.into());
        }

        // What a request the mind gave up writes is told to nobody: its
        // future may run on until the wake notices.
        let model = Provider::from_env(&self.env, |seen, at, text| {
            if object.borrow().wants(seen) {
                self.wrote(seen, at, text);
            }
        });
        let (stopper, mut stop_signals) = unbounded();
        self.stopper.replace(Some(stopper));
        let began = Date::now().as_millis();
        let mut steps = 0;
        let more = loop {
            // Its storage failed, and what is in memory is not what is stored.
            if !self.holds(&object) {
                break Ok(true);
            }
            let spent = Duration::from_millis(Date::now().as_millis().saturating_sub(began));
            if steps == STEPS_PER_WAKE || spent > WAKE {
                break Ok(object.borrow().has_work());
            }
            // A stop that came between two pieces of work has nothing of
            // this wake's to stop.
            while stop_signals.try_recv().is_ok() {}
            let stepping = std::pin::pin!(step(&object, &self.capabilities, &model));
            let ending = std::pin::pin!(self.keep_ending());
            let stepping = select(stepping, ending);
            // A stop comes first: work on a mind that was let go of is not to be
            // stored, though it ended at the same time.
            let stepped = match select(stop_signals.next(), stepping).await {
                // The turn was interrupted, or a prompt gave up the request:
                // the object has answered for this work itself, so the wake
                // stops waiting for it.
                Either::Left(_) => Ok(true),
                Either::Right((Either::Left((stepped, _)), _)) => stepped,
                Either::Right((Either::Right((never, _)), _)) => match never {},
            };
            match stepped {
                Ok(true) => {
                    steps += 1;
                    self.send(&object);
                    self.publish();
                }
                Ok(false) => break Ok(false),
                Err(error) => break Err(error),
            }
        };
        self.stopper.replace(None);
        self.working.set(false);
        match more {
            Ok(true) => self.state.storage().set_alarm(Duration::ZERO).await?,
            Ok(false) => {
                // Cleared before the await, so that a prompt which arrives
                // during it sets an alarm of its own, sooner than a wait's.
                self.armed.set(false);
                let retrying = object.borrow().retrying();
                self.arm(retrying).await?;
            }
            Err(error) => {
                self.forget();
                return Err(error.into());
            }
        }
        Ok(())
    }
}

/// A followed mind: the index of the next item to read, what the mind
/// tells, whether the history may hold that item, and the events read and
/// not yet sent.
type Following<S> = (
    Rc<RefCell<Object<S>>>,
    u64,
    UnboundedReceiver<Told>,
    bool,
    VecDeque<Vec<u8>>,
);

/// The next event of a followed mind, once there is one. The stream ends
/// when the object lets go of the mind, or its history cannot be read.
///
/// The history is read a page at a time: at the start, and then only when
/// it is told to have grown. What is told comes in the order it happened,
/// so the text of a reply always comes before the step that holds it. The
/// text of a request answered or given up is dropped once the follower has
/// read an item that may have ended it: one that read the history late may
/// have sent those items already.
async fn follow<S: Storage>(
    (object, mut next, mut told, mut grew, mut ready): Following<S>,
) -> Option<(Result<Vec<u8>>, Following<S>)> {
    loop {
        if let Some(event) = ready.pop_front() {
            return Some((Ok(event), (object, next, told, grew, ready)));
        }
        if grew {
            let page = object.borrow().read(next, PAGE).ok()?;
            // A full page may not be the last.
            grew = page.len() == PAGE;
            for item in &page {
                ready.push_back(api::event(next, item));
                next += 1;
            }
            continue;
        }
        match told.next().await? {
            Told::Grew => grew = true,
            // The text of a request answered or given up is told to
            // nobody once this follower has read an item that may have
            // ended it, at `seen` or after: the object stops wanting it in
            // the same turn as it stores those items, and one that fell
            // behind reads them ahead of what was told.
            Told::Wrote { seen, .. } if next > seen && !object.borrow().wants(seen) => {}
            Told::Wrote { event, .. } => {
                return Some((Ok(event), (object, next, told, grew, ready)));
            }
        }
    }
}

/// Refuses `name` when no mind may have it that starts from nothing, as an
/// object's does: it is no root's.
fn nameable(name: &Name) -> std::result::Result<(), Problem> {
    if name.is_root() {
        return Ok(());
    }
    let detail = "a mind that starts from nothing has no '.' in its name, and at most 55 bytes";
    Err(Problem::new(400, detail))
}

/// A string no other hand has. It marks one hand's memory, and guards
/// nothing, so the platform's ordinary random numbers are enough.
fn boot() -> String {
    // The 52 random bits of each number the platform draws.
    let half = || js_sys::Math::random().to_bits() & ((1 << 52) - 1);
    format!("{:013x}{:013x}", half(), half())
}

#[cfg(test)]
mod tests {
    use futures_util::FutureExt;
    use mensor_mind::{Block, ModelReply, Stop, Usage};
    use mensor_object::{MemoryStorage, Work};

    use super::*;

    /// The `seen` of the request the object gives the host next.
    fn asked(object: &RefCell<Object<MemoryStorage>>) -> u64 {
        match object.borrow_mut().take() {
            Some(Work::Ask(request)) => request.seen,
            other => panic!("the model is not asked: {other:?}"),
        }
    }

    #[test]
    fn a_follower_that_falls_behind_tells_no_text_after_the_items_that_ended_it() {
        let object = Object::start(
            Name::new("a1").unwrap(),
            "b".into(),
            MindSettings::default(),
            Vec::new(),
            Settings::default(),
            MemoryStorage::new(),
        )
        .unwrap();
        let object = Rc::new(RefCell::new(object));
        // A follower that reads nothing of its events until the turn is
        // over: everything told meanwhile waits for it.
        let (watcher, told) = unbounded();
        let following = (Rc::clone(&object), 0, told, true, VecDeque::new());
        let wrote = |seen: u64, text: &str| {
            let event = api::writing(0, text);
            watcher.unbounded_send(Told::Wrote { seen, event }).unwrap();
        };

        object.borrow_mut().prompt(None, "first".into()).unwrap();
        watcher.unbounded_send(Told::Grew).unwrap();
        let first = asked(&object);
        wrote(first, "STALEOLD");
        // A prompt mid-request gives it up, and the next is answered.
        object.borrow_mut().prompt(None, "second".into()).unwrap();
        watcher.unbounded_send(Told::Grew).unwrap();
        let second = asked(&object);
        assert!(second > first);
        wrote(second, "NEWREPLY");
        let reply = ModelReply {
            model: None,
            content: vec![Block::Text {
                text: "NEWREPLY".into(),
            }],
            stop: Stop::EndTurn,
            usage: Usage::default(),
        };
        object.borrow_mut().replied(second, Ok(reply)).unwrap();
        watcher.unbounded_send(Told::Grew).unwrap();

        // It reads the history, the step included, and then whatever was
        // told: none of it is text, given up or answered, after that step.
        let mut events = std::pin::pin!(stream::unfold(following, follow));
        let mut read = String::new();
        while let Some(Some(event)) = events.next().now_or_never() {
            read.push_str(&String::from_utf8(event.unwrap()).unwrap());
        }
        let last = object.borrow().read(0, PAGE).unwrap().len() - 1;
        let step = read.find(&format!("id: {last}\n")).expect(&read);
        assert!(read[step..].contains(r#""type":"step""#), "{read}");
        assert!(!read.contains("STALEOLD"), "{read}");
        assert!(!read[step..].contains("event: writing"), "{read}");
    }
}
