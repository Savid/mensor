//! The worker on the real runtime: `wrangler dev` runs it on workerd, with a
//! scripted model beside it.
//!
//! These tests need Node, and the worker built by `make build-cloudflare`.
//! `make test-cloudflare` does both. They are ignored otherwise.

use std::collections::{BTreeMap, VecDeque};
use std::fmt::Write as _;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Once, PoisonError};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::serve::ListenerExt as _;
use axum::{Json, Router};
use base64::Engine as _;
use futures_util::{SinkExt, StreamExt};
use reqwest::Client;
use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{sleep, timeout};
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::{self, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

/// The wrangler that runs the worker. `WRANGLER` names another.
const WRANGLER: &str = "wrangler@4.160.1";

/// Downloads wrangler before any test runs it: npx downloading it twice at once
/// writes over the files of one that is already running, which then dies.
static DOWNLOADED: Once = Once::new();

/// The token the worker under test requires.
const TOKEN: &str = "token-for-tests";

/// One thing the scripted model does with a request.
enum Scripted {
    /// Answer with this message.
    Answer(Value),
    /// Answer with this message, and keep the connection open after it.
    Open(Value),
    /// Answer with this message, and end the body a moment after it.
    Late(Value),
    /// Never answer: the request hangs until its sender is gone.
    Hold,
    /// Answer with this message once the flag is set.
    After(Value, Arc<AtomicBool>),
    /// Answer that the API is overloaded, and to come back after this many
    /// seconds.
    Busy(&'static str),
}

/// A message of the Messages API with `content`, that says it read `input`
/// tokens.
fn answer(content: Value, input: u64) -> Value {
    let uses_tools = content
        .as_array()
        .is_some_and(|blocks| blocks.iter().any(|block| block["type"] == "tool_use"));
    let stop = if uses_tools { "tool_use" } else { "end_turn" };
    let mut answer = json!({
        "stop_reason": stop,
        "usage": {"input_tokens": input, "output_tokens": 1},
    });
    answer["content"] = content;
    answer
}

/// A stand-in for Claude's Messages API, and a slow page for `fetch`.
#[derive(Clone, Default)]
struct Model {
    script: Arc<Mutex<VecDeque<Scripted>>>,
    requests: Arc<Mutex<Vec<(HeaderMap, Value)>>>,
    slow: Arc<AtomicUsize>,
    given_up: Arc<AtomicUsize>,
    /// How many connections were made to it.
    connections: Arc<AtomicUsize>,
}

impl Model {
    async fn serve() -> (Self, String) {
        let model = Self::default();
        let router = Router::new()
            .route("/v1/messages", post(messages))
            .route("/slow", get(slow))
            .with_state(model.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let connections = Arc::clone(&model.connections);
        let listener = listener.tap_io(move |_| {
            connections.fetch_add(1, Ordering::SeqCst);
        });
        tokio::spawn(async move { axum::serve(listener, router).await });
        (model, format!("http://{address}"))
    }

    fn then(&self, content: Value) -> &Self {
        self.then_costing(content, 1)
    }

    /// Adds an answer that says it read `input` tokens.
    fn then_costing(&self, content: Value, input: u64) -> &Self {
        self.push(Scripted::Answer(answer(content, input)))
    }

    fn then_hold(&self) -> &Self {
        self.push(Scripted::Hold)
    }

    /// Adds an answer held back until the flag it returns is set.
    fn then_after(&self, content: Value) -> Arc<AtomicBool> {
        let released = Arc::new(AtomicBool::new(false));
        self.push(Scripted::After(answer(content, 1), Arc::clone(&released)));
        released
    }

    fn push(&self, scripted: Scripted) -> &Self {
        lock(&self.script).push_back(scripted);
        self
    }

    fn asked(&self) -> usize {
        lock(&self.requests).len()
    }

    fn request(&self, index: usize) -> (HeaderMap, Value) {
        lock(&self.requests)[index].clone()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

async fn messages(
    State(model): State<Model>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    lock(&model.requests).push((headers, body));
    let scripted = lock(&model.script).pop_front();
    match scripted {
        Some(Scripted::Answer(answer)) => {
            ([("content-type", "text/event-stream")], streamed(&answer)).into_response()
        }
        Some(Scripted::Open(answer)) => {
            let events = futures_util::stream::once(async move {
                Ok::<_, std::convert::Infallible>(streamed(&answer))
            });
            let body = Body::from_stream(events.chain(futures_util::stream::pending()));
            ([("content-type", "text/event-stream")], body).into_response()
        }
        Some(Scripted::Late(answer)) => {
            let events = [streamed(&answer), ":\n\n".into()];
            let events = futures_util::stream::iter(events).then(|event| async {
                sleep(Duration::from_millis(50)).await;
                Ok::<_, std::convert::Infallible>(event)
            });
            let body = Body::from_stream(events);
            ([("content-type", "text/event-stream")], body).into_response()
        }
        Some(Scripted::Hold) => std::future::pending().await,
        Some(Scripted::After(answer, released)) => {
            while !released.load(Ordering::SeqCst) {
                sleep(Duration::from_millis(10)).await;
            }
            ([("content-type", "text/event-stream")], streamed(&answer)).into_response()
        }
        Some(Scripted::Busy(seconds)) => (
            StatusCode::from_u16(529).unwrap(),
            [("retry-after", seconds)],
            Json(json!({"type": "error", "error": {
                "type": "overloaded_error",
                "message": "Overloaded",
            }})),
        )
            .into_response(),
        None => (
            StatusCode::BAD_REQUEST,
            Json(json!({"type": "error", "error": {
                "type": "invalid_request_error",
                "message": "the script has no reply left",
            }})),
        )
            .into_response(),
    }
}

/// A message as the events the API streams it in: a text in two pieces,
/// and a tool's input as JSON text.
fn streamed(answer: &Value) -> String {
    let mut events = vec![json!({"type": "message_start", "message": {
        "role": "assistant", "content": [], "usage": answer["usage"],
    }})];
    for (index, block) in answer["content"].as_array().unwrap().iter().enumerate() {
        let (start, deltas) = if let Some(text) = block["text"].as_str() {
            let middle = text.len() / 2;
            let pieces = [&text[..middle], &text[middle..]];
            let deltas = pieces.map(|piece| json!({"type": "text_delta", "text": piece}));
            (json!({"type": "text", "text": ""}), deltas.to_vec())
        } else {
            let mut start = block.clone();
            start["input"] = json!({});
            let input = block["input"].to_string();
            (
                start,
                vec![json!({"type": "input_json_delta", "partial_json": input})],
            )
        };
        events.push(json!({"type": "content_block_start", "index": index, "content_block": start}));
        for delta in deltas {
            events.push(json!({"type": "content_block_delta", "index": index, "delta": delta}));
        }
        events.push(json!({"type": "content_block_stop", "index": index}));
    }
    events.push(json!({"type": "message_delta",
                       "delta": {"stop_reason": answer["stop_reason"]},
                       "usage": {"output_tokens": answer["usage"]["output_tokens"]}}));
    events.push(json!({"type": "message_stop"}));
    events.iter().fold(String::new(), |mut stream, event| {
        let _ = write!(
            stream,
            "event: {}\ndata: {event}\n\n",
            event["type"].as_str().unwrap()
        );
        stream
    })
}

/// A page that is asked for and never arrives.
async fn slow(State(model): State<Model>) -> &'static str {
    /// Counts the page given up as its request is dropped.
    struct GivenUp(Arc<AtomicUsize>);
    impl Drop for GivenUp {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    let _given_up = GivenUp(model.given_up);
    model.slow.fetch_add(1, Ordering::SeqCst);
    std::future::pending().await
}

fn text(text: &str) -> Value {
    json!([{"type": "text", "text": text}])
}

fn uses(id: &str, name: &str, input: &Value) -> Value {
    json!([{"type": "tool_use", "id": id, "name": name, "input": input}])
}

/// The worker, run by `wrangler dev` over a directory that outlives it.
struct Worker {
    process: Child,
    url: String,
    http: Client,
    log: PathBuf,
}

impl Worker {
    /// Starts the worker over `directory`, where its objects' databases are
    /// kept, with its model at `model`.
    ///
    /// The ports it is given were free a moment before, and may not be by
    /// the time it listens: every test here picks ports at once. A worker
    /// that does not come up is said to have failed, with what wrangler
    /// wrote, and another is started on other ports.
    async fn start(directory: &Path, model: &str) -> Self {
        let deadline = Instant::now() + Duration::from_mins(3);
        loop {
            let mut worker = Self::spawn(directory, model).await;
            let Err(answered) = worker.up(Duration::from_secs(20)).await else {
                return worker;
            };
            let exited = worker.process.try_wait().ok().flatten();
            eprintln!(
                "a worker at {} did not start (exited: {exited:?}), and last answered: \
                 {answered}\nwrangler wrote:\n{}",
                worker.url,
                worker.written()
            );
            worker.kill();
            assert!(Instant::now() < deadline, "the worker did not start");
        }
    }

    async fn spawn(directory: &Path, model: &str) -> Self {
        let port = free_port().await;
        let inspector = free_port().await;
        let wrangler = std::env::var("WRANGLER").unwrap_or_else(|_| WRANGLER.into());
        DOWNLOADED.call_once(|| {
            let mut npx = Command::new("npx");
            npx.args(["--yes", &wrangler, "--version"]);
            let output = npx.output().expect("npx runs: these tests need Node");
            assert!(output.status.success(), "wrangler is there: {output:?}");
        });
        let path = directory.join("wrangler.log");
        let log = std::fs::File::create(&path).unwrap();
        let mut command = Command::new("npx");
        command
            .args(["--yes", &wrangler, "dev", "--config"])
            .arg(config(directory))
            .arg("--persist-to")
            .arg(directory.join("state"))
            .args(["--ip", "127.0.0.1", "--port", &port.to_string()])
            .args(["--inspector-port", &inspector.to_string()])
            .args(["--var", "ANTHROPIC_API_KEY:key-for-tests"])
            .args(["--var", &format!("ANTHROPIC_BASE_URL:{model}")])
            .args(["--var", &format!("MENSOR_TOKEN:{TOKEN}")])
            .args(["--var", "MENSOR_SYSTEM:Be brief."])
            .args(["--var", "MENSOR_FALLBACKS:off"])
            .args(["--var", "MENSOR_COMPACT_AT:1000"])
            .args(["--var", "MENSOR_RECOVERY_MS:500"])
            .args(["--var", "MENSOR_IDLE_MS:3000"])
            .args(["--var", "OPENAI_API_KEY:key-for-tests"])
            .args(["--var", &format!("OPENAI_BASE_URL:{model}/openai")])
            .args(["--var", "MENSOR_MODELS:claude-haiku-5-5,responses:gpt-6.2"])
            .stdin(Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            // The worker sees none of this machine's environment.
            .env_clear()
            .env("WRANGLER_SEND_METRICS", "false")
            .env("CI", "true");
        for kept in ["PATH", "HOME", "VOLTA_HOME"] {
            if let Ok(value) = std::env::var(kept) {
                command.env(kept, value);
            }
        }
        // Its own process group, so that the runtime it starts dies with it.
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        let process = command.spawn().expect("npx runs: these tests need Node");
        Self {
            process,
            url: format!("http://127.0.0.1:{port}"),
            http: {
                // A client built with TLS in it needs its cryptography chosen.
                let _ = rustls::crypto::ring::default_provider().install_default();
                let client = Client::builder().read_timeout(Duration::from_secs(20));
                client.build().unwrap()
            },
            log: path,
        }
    }

    /// The end of what wrangler wrote.
    fn written(&self) -> String {
        let written = std::fs::read_to_string(&self.log).unwrap_or_default();
        let from = written.len().saturating_sub(1500);
        written.get(from..).unwrap_or(&written).to_owned()
    }

    /// Waits until the worker is up, or says what it last answered.
    ///
    /// Wrangler's port answers before the worker behind it does, and a port
    /// may be answered by something else altogether, another test's worker
    /// too. This one is up once its own wrangler says that it has the port, and
    /// a request is refused in the worker's own words.
    async fn up(&mut self, within: Duration) -> Result<(), String> {
        let deadline = Instant::now() + within;
        let ready = format!("Ready on {}", self.url);
        loop {
            let answered = match self.http.get(self.mind("a1", "")).send().await {
                Ok(response) => {
                    let kind = response.headers().get("content-type").cloned();
                    let ours =
                        |kind: &reqwest::header::HeaderValue| kind == "application/problem+json";
                    if kind.as_ref().is_some_and(ours) && self.written().contains(&ready) {
                        return Ok(());
                    }
                    let status = response.status();
                    let body = response.text().await.unwrap_or_default();
                    let body: String = body.chars().take(300).collect();
                    format!("{status} {kind:?}: {body}")
                }
                Err(error) => error.to_string(),
            };
            let exited = matches!(self.process.try_wait(), Ok(Some(_)));
            if exited || Instant::now() > deadline {
                return Err(answered);
            }
            sleep(Duration::from_millis(100)).await;
        }
    }

    /// Stops the runtime at once, as a crash or a deploy does: nothing it
    /// was doing gets to finish.
    fn kill(&mut self) {
        let group = format!("-{}", self.process.id());
        let mut kill = Command::new("kill");
        kill.args(["-KILL", "--", &group]).stderr(Stdio::null());
        let _ = kill.status();
        let _ = self.process.wait();
    }

    fn mind(&self, mind: &str, rest: &str) -> String {
        format!("{}/v1/minds/{mind}{rest}", self.url)
    }

    async fn prompt(&self, mind: &str, body: Value) -> (StatusCode, Value) {
        let sent = self
            .http
            .post(self.mind(mind, "/prompt"))
            .bearer_auth(TOKEN)
            .json(&body);
        let response = sent.send().await.unwrap();
        let (status, answer) = (response.status(), response.text().await.unwrap());
        let read = serde_json::from_str(&answer);
        (
            status,
            read.unwrap_or_else(|_| panic!("{status}: {answer}")),
        )
    }

    async fn interrupt(&self, mind: &str) -> (StatusCode, Value) {
        let sent = self
            .http
            .post(self.mind(mind, "/interrupt"))
            .bearer_auth(TOKEN);
        let response = sent.send().await.unwrap();
        (response.status(), response.json().await.unwrap())
    }

    async fn get(&self, mind: &str, rest: &str) -> (StatusCode, Value) {
        let sent = self.http.get(self.mind(mind, rest)).bearer_auth(TOKEN);
        let response = sent.send().await.unwrap();
        (response.status(), response.json().await.unwrap())
    }

    /// Sends `method` to `path` with `token`: the status, and the answer.
    async fn ask(
        &self,
        method: &str,
        path: &str,
        token: &str,
        body: &Value,
    ) -> (StatusCode, Value) {
        let url = format!("{}/v1/{path}", self.url);
        let sent = self.http.request(method.parse().unwrap(), url);
        let sent = sent.bearer_auth(token).json(body);
        let response = sent.send().await.unwrap();
        (response.status(), response.json().await.unwrap())
    }

    async fn idle(&self, mind: &str) -> bool {
        let (_, status) = self.get(mind, "").await;
        status["state"] == "idle"
    }

    async fn history(&self, mind: &str) -> Vec<Value> {
        let (_, history) = self.get(mind, "/history").await;
        history["items"].as_array().unwrap().clone()
    }
}

/// A hand's end of its connection.
struct Hand(WebSocketStream<MaybeTlsStream<TcpStream>>);

impl Hand {
    /// Dials `mind` with `token`, or gives the status it is refused with.
    async fn dial(worker: &Worker, mind: &str, token: &str) -> Result<Self, StatusCode> {
        let url = worker.mind(mind, "/attach").replacen("http", "ws", 1);
        let mut request = url.into_client_request().unwrap();
        let bearer = format!("Bearer {token}").parse().unwrap();
        request.headers_mut().insert("authorization", bearer);
        match soon(Box::pin(tokio_tungstenite::connect_async(request))).await {
            Ok((socket, _)) => Ok(Self(socket)),
            Err(tungstenite::Error::Http(refused)) => Err(refused.status()),
            Err(error) => panic!("{error}"),
        }
    }

    /// Says hello to `mind` as `hand`, which looks at a screen.
    async fn greet(worker: &Worker, mind: &str, hand: &str, token: &str) -> Self {
        let mut joined = Self::dial(worker, mind, token).await.unwrap();
        let look = json!({"name": "look", "description": "Looks.", "input": {"type": "object"}});
        let screen = json!({"name": "screen", "operations": [look]});
        let hello = json!({"type": "hello", "hand": hand, "boot": hand, "lastId": 0,
            "capabilities": [screen]});
        joined.say(&hello).await;
        joined
    }

    /// Joins `mind` as `hand`.
    async fn join(worker: &Worker, mind: &str, hand: &str, token: &str) -> Self {
        let joined = Self::greet(worker, mind, hand, token).await;
        eventually("the hand has joined", || async {
            let (status, mind) = worker.get(mind, "").await;
            status == StatusCode::OK && mind["hands"].as_array().unwrap().contains(&json!(hand))
        })
        .await;
        joined
    }

    async fn say(&mut self, message: &Value) {
        let message = Message::text(message.to_string());
        self.0.send(message).await.unwrap();
    }

    /// What it is sent next, or the code its connection is closed with.
    async fn hear(&mut self) -> Result<Value, u16> {
        let heard = async {
            loop {
                match self.0.next().await.unwrap().unwrap() {
                    Message::Text(text) => return Ok(serde_json::from_str(&text).unwrap()),
                    Message::Close(frame) => return Err(frame.unwrap().code.into()),
                    _ => {}
                }
            }
        };
        soon(heard).await
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("wrangler wrote:\n{}", self.written());
        }
        self.kill();
    }
}

/// The worker's configuration without its build step, which `make
/// build-cloudflare` has already run, so that tests may start it side by
/// side.
fn config(directory: &Path) -> PathBuf {
    let here = Path::new(env!("CARGO_MANIFEST_DIR"));
    let built = here.join("build/index.js");
    assert!(
        built.exists(),
        "the worker is not built: run `make build-cloudflare`"
    );
    let written = std::fs::read_to_string(here.join("wrangler.toml")).unwrap();
    let mut config = String::new();
    let mut in_build = false;
    for line in written.lines() {
        if line.starts_with('[') {
            in_build = line == "[build]";
        }
        if in_build {
            continue;
        }
        if line.starts_with("main = ") {
            let _ = writeln!(config, "main = {:?}", built.display().to_string());
        } else {
            config.push_str(line);
            config.push('\n');
        }
    }
    let path = directory.join("wrangler.toml");
    std::fs::write(&path, config).unwrap();
    path
}

/// The database of `mind`'s object, which a worker over `directory` keeps.
fn database(directory: &Path, mind: &str) -> rusqlite::Connection {
    let files = std::fs::read_dir(directory.join("state/v3/do/mensor-Mind")).unwrap();
    let files = files.map(|file| file.unwrap().path());
    let mut found = files.filter(|file| file.extension().is_some_and(|kind| kind == "sqlite"));
    let own = format!("SELECT count(*) FROM hand WHERE core LIKE '%\"{mind}\"%'");
    let found = found.find_map(|file| {
        let database = rusqlite::Connection::open(file).unwrap();
        // One of the files is the platform's own, and has no such table.
        let owned = database.query_row(&own, [], |row| row.get::<_, i64>(0));
        (owned == Ok(1)).then_some(database)
    });
    found.unwrap_or_else(|| panic!("no object is that of {mind}"))
}

/// How many rows each table that has any holds in it.
fn rows(directory: &Path, mind: &str) -> BTreeMap<String, i64> {
    let database = database(directory, mind);
    // A name that starts with '_' is one of the platform's own.
    let listed =
        "SELECT name FROM sqlite_schema WHERE type = 'table' AND substr(name, 1, 1) <> '_'";
    let mut listed = database.prepare(listed).unwrap();
    let tables = listed.query_map([], |row| row.get::<_, String>(0)).unwrap();
    let counted = tables.map(|table| {
        let table = table.unwrap();
        let count = format!("SELECT count(*) FROM {table}");
        let count = database.query_row(&count, [], |row| row.get(0));
        (table, count.unwrap())
    });
    counted.filter(|(_, count)| *count > 0).collect()
}

async fn free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    listener.local_addr().unwrap().port()
}

/// What `awaited` comes to, which the runtime does not keep a test waiting for.
async fn soon<T>(awaited: impl Future<Output = T>) -> T {
    let within = timeout(Duration::from_secs(20), awaited);
    within.await.expect("the runtime answers within 20 s")
}

async fn eventually<F, Fut>(what: &str, mut check: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    let deadline = Instant::now() + Duration::from_mins(1);
    while !check().await {
        assert!(Instant::now() < deadline, "timed out waiting until {what}");
        sleep(Duration::from_millis(50)).await;
    }
}

fn kinds(items: &[Value]) -> Vec<&str> {
    items
        .iter()
        .map(|item| item["type"].as_str().unwrap())
        .collect()
}

fn outcome<'a>(items: &'a [Value], tool_use: &str) -> &'a Value {
    let found = items
        .iter()
        .find(|item| item["type"] == "outcome" && item["toolUse"] == tool_use);
    &found.unwrap_or_else(|| panic!("{tool_use} has no outcome"))["outcome"]
}

/// The tool results of a request to the model, each as its text and
/// whether it is an error.
fn told(request: &Value) -> Vec<(String, bool)> {
    let messages = request["messages"].as_array().unwrap();
    messages
        .iter()
        .flat_map(|message| message["content"].as_array().unwrap())
        .filter(|block| block["type"] == "tool_result")
        .map(|block| {
            let text = block["content"].as_str().unwrap().to_owned();
            (text, block["is_error"] == true)
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Node and the built worker: run `make test-cloudflare`"]
async fn a_mind_runs_whole_turns_inside_one_object() {
    let directory = tempfile::tempdir().unwrap();
    let (model, model_url) = Model::serve().await;
    let worker = Worker::start(directory.path(), &model_url).await;

    // A prompt starts the mind. The model writes a file through the hand.
    let haiku = json!({"path": "notes/haiku.txt", "content": "an old pond\n"});
    model
        .then(uses("tu_1", "write", &haiku))
        .then(text("Written."));
    worker
        .prompt("a1", json!({"text": "Write a haiku to notes/haiku.txt."}))
        .await;
    eventually("the first turn ends", || async {
        worker.idle("a1").await && worker.history("a1").await.len() == 6
    })
    .await;
    let items = worker.history("a1").await;
    assert_eq!(
        kinds(&items),
        ["attached", "prompt", "step", "call", "outcome", "step"]
    );
    assert_eq!(
        outcome(&items, "tu_1"),
        &json!({"output": "wrote 12 bytes to notes/haiku.txt"})
    );

    // The model was given the credential, the system prompt and the hand's
    // operations as tools, and was told how its call ended.
    let (headers, first) = model.request(0);
    assert_eq!(headers["x-api-key"], "key-for-tests");
    assert_eq!(first["system"], "Be brief.");
    let tools: Vec<&str> = first["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(tools, ["read", "write", "edit", "list", "fetch"]);
    assert_eq!(
        told(&model.request(1).1),
        [("wrote 12 bytes to notes/haiku.txt".to_owned(), false)]
    );

    // The file is in the object's database: a later turn reads it back, and
    // finds it in its directory.
    model
        .then(json!([
            {"type": "tool_use", "id": "tu_2", "name": "read", "input": {"path": "/notes/haiku.txt"}},
            {"type": "tool_use", "id": "tu_3", "name": "list", "input": {"path": "notes"}},
        ]))
        .then(text("It says: an old pond."));
    worker.prompt("a1", json!({"text": "Read it back."})).await;
    eventually("the second turn ends", || async {
        worker.idle("a1").await && worker.history("a1").await.len() == 13
    })
    .await;
    let items = worker.history("a1").await;
    assert_eq!(outcome(&items, "tu_2"), &json!({"output": "an old pond\n"}));
    assert_eq!(outcome(&items, "tu_3"), &json!({"output": "haiku.txt"}));

    // Another mind is another object, with a database of its own.
    model
        .then(uses("tu_4", "list", &json!({})))
        .then(text("Nothing here."));
    worker
        .prompt("b2", json!({"text": "What files are there?"}))
        .await;
    eventually("the other mind's turn ends", || async {
        worker.idle("b2").await && worker.history("b2").await.len() == 6
    })
    .await;
    assert_eq!(
        outcome(&worker.history("b2").await, "tu_4"),
        &json!({"output": "the directory is empty"})
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Node and the built worker: run `make test-cloudflare`"]
async fn the_api_is_the_one_a_server_has() {
    let directory = tempfile::tempdir().unwrap();
    let (model, model_url) = Model::serve().await;
    let worker = Worker::start(directory.path(), &model_url).await;

    // Nothing is served without the token, and no mind exists unprompted.
    let unauthorized = worker.http.get(worker.mind("a1", "")).send().await.unwrap();
    assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(worker.get("a1", "").await.0, StatusCode::NOT_FOUND);

    // A prompt is accepted before it is answered.
    model.then(text("Hello."));
    let prompt = json!({"key": "p1", "text": "Say hello."});
    let (status, accepted) = worker.prompt("a1", prompt.clone()).await;
    assert_eq!(
        (status, &accepted["status"]),
        (StatusCode::ACCEPTED, &json!("accepted"))
    );
    eventually("the turn ends", || async { worker.idle("a1").await }).await;
    let (_, status) = worker.get("a1", "").await;
    assert_eq!(
        status,
        json!({"name": "a1", "origin": "root", "state": "idle", "hands": ["local"], "waiting": [],
               "watching": [], "background": [], "held": 0, "length": 3,
               "report": {"said": "Hello."}})
    );

    // The same prompt under its key is not a second prompt.
    let (status, existing) = worker.prompt("a1", prompt).await;
    assert_eq!(
        (status, &existing["status"]),
        (StatusCode::OK, &json!("existing"))
    );
    let (status, _) = worker
        .prompt("a1", json!({"key": "p1", "text": "Something else."}))
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let long = json!({"text": "x".repeat(2 * 1024 * 1024)});
    let (status, _) = worker.prompt("a1", long).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(model.asked(), 1);

    // A history is read from any cursor, at once or as events.
    let (_, history) = worker.get("a1", "/history?after=2").await;
    assert_eq!(kinds(history["items"].as_array().unwrap()), ["step"]);
    assert_eq!(history["next"], 3);
    let events = worker.http.get(worker.mind("a1", "/events?after=1"));
    let mut events = events.bearer_auth(TOKEN).send().await.unwrap();
    assert_eq!(events.headers()["content-type"], "text/event-stream");
    let mut read = String::new();
    while !read.contains("id: 2\n") {
        let chunk = events.chunk().await.unwrap();
        read.push_str(&String::from_utf8_lossy(
            &chunk.expect("the stream stays open"),
        ));
    }
    assert!(
        read.starts_with("id: 1\ndata: {\"type\":\"prompt\""),
        "{read}"
    );

    // A reply is told as the model writes it, before the step that holds
    // it is stored.
    model.then(text("Hello again."));
    worker.prompt("a1", json!({"text": "And again."})).await;
    while !read.contains("id: 4\n") {
        let chunk = events.chunk().await.unwrap();
        read.push_str(&String::from_utf8_lossy(
            &chunk.expect("the stream stays open"),
        ));
    }
    let (before, _step) = read.split_once("id: 4\n").unwrap();
    let (_prompt, between) = before.split_once("id: 3\n").expect(&read);
    assert_eq!(written(between), "Hello again.", "{read}");
    assert!(between.contains("data: {\"at\":0,"), "{read}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Node and the built worker: run `make test-cloudflare`"]
async fn an_object_killed_while_its_model_is_asked_carries_on_by_itself() {
    let directory = tempfile::tempdir().unwrap();
    let (model, model_url) = Model::serve().await;
    let mut worker = Worker::start(directory.path(), &model_url).await;

    model.then_hold().then(text("Hello."));
    worker.prompt("a1", json!({"text": "Say hello."})).await;
    eventually("the model is asked", || async { model.asked() == 1 }).await;

    // The runtime dies with the model's answer still to come.
    worker.kill();
    let worker = Worker::start(directory.path(), &model_url).await;

    // Nobody asks the mind anything. Its alarm wakes it, and it asks again.
    eventually("the model is asked again", || async { model.asked() == 2 }).await;
    eventually("the turn ends", || async { worker.idle("a1").await }).await;
    let items = worker.history("a1").await;
    assert_eq!(kinds(&items), ["attached", "prompt", "step"]);
    assert_eq!(items[2]["content"], text("Hello."));
    assert_eq!(model.asked(), 2);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Node and the built worker: run `make test-cloudflare`"]
async fn an_answer_that_ended_is_not_waited_on_though_its_connection_stays_open() {
    let directory = tempfile::tempdir().unwrap();
    let (model, model_url) = Model::serve().await;
    let worker = Worker::start(directory.path(), &model_url).await;

    model.push(Scripted::Open(answer(text("Hello."), 1)));
    worker.prompt("a1", json!({"text": "Say hello."})).await;
    eventually("the turn ends", || async { worker.idle("a1").await }).await;
    let items = worker.history("a1").await;
    assert_eq!(items.last().unwrap()["content"], text("Hello."));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Node and the built worker: run `make test-cloudflare`"]
async fn one_connection_is_used_again_for_request_after_request() {
    let directory = tempfile::tempdir().unwrap();
    let (model, model_url) = Model::serve().await;
    let worker = Worker::start(directory.path(), &model_url).await;

    for asked in 1..=5 {
        model.push(Scripted::Late(answer(text("Hello."), 1)));
        worker.prompt("a1", json!({"text": "Say hello."})).await;
        eventually("the model is asked", || async { model.asked() == asked }).await;
        eventually("the turn ends", || async { worker.idle("a1").await }).await;
    }
    assert_eq!(model.connections.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Node and the built worker: run `make test-cloudflare`"]
async fn a_model_that_may_come_back_is_asked_again_on_the_alarm() {
    let directory = tempfile::tempdir().unwrap();
    let (model, model_url) = Model::serve().await;
    let worker = Worker::start(directory.path(), &model_url).await;

    // Busy for the request's own four retries, and then once more, after
    // the mind's wait: its own backoff, as the API asked for less.
    for _ in 0..5 {
        model.push(Scripted::Busy("0"));
    }
    model.then(text("Hello."));
    worker.prompt("a1", json!({"text": "Say hello."})).await;
    eventually("the model is asked again", || async { model.asked() == 6 }).await;
    eventually("the turn ends", || async { worker.idle("a1").await }).await;
    let items = worker.history("a1").await;
    assert_eq!(kinds(&items), ["attached", "prompt", "failed", "step"]);
    let waited = items[2]["retryMs"].as_u64().unwrap();
    assert!((22_500..=30_000).contains(&waited), "{waited}");

    // A wait longer than a request waits is the mind's, and a prompt cuts
    // it short.
    model.push(Scripted::Busy("600")).then(text("Back."));
    worker.prompt("a1", json!({"text": "Again."})).await;
    eventually("the mind waits", || async {
        worker.get("a1", "").await.1["state"] == "retrying"
    })
    .await;
    let (_, status) = worker.get("a1", "").await;
    assert_eq!(status["retrying"]["waitMs"], 600_000);
    worker.prompt("a1", json!({"text": "Are you back?"})).await;
    eventually("the turn ends", || async { worker.idle("a1").await }).await;
    assert_eq!(model.asked(), 8);
    let items = worker.history("a1").await;
    assert_eq!(items.last().unwrap()["content"], text("Back."));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Node and the built worker: run `make test-cloudflare`"]
async fn a_call_in_flight_when_its_object_is_killed_is_lost_and_never_run_again() {
    let directory = tempfile::tempdir().unwrap();
    let (model, model_url) = Model::serve().await;
    let mut worker = Worker::start(directory.path(), &model_url).await;

    let page = json!({"url": format!("{model_url}/slow")});
    model
        .then(uses("tu_1", "fetch", &page))
        .then(text("I will check before I try again."));
    worker
        .prompt("a1", json!({"text": "Fetch the page."}))
        .await;
    eventually("the page is asked for", || async {
        model.slow.load(Ordering::SeqCst) == 1
    })
    .await;

    // The runtime dies while the hand's call is still running.
    worker.kill();
    let worker = Worker::start(directory.path(), &model_url).await;

    // The call may have run, so it is not made again. The model is told.
    eventually("the model is asked what to do", || async {
        model.asked() == 2
    })
    .await;
    eventually("the turn ends", || async { worker.idle("a1").await }).await;
    let results = told(&model.request(1).1);
    assert!(
        matches!(&results[..], [(text, true)] if text.contains("its outcome is unknown")),
        "{results:?}"
    );
    assert_eq!(model.slow.load(Ordering::SeqCst), 1);
    let items = worker.history("a1").await;
    assert_eq!(
        kinds(&items),
        ["attached", "prompt", "step", "call", "outcome", "step"]
    );
    assert!(outcome(&items, "tu_1")["error"].is_string());
}

/// The text of every `writing` event in what an event stream sent.
fn written(read: &str) -> String {
    read.split("event: writing\ndata: ")
        .skip(1)
        .map(|event| {
            let data = event.lines().next().unwrap();
            let writing: Value = serde_json::from_str(data).unwrap();
            writing["text"].as_str().unwrap().to_owned()
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Node and the built worker: run `make test-cloudflare`"]
async fn a_prompt_mid_request_asks_again_and_the_old_answer_is_told_to_nobody() {
    let directory = tempfile::tempdir().unwrap();
    let (model, model_url) = Model::serve().await;
    let worker = Worker::start(directory.path(), &model_url).await;

    let released = model.then_after(text("STALEOLD"));
    model.then(text("NEWREPLY"));
    worker.prompt("a1", json!({"text": "Say something."})).await;
    let events = worker.http.get(worker.mind("a1", "/events?after=0"));
    let mut events = events.bearer_auth(TOKEN).send().await.unwrap();
    let read = Arc::new(Mutex::new(String::new()));
    let reading = Arc::clone(&read);
    tokio::spawn(async move {
        while let Ok(Some(chunk)) = events.chunk().await {
            lock(&reading).push_str(&String::from_utf8_lossy(&chunk));
        }
    });
    eventually("the model is asked", || async { model.asked() == 1 }).await;

    // A prompt while the model answers: it is asked again at once, with
    // the prompt in view, and does not wait for the answer it gave up.
    worker
        .prompt("a1", json!({"text": "Say something new."}))
        .await;
    eventually("the model is asked again", || async { model.asked() == 2 }).await;
    // The answer given up comes anyway.
    released.store(true, Ordering::SeqCst);
    eventually("the turn ends", || async { worker.idle("a1").await }).await;

    let items = worker.history("a1").await;
    assert_eq!(kinds(&items), ["attached", "prompt", "prompt", "step"]);
    assert_eq!(items[3]["content"][0]["text"], "NEWREPLY");
    eventually("the step is told", || async {
        lock(&read).contains("id: 3\n")
    })
    .await;
    let read = lock(&read).clone();
    assert_eq!(written(&read), "NEWREPLY", "{read}");
    assert_eq!(model.asked(), 2);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Node and the built worker: run `make test-cloudflare`"]
async fn an_interrupt_ends_the_turn_and_frees_the_object_at_once() {
    let directory = tempfile::tempdir().unwrap();
    let (model, model_url) = Model::serve().await;
    let worker = Worker::start(directory.path(), &model_url).await;

    // While the model is asked, and never answers.
    model.then_hold().then(text("A short one."));
    worker
        .prompt("a1", json!({"text": "Write a long essay."}))
        .await;
    eventually("the model is asked", || async { model.asked() == 1 }).await;
    let (status, mind) = worker.interrupt("a1").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(mind["state"], "idle");
    let items = worker.history("a1").await;
    assert_eq!(kinds(&items), ["attached", "prompt", "paused"]);

    // The object does not wait for the answer it gave up on.
    worker
        .prompt("a1", json!({"text": "A short one, then."}))
        .await;
    eventually("the next turn ends", || async {
        model.asked() == 2 && worker.idle("a1").await
    })
    .await;
    let items = worker.history("a1").await;
    assert_eq!(
        kinds(&items),
        ["attached", "prompt", "paused", "prompt", "step"]
    );

    // While the hand fetches a page that never arrives.
    let page = json!({"url": format!("{model_url}/slow")});
    model.then(uses("tu_1", "fetch", &page));
    worker
        .prompt("a1", json!({"text": "Fetch the page."}))
        .await;
    eventually("the page is asked for", || async {
        model.slow.load(Ordering::SeqCst) == 1
    })
    .await;
    let (_, mind) = worker.interrupt("a1").await;
    assert_eq!(mind["state"], "idle");
    let items = worker.history("a1").await;
    assert_eq!(outcome(&items, "tu_1")["error"], "cancelled");
    eventually("the request is given up", || async {
        model.given_up.load(Ordering::SeqCst) == 1
    })
    .await;
    // The model is not asked what to do about a call the user stopped.
    assert_eq!(model.asked(), 3);

    // An interrupt with nothing to stop changes nothing.
    let stored = items.len();
    let (status, _) = worker.interrupt("a1").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(worker.history("a1").await.len(), stored);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Node and the built worker: run `make test-cloudflare`"]
async fn an_object_wakes_from_its_last_summary_and_keeps_its_whole_history() {
    let directory = tempfile::tempdir().unwrap();
    let (model, model_url) = Model::serve().await;
    let mut worker = Worker::start(directory.path(), &model_url).await;

    // A step that read as much as a request may hold is summed up before
    // the next one.
    model.then_costing(text("Hi."), 999);
    let hello = json!({"key": "k1", "text": "Hello."});
    worker.prompt("a1", hello.clone()).await;
    eventually("the turn ends", || async { worker.idle("a1").await }).await;
    model
        .then(text("We greeted each other."))
        .then(text("Paris."));
    worker
        .prompt("a1", json!({"text": "What is the capital of France?"}))
        .await;
    eventually("the next turn ends", || async {
        worker.idle("a1").await && worker.history("a1").await.len() == 6
    })
    .await;
    let items = worker.history("a1").await;
    assert_eq!(
        kinds(&items),
        ["attached", "prompt", "step", "prompt", "summary", "step"]
    );
    // A mind starts from what the step before the summary had not seen.
    assert_eq!(items[4]["from"], 2);

    // The runtime dies. The object that wakes holds the end of its history,
    // from the summary, and its database the whole.
    worker.kill();
    let worker = Worker::start(directory.path(), &model_url).await;
    let (_, status) = worker.get("a1", "").await;
    assert_eq!(
        (&status["state"], &status["length"]),
        (&json!("idle"), &json!(6))
    );
    assert_eq!(worker.history("a1").await, items);
    let (_, page) = worker.get("a1", "/history?after=4").await;
    assert_eq!(
        kinds(page["items"].as_array().unwrap()),
        ["summary", "step"]
    );

    // A key from before the summary is still the prompt it was.
    let (status, existing) = worker.prompt("a1", hello).await;
    assert_eq!(
        (status, &existing["status"]),
        (StatusCode::OK, &json!("existing"))
    );
    let (status, _) = worker
        .prompt("a1", json!({"key": "k1", "text": "Goodbye."}))
        .await;
    assert_eq!(status, StatusCode::CONFLICT);

    // The next step reads the summary and what followed it.
    model.then(text("Lyon is not."));
    worker.prompt("a1", json!({"text": "And Lyon?"})).await;
    eventually("the last turn ends", || async {
        worker.idle("a1").await && worker.history("a1").await.len() == 8
    })
    .await;
    let (_, asked) = model.request(model.asked() - 1);
    let messages = asked["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 3);
    assert!(
        messages[0]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("We greeted each other.")
    );
}

/// The bytes of a PNG by its header, and nothing in it but noise: about as
/// large as one image may be.
fn picture(of: u8) -> Vec<u8> {
    let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
    png.extend([0, 0, 2, 0, 0, 0, 2, 0, 8, 2, 0, 0, 0, 0, 0, 0, 0]);
    png.resize(3_000_000, of);
    png
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Node and the built worker: run `make test-cloudflare`"]
async fn a_hand_elsewhere_works_while_the_object_sleeps() {
    let directory = tempfile::tempdir().unwrap();
    let (model, model_url) = Model::serve().await;
    let worker = Worker::start(directory.path(), &model_url).await;
    // The first hand to dial a mind starts it.
    let mut phone = Hand::join(&worker, "a1", "phone", TOKEN).await;

    model
        .then(uses("tu_1", "look", &json!({})))
        .then(text("I see it."));
    worker.prompt("a1", json!({"text": "Look."})).await;
    let call = phone.hear().await.unwrap();
    assert_eq!((&call["type"], &call["id"]), (&json!("call"), &json!(1)));
    assert_eq!(worker.get("a1", "").await.1["state"], "working");

    // The platform puts an object with nothing to do out of memory after ten
    // seconds. The result wakes it, and is more than one row holds.
    sleep(Duration::from_secs(12)).await;
    assert_eq!(worker.get("a1", "").await.1["state"], "working");
    let encode = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);
    let media: Vec<Value> = (1..=3)
        .map(|of| {
            json!({"mediaType": "image/png", "width": 512, "height": 512,
                "data": encode(&picture(of))})
        })
        .collect();
    phone
        .say(&json!({"type": "result", "id": 1, "output": "seen", "media": media}))
        .await;
    assert_eq!(phone.hear().await, Ok(json!({"type": "ack", "ids": [1]})));
    eventually("the turn ends", || worker.idle("a1")).await;
    let items = worker.history("a1").await;
    let at = items.iter().position(|item| item["type"] == "outcome");
    let image = worker.mind("a1", &format!("/media/{}/2", at.unwrap()));
    let image = worker.http.get(image).bearer_auth(TOKEN).send().await;
    let same = image.unwrap().bytes().await.unwrap() == picture(3);
    assert!(same, "an image is served as it was sent");

    // One that pinged, and then vanished, is found gone.
    let mut laptop = Hand::join(&worker, "a1", "laptop", TOKEN).await;
    laptop.0.send(Message::text("ping")).await.unwrap();
    let pong = soon(laptop.0.next()).await.unwrap().unwrap();
    assert_eq!(pong, Message::text("pong"));
    let hands = async || worker.get("a1", "").await.1["hands"].clone();
    assert_eq!(hands().await, json!(["laptop", "local", "phone"]));
    sleep(Duration::from_secs(4)).await;
    assert_eq!(hands().await, json!(["local", "phone"]));
    assert_eq!(laptop.hear().await, Err(1001));

    // A newer connection of the hand takes the older one's place, and a hand
    // let go does not come back.
    let mut again = Hand::join(&worker, "a1", "phone", TOKEN).await;
    assert_eq!(phone.hear().await, Err(4002));
    let release = async |hand: &str| {
        let sent = worker.http.post(worker.mind("a1", "/release"));
        let sent = sent.bearer_auth(TOKEN).json(&json!({"hand": hand}));
        sent.send().await.unwrap().status()
    };
    assert_eq!(release("phone").await, StatusCode::OK);
    assert_eq!(again.hear().await, Err(4003));
    assert_eq!(worker.get("a1", "").await.1["hands"], json!(["local"]));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Node and the built worker: run `make test-cloudflare`"]
async fn a_minds_token_opens_that_mind_alone_until_it_ends() {
    let directory = tempfile::tempdir().unwrap();
    let (_, model_url) = Model::serve().await;
    let mut worker = Worker::start(directory.path(), &model_url).await;
    let secret = mensor_api::Token::new(TOKEN).unwrap();
    let made = |name: &str, until| mensor_api::mind_token(&secret, &name.parse().unwrap(), until);
    let (kept, revoked) = (made("a1.00000001", None), made("a1.00000002", None));

    let mut stays = Hand::join(&worker, "a1", "stays", &kept).await;
    let mut goes = Hand::join(&worker, "a1", "goes", &revoked).await;
    let elsewhere = Hand::dial(&worker, "b2", &kept).await;
    assert_eq!(elsewhere.err(), Some(StatusCode::FORBIDDEN));
    let events = worker.http.get(worker.mind("a1", "/events"));
    let events = events.bearer_auth(&revoked).send().await.unwrap();

    let revoke = async |by: &str| {
        let url = format!("{}/v1/tokens/a1.00000002", worker.url);
        let sent = worker.http.delete(url).bearer_auth(by).send();
        sent.await.unwrap().status()
    };
    assert_eq!(revoke(&kept).await, StatusCode::FORBIDDEN);
    assert_eq!(revoke(TOKEN).await, StatusCode::NO_CONTENT);
    assert_eq!(goes.hear().await, Err(1008));
    let ended = timeout(Duration::from_secs(20), events.text()).await;
    assert!(ended.is_ok(), "its event stream ends");
    assert_eq!(
        worker.get("a1", "").await.1["hands"],
        json!(["local", "stays"])
    );

    // One that expires ends what it opened, with nothing else to wake the mind.
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    let brief = made("a1.00000003", Some(now.unwrap().as_secs() + 3));
    let mut brief = Hand::join(&worker, "a1", "brief", &brief).await;
    assert_eq!(brief.hear().await, Err(1008));

    // A revoked token stays so, and the hand that was left dials again.
    worker.kill();
    assert!(
        soon(stays.0.next())
            .await
            .is_none_or(|heard| heard.is_err())
    );
    let worker = Worker::start(directory.path(), &model_url).await;
    let refused = worker.http.get(worker.mind("a1", "/attach"));
    let refused = refused.bearer_auth(&revoked).send().await.unwrap();
    assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);
    let why = "the token a1.00000002 was revoked";
    assert_eq!(refused.headers()["mensor-detail"], why);
    Hand::join(&worker, "a1", "stays", &kept).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Node and the built worker: run `make test-cloudflare`"]
async fn a_token_expires_as_the_mind_works_or_waits_for_its_model() {
    let directory = tempfile::tempdir().unwrap();
    let (model, model_url) = Model::serve().await;
    let worker = Worker::start(directory.path(), &model_url).await;
    let secret = mensor_api::Token::new(TOKEN).unwrap();
    let brief = |name: &str| {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        let until = now.unwrap().as_secs() + 3;
        mensor_api::mind_token(&secret, &name.parse().unwrap(), Some(until))
    };

    // The model is asked and does not answer, so no alarm comes.
    model.then_hold().then_hold();
    worker.prompt("a1", json!({"text": "Think."})).await;
    eventually("the model is asked", || async { model.asked() == 1 }).await;
    let token = brief("a1.00000001");
    let mut hand = Hand::join(&worker, "a1", "brief", &token).await;
    let get = |rest: &str| worker.http.get(worker.mind("a1", rest)).bearer_auth(&token);
    let events = get("/events").send().await.unwrap();
    while get("").send().await.unwrap().status() == StatusCode::OK {
        sleep(Duration::from_millis(5)).await;
    }
    // Its stream is told nothing from then on.
    worker.prompt("a1", json!({"text": "Too late."})).await;
    let told = timeout(Duration::from_secs(20), events.text()).await;
    let told = told.unwrap().unwrap();
    assert!(
        told.contains("Think.") && !told.contains("Too late."),
        "{told}"
    );
    assert_eq!(hand.hear().await, Err(1008));

    // A hand that vanished never answers the close. Its mind waits for a model
    // that is busy, and no sooner for the token.
    let vanished = Hand::join(&worker, "b2", "brief", &brief("b2.00000001")).await;
    model.push(Scripted::Busy("600"));
    worker.prompt("b2", json!({"text": "Think."})).await;
    sleep(Duration::from_secs(6)).await;
    assert_eq!(model.asked(), 3, "once for each prompt");
    assert_eq!(worker.get("b2", "").await.1["hands"], json!(["local"]));
    drop(vanished);
}

/// The names of the minds a list holds.
fn names(minds: &Value) -> Vec<&str> {
    let minds = minds.as_array().unwrap().iter();
    minds.map(|mind| mind["name"].as_str().unwrap()).collect()
}

/// The model, effort and system prompt of a request to the model.
fn asked((_, request): (HeaderMap, Value)) -> [Value; 3] {
    let effort = request["output_config"]["effort"].clone();
    [request["model"].clone(), effort, request["system"].clone()]
}

/// A mind's own token, `id` its last part.
fn token_of(mind: &str, id: &str) -> String {
    let secret = mensor_api::Token::new(TOKEN).unwrap();
    mensor_api::mind_token(&secret, &format!("{mind}.{id}").parse().unwrap(), None)
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Node and the built worker: run `make test-cloudflare`"]
async fn minds_are_made_with_settings_of_their_own_and_listed() {
    let directory = tempfile::tempdir().unwrap();
    let (model, model_url) = Model::serve().await;
    let mut worker = Worker::start(directory.path(), &model_url).await;

    // A mind is made once, of what the worker offers.
    let put = async |mind: &str, body: Value| {
        let path = format!("minds/{mind}");
        worker.ask("PUT", &path, TOKEN, &body).await.0.as_u16()
    };
    let judge = json!({"model": "claude-haiku-5-5", "effort": "low", "system": "Be a judge."});
    assert_eq!(put("judge", judge.clone()).await, 201);
    assert_eq!(put("judge", judge).await, 200);
    assert_eq!(put("judge", json!({})).await, 409);
    assert_eq!(put("x", json!({"model": "gpt-5"})).await, 400);
    assert_eq!(put("x", json!({"effort": "none"})).await, 400);
    assert_eq!(put("x", json!({"color": "red"})).await, 400);
    let from = json!({"from": {"mind": "judge", "at": 1, "hand": "local"}});
    assert_eq!(put("x", from).await, 501);

    // It asks as it was made to, and one that a prompt started as the worker says.
    model.then(text("Guilty.")).then(text("Hello."));
    worker.prompt("judge", json!({"text": "Well?"})).await;
    eventually("the judge rests", || worker.idle("judge")).await;
    worker.prompt("a1", json!({"text": "Say hello."})).await;
    eventually("the other rests", || worker.idle("a1")).await;
    let own = ["claude-haiku-5-5", "low", "Be a judge."];
    assert_eq!(asked(model.request(0)), own);
    assert_eq!(asked(model.request(1))[2], "Be brief.");
    // A model behind another API is asked there, where nothing answers here.
    assert_eq!(put("gpt", json!({"model": "gpt-6.2"})).await, 201);
    worker.prompt("gpt", json!({"text": "Say hello."})).await;
    eventually("the third rests", || worker.idle("gpt")).await;
    let report = worker.get("gpt", "").await.1["report"].to_string();
    assert!(report.contains("failed") && model.asked() == 2, "{report}");

    // Each is listed to whoever reaches it, one that its first hand started too.
    let _phone = Hand::join(&worker, "well", "phone", TOKEN).await;
    let all = ["a1", "gpt", "judge", "well"];
    let list = async |token: &str| worker.ask("GET", "minds", token, &json!({})).await;
    let (_, listed) = list(TOKEN).await;
    assert_eq!(names(&listed), all);
    assert_eq!(
        listed[2],
        json!({"name": "judge", "origin": "root", "model": "claude-haiku-5-5", "effort": "low",
               "state": "idle", "hands": ["local"], "waiting": [], "watching": [],
               "background": [], "held": 0, "length": 3})
    );
    let token = token_of("judge", "00000001");
    assert_eq!(names(&list(&token).await.1), ["judge"]);
    let revoke = format!("{}/v1/tokens/judge.00000001", worker.url);
    let revoke = worker.http.delete(revoke).bearer_auth(TOKEN);
    revoke.send().await.unwrap();
    assert_eq!(list(&token).await.0, StatusCode::UNAUTHORIZED);

    // All of it outlives the runtime.
    worker.kill();
    let worker = Worker::start(directory.path(), &model_url).await;
    let (_, listed) = worker.ask("GET", "minds", TOKEN, &json!({})).await;
    assert_eq!(names(&listed), all);
    model.then(text("Still guilty."));
    worker.prompt("judge", json!({"text": "And now?"})).await;
    eventually("the judge rests again", || worker.idle("judge")).await;
    assert_eq!(asked(model.request(2)), own);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Node and the built worker: run `make test-cloudflare`"]
async fn a_mind_that_ends_does_nothing_more_and_is_deleted_whole() {
    let directory = tempfile::tempdir().unwrap();
    let (model, model_url) = Model::serve().await;
    let worker = Worker::start(directory.path(), &model_url).await;
    let ask = async |method: &str, path: &str| {
        let (status, answer) = worker.ask(method, path, TOKEN, &json!({})).await;
        (status.as_u16(), answer)
    };
    assert_eq!(ask("PUT", "minds/b2").await.0, 201);

    // It has a file, and images that take more than one row.
    let token = token_of("a1", "00000001");
    let mut phone = Hand::join(&worker, "a1", "phone", &token).await;
    let note = json!({"path": "note.txt", "content": "Hush."});
    model
        .then(uses("tu_1", "write", &note))
        .then(uses("tu_2", "look", &json!({})))
        .then_hold();
    worker.prompt("a1", json!({"text": "Look."})).await;
    let call = phone.hear().await.unwrap();
    let encode = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);
    let media = [1, 2].map(|of| {
        json!({"mediaType": "image/png", "width": 512, "height": 512,
               "data": encode(&picture(of))})
    });
    let seen = json!({"type": "result", "id": call["id"], "output": "seen", "media": media});
    phone.say(&seen).await;
    assert_eq!(phone.hear().await.unwrap()["type"], "ack");
    eventually("the model is asked", || async {
        worker.get("a1", "").await.1["state"] == "thinking"
    })
    .await;

    // Ended as its model is asked, it lets its hand go, takes no prompt and is
    // listed no more.
    assert_eq!(ask("DELETE", "minds/a1").await.0, 409);
    let (status, ended) = worker.ask("POST", "minds/a1/end", &token, &json!({})).await;
    assert_eq!((status, &ended["state"]), (StatusCode::OK, &json!("ended")));
    assert_eq!(ended["hands"], json!([]));
    assert_eq!(phone.hear().await, Err(4003));
    let (status, _) = worker.prompt("a1", json!({"text": "Go on."})).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(names(&ask("GET", "minds").await.1), ["b2"]);
    assert_eq!(ask("POST", "minds/a1/end").await.0, 200);

    // Deleted, by the worker's own token alone, it leaves its name, used up.
    let before = rows(directory.path(), "a1");
    assert!(before["parts"] > 0 && before["files"] == 1, "{before:?}");
    let events = worker.http.get(worker.mind("a1", "/events"));
    let events = events.bearer_auth(TOKEN).send().await.unwrap();
    let refused = worker.ask("DELETE", "minds/a1", &token, &json!({})).await;
    assert_eq!(refused.0, StatusCode::FORBIDDEN);
    assert_eq!(ask("DELETE", "minds/a1").await.0, 200);
    let told = timeout(Duration::from_secs(20), events.text()).await;
    assert!(told.is_ok(), "its event stream ends");
    assert_eq!(kinds(&worker.history("a1").await), ["ended"]);
    let left = BTreeMap::from(["hand", "items"].map(|table| (table.to_owned(), 1)));
    assert_eq!(rows(directory.path(), "a1"), left);
    assert_eq!(ask("PUT", "minds/a1").await.0, 409);
    let mut back = Hand::greet(&worker, "a1", "phone", TOKEN).await;
    assert_eq!(back.hear().await, Err(4003));
    assert_eq!(ask("DELETE", "minds/nobody").await.0, 404);

    // Nor are its images in what the database no longer uses.
    drop(worker);
    let database = database(directory.path(), "a1");
    let folded = database.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
    folded.unwrap();
    let file = std::fs::read(database.path().unwrap()).unwrap();
    let image = encode(&picture(1)[1000..2000]);
    assert!(file.len() > image.len());
    let image = &image.as_bytes()[..100];
    assert!(!file.windows(100).any(|bytes| bytes == image));
}
