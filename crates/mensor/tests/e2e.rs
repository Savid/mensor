//! A mind's host and real hands, joined over a real WebSocket on loopback or
//! in memory. The model is scripted. Commands run in temporary directories.

mod common;

use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use mensor::hand::{Does, Hands};
use mensor::local::Local;
use mensor_hand::{Capabilities, Core, Limits};
use mensor_hand_host::capabilities::{Cloning, Commands, Disk, Files, Spawn, Started};
use mensor_hand_host::{
    Backoff, BoxFuture, Dial, DialError, Ended, Error, Handle, Link, WebSocket, boot, start,
};
use mensor_mind::{
    Block, Content, Item, Latest, MemoryStore, MindRecord, MindSettings, MindTool, ModelReply,
    ModelRequest, Origin, Outcome, Role, Settings, State, Stop, Store, StoreError, Trim, Usage,
};
use mensor_mind_host::{
    Config, Host, HostError, MindStatus, Model, Prompted, Scripted, Token, mind_token,
};
use mensor_protocol::{Hello, NOT_LOCAL, Name, Refusal};
use mensor_store_sqlite::SqliteStore;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep, timeout};

struct Server {
    host: Host,
    model: Arc<Scripted>,
    address: std::net::SocketAddr,
    task: JoinHandle<()>,
    /// The host's store, which it holds until it has stopped.
    store: std::sync::Weak<dyn Store>,
}

impl Server {
    async fn start(config: Config) -> Self {
        Self::over(Arc::new(MemoryStore::new()), config, loopback()).await
    }

    /// A host over `store`, serving on `listener`. A test that restarts a
    /// host on one address gives the second a clone of the first's
    /// listener, so the port stays bound between them and no other test
    /// can be given it.
    async fn over(store: Arc<dyn Store>, config: Config, listener: std::net::TcpListener) -> Self {
        Self::asking(Arc::new(Scripted::new()), store, config, listener).await
    }

    /// A host whose own model is `model`.
    async fn asking(
        model: Arc<Scripted>,
        store: Arc<dyn Store>,
        config: Config,
        listener: std::net::TcpListener,
    ) -> Self {
        let held = Arc::downgrade(&store);
        let host = Host::open(store, model.clone(), config).await.unwrap();
        listener.set_nonblocking(true).unwrap();
        let listener = TcpListener::from_std(listener).unwrap();
        let address = listener.local_addr().unwrap();
        let serving = host.clone();
        let task = tokio::spawn(async move {
            serving
                .serve(listener, std::future::pending())
                .await
                .unwrap();
        });
        Self {
            host,
            model,
            address,
            task,
            store: held,
        }
    }

    fn attach(&self) -> String {
        format!("ws://{}/v1/attach", self.address)
    }

    fn api(&self, path: &str) -> String {
        format!("http://{}/v1{path}", self.address)
    }

    /// Starts a hand with `core`, whose commands run in `dir`.
    fn hand(&self, core: Core, dir: &Path) -> (Handle, JoinHandle<Result<Ended, Error>>) {
        self.hand_with(core, dir, None)
    }

    fn hand_with(
        &self,
        core: Core,
        dir: &Path,
        token: Option<&str>,
    ) -> (Handle, JoinHandle<Result<Ended, Error>>) {
        let dial = WebSocket::new(self.attach()).token(token.map(str::to_owned));
        hand_through(dial, core, dir)
    }

    /// Starts a hand in the host's own process, with no socket between them.
    fn local_hand(&self, core: Core, dir: &Path) -> (Handle, JoinHandle<Result<Ended, Error>>) {
        hand_through(Local::new(self.host.clone()), core, dir)
    }

    /// Starts a hand in the host's own process that can clone itself: its
    /// clones start in this process too, and are made in `clones`.
    fn cloning_hand(&self, mind: &str, hand: &str, dir: &Path, clones: &Path) -> Hands {
        let does = Does::new(
            dir,
            Some(clones.to_owned()),
            &["commands", "files", "clone"],
        );
        let hands = Hands::new(Local::new(self.host.clone()), does);
        hands.start(name(mind), name(hand)).unwrap();
        hands
    }

    async fn prompt(&self, mind: &str, text: &str) {
        let prompted = self
            .host
            .prompt(&name(mind), None, text.into())
            .await
            .unwrap();
        assert_eq!(prompted, Prompted::Accepted);
    }

    async fn status(&self, mind: &str) -> Option<MindStatus> {
        self.host.mind(&name(mind)).await.ok()
    }

    /// Waits until the mind has these hands connected and is idle.
    async fn settled_with(&self, mind: &str, hands: &[&str]) {
        let hands: Vec<Name> = hands.iter().map(|hand| name(hand)).collect();
        eventually(&format!("{mind} has {hands:?} and is idle"), || async {
            self.status(mind)
                .await
                .is_some_and(|status| status.hands == hands && status.state == State::Idle)
        })
        .await;
    }

    /// Waits until the mind's one hand, `a1`, is connected and it is idle.
    async fn settled(&self, mind: &str) {
        self.settled_with(mind, &["a1"]).await;
    }

    fn history(&self, mind: &str) -> Vec<Item> {
        self.host.history(&name(mind), 0).unwrap()
    }

    /// Stops the host, as its process exiting would, and waits until the
    /// address is free again and the host has let go of its store, which
    /// another host may then open.
    async fn stop(mut self) {
        self.task.abort();
        let _ = (&mut self.task).await;
        self.host.stop();
        let store = self.store.clone();
        drop(self);
        eventually("the stopped host lets go of its store", || async {
            store.strong_count() == 0
        })
        .await;
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// A dial that keeps every hello it says.
struct Watched {
    dial: WebSocket,
    hellos: Arc<std::sync::Mutex<Vec<Hello>>>,
}

impl Dial for Watched {
    fn dial(&self, hello: Hello) -> BoxFuture<'_, Result<Box<dyn Link>, DialError>> {
        lock(&self.hellos).push(hello.clone());
        self.dial.dial(hello)
    }
}

fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap()
}

/// A listener on a port of its own on loopback.
fn loopback() -> std::net::TcpListener {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap()
}

fn hand_through(
    dial: impl Dial + 'static,
    core: Core,
    dir: &Path,
) -> (Handle, JoinHandle<Result<Ended, Error>>) {
    let capabilities = Capabilities::new()
        .with(Commands::new(dir))
        .with(Files::new(Disk::new(dir)));
    hand_doing(dial, core, capabilities)
}

/// Starts a hand with these capabilities.
fn hand_doing(
    dial: impl Dial + 'static,
    core: Core,
    capabilities: Capabilities,
) -> (Handle, JoinHandle<Result<Ended, Error>>) {
    let mut config = mensor_hand_host::Config::new(dial, capabilities);
    config.backoff = Backoff {
        min: Duration::from_millis(10),
        max: Duration::from_millis(50),
    };
    config.give_up = Duration::from_millis(500);
    start(core, config)
}

async fn eventually<F, Fut>(what: &str, mut check: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    let deadline = Instant::now() + Duration::from_secs(10);
    while !check().await {
        assert!(Instant::now() < deadline, "timed out waiting until {what}");
        sleep(Duration::from_millis(10)).await;
    }
}

/// How a hand ended, within ten seconds.
async fn ended(task: JoinHandle<Result<Ended, Error>>) -> Result<Ended, Error> {
    timeout(Duration::from_secs(10), task)
        .await
        .expect("the hand did not end")
        .expect("the hand's task failed")
}

/// An HTTP client. One built with TLS in it needs its cryptography chosen,
/// as a host chooses it when it makes its model's client.
fn client() -> reqwest::Client {
    let _ = rustls::crypto::ring::default_provider().install_default();
    reqwest::Client::new()
}

fn name(s: &str) -> Name {
    Name::new(s).unwrap()
}

/// A hand `hand` of the mind `mind`, starting from nothing.
fn fresh(mind: &str, hand: &str) -> Core {
    Core::new(name(mind), name(hand), boot(), Limits::default())
}

fn text(text: &str) -> Block {
    Block::Text { text: text.into() }
}

fn bash(id: &str, command: &str) -> Block {
    Block::ToolUse {
        id: id.into(),
        name: "bash".into(),
        input: json!({"command": command}),
    }
}

fn on(id: &str, hand: &str, command: &str) -> Block {
    Block::ToolUse {
        id: id.into(),
        name: "bash".into(),
        input: json!({"command": command, "hand": hand}),
    }
}

fn own(id: &str, tool: &str, input: Value) -> Block {
    Block::ToolUse {
        id: id.into(),
        name: tool.into(),
        input,
    }
}

/// A reply of these blocks, as a model gives it.
fn reply(content: Vec<Block>) -> ModelReply {
    let tools = content
        .iter()
        .any(|block| matches!(block, Block::ToolUse { .. }));
    ModelReply {
        model: None,
        content,
        stop: if tools { Stop::ToolUse } else { Stop::EndTurn },
        usage: Usage::default(),
    }
}

/// Everything a request tells the model, as one text.
fn told(request: &ModelRequest) -> String {
    let content = request.messages.iter().flat_map(|message| &message.content);
    content
        .map(|content| match content {
            Content::Text(text) | Content::ToolResult { text, .. } => text.clone(),
            Content::ToolUse { input, .. } => input.to_string(),
            Content::Other(value) => value.to_string(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The one directory in `dir`: a clone's copy, `<hand>.<code>`.
fn only_in(dir: &Path) -> std::path::PathBuf {
    let copies: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_dir())
        .collect();
    assert_eq!(copies.len(), 1, "{copies:?}");
    copies.into_iter().next().unwrap()
}

fn outcome<'a>(items: &'a [Item], tool_use: &str) -> &'a Outcome {
    items
        .iter()
        .find_map(|item| match item {
            Item::Outcome {
                tool_use: of,
                outcome,
                ..
            } if of == tool_use => Some(outcome),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no outcome for {tool_use}"))
}

fn stdout(outcome: &Outcome) -> &str {
    match outcome {
        Outcome::Output(output) => output["stdout"].as_str().unwrap(),
        other => panic!("not an output: {other:?}"),
    }
}

fn said(items: &[Item]) -> Vec<&str> {
    items
        .iter()
        .filter_map(|item| match item {
            Item::Step {
                content,
                stop: Stop::EndTurn,
                ..
            } => Some(content),
            _ => None,
        })
        .flatten()
        .filter_map(|block| match block {
            Block::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn a_prompt_runs_a_command_on_the_hand_and_is_answered() {
    let server = Server::start(Config::default()).await;
    server
        .model
        .then(vec![bash(
            "tu_1",
            "echo hello > greeting.txt && cat greeting.txt",
        )])
        .then(vec![text("It says hello.")]);
    let dir = tempfile::tempdir().unwrap();
    let (_hand, _task) = server.hand(fresh("m", "a1"), dir.path());
    server.settled("m").await;

    server
        .prompt("m", "write a greeting and read it back")
        .await;
    server.settled("m").await;

    assert_eq!(
        std::fs::read_to_string(dir.path().join("greeting.txt")).unwrap(),
        "hello\n"
    );
    let history = server.history("m");
    assert_eq!(stdout(outcome(&history, "tu_1")), "hello\n");
    assert_eq!(said(&history), ["It says hello."]);

    // The model was offered the hand's capabilities as tools, and was told
    // what the command printed.
    let requests = server.model.requests();
    let tools: Vec<_> = requests[0]
        .tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect();
    assert_eq!(tools, ["bash", "read", "write", "edit", "list"]);
    // A mind with no model of its own names the host's.
    assert_eq!(requests[0].model.as_deref(), Some("scripted"));
    let told = &requests[1].messages[2];
    assert_eq!(told.role, Role::User);
    assert!(
        matches!(&told.content[0], Content::ToolResult { text, error: false, .. } if text.contains("hello"))
    );

    let minds = server.host.minds().await.unwrap();
    assert_eq!(minds.len(), 1);
    assert_eq!(minds[0].mind.origin, Origin::Root);
}

#[tokio::test]
async fn a_call_in_the_background_wakes_its_mind_at_rest_when_it_returns() {
    let server = Server::start(Config {
        mind: Settings {
            tools: vec![MindTool::Background],
            ..Settings::default()
        },
        ..Config::default()
    })
    .await;
    let watch = "until [ -f go ]; do sleep 0.05; done; echo seen";
    server
        .model
        .then(vec![own(
            "tu_1",
            "background",
            json!({"tool": "bash", "input": {"command": watch}}),
        )])
        .then(vec![text("I will say when it is there.")])
        .then(vec![text("It is there.")]);
    let dir = tempfile::tempdir().unwrap();
    let (_hand, _task) = server.hand(fresh("m", "a1"), dir.path());
    server.settled("m").await;

    server.prompt("m", "tell me when go is there").await;
    server.settled("m").await;
    let status = server.status("m").await.unwrap();
    assert_eq!(status.background.len(), 1);
    assert_eq!(said(&server.history("m")), ["I will say when it is there."]);

    std::fs::write(dir.path().join("go"), "").unwrap();
    eventually("the mind wakes and answers", || async {
        said(&server.history("m")).len() == 2
    })
    .await;
    server.settled("m").await;
    assert!(server.status("m").await.unwrap().background.is_empty());
    let told = told(server.model.requests().last().unwrap());
    assert!(told.contains("(Not from the owner: call 1, bash"), "{told}");
}

#[tokio::test]
async fn two_hands_of_one_mind_run_their_calls_at_once() {
    let server = Server::start(Config::default()).await;
    let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (_a1, _a1_task) = server.hand(fresh("m", "a1"), a.path());
    let (_b2, _b2_task) = server.hand(fresh("m", "b2"), b.path());
    server.settled_with("m", &["a1", "b2"]).await;

    // Each marks in its own hand's directory that it started, and waits for
    // the other hand's mark: two calls run one after the other would never
    // end.
    let wait_for = |other: &Path| {
        let mark = other.join("started");
        format!(
            "touch started; until [ -e '{}' ]; do sleep 0.01; done",
            mark.display()
        )
    };
    server
        .model
        .then(vec![
            on("tu_1", "a1", &wait_for(b.path())),
            on("tu_2", "b2", &wait_for(a.path())),
        ])
        .then(vec![text("Both ran.")]);
    server.prompt("m", "run in both places").await;
    eventually("both ran", || async {
        said(&server.history("m")) == ["Both ran."]
    })
    .await;
}

#[tokio::test]
async fn a_hand_that_dies_mid_call_is_let_go_from_outside_and_the_turn_goes_on() {
    let server = Server::start(Config::default()).await;
    let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (a1, _a1_task) = server.hand(fresh("m", "a1"), a.path());
    let (_b2, _b2_task) = server.hand(fresh("m", "b2"), b.path());
    server.settled_with("m", &["a1", "b2"]).await;

    server.model.then(vec![
        on("tu_1", "a1", "echo started > mark; sleep 60"),
        on("tu_2", "b2", "echo fine"),
    ]);
    server.prompt("m", "both").await;
    eventually("a1's command has started", || async {
        a.path().join("mark").exists()
    })
    .await;
    // a1 dies, and never comes back.
    a1.stop();
    eventually("the mind waits for a1", || async {
        server
            .status("m")
            .await
            .is_some_and(|status| status.waiting == [name("a1")] && status.hands == [name("b2")])
    })
    .await;

    server.model.then(vec![text("a1 is gone; b2 said fine.")]);
    let released = client()
        .post(server.api("/minds/m/release"))
        .json(&json!({"hand": "a1"}))
        .send()
        .await
        .unwrap();
    assert_eq!(released.status(), 200);
    server.settled_with("m", &["b2"]).await;

    let history = server.history("m");
    assert!(matches!(outcome(&history, "tu_1"), Outcome::Unknown(why) if why.contains("released")));
    assert_eq!(stdout(outcome(&history, "tu_2")), "fine\n");
    assert_eq!(said(&history), ["a1 is gone; b2 said fine."]);

    // a1 is refused if it comes back, and its process ends quietly.
    let (_back, refused) = server.hand(fresh("m", "a1"), a.path());
    assert_eq!(ended(refused).await.unwrap(), Ended::Released);
    let unknown = client()
        .post(server.api("/minds/m/release"))
        .json(&json!({"hand": "a1"}))
        .send()
        .await
        .unwrap();
    assert_eq!(unknown.status(), 404);
}

/// Answers a mind whose model forks once from its hand `a1`, and the child
/// that fork makes: the parent writes a note, forks, and says so; the child
/// adds to the note in its copy and says so.
fn forking(request: &ModelRequest) -> ModelReply {
    let told = told(request);
    reply(if told.contains("\"you\"") {
        if told.contains("CHILD-DONE") {
            vec![text("Child done.")]
        } else {
            vec![bash(
                "tu_c",
                "echo child >> note.txt && cat note.txt && echo CHILD-DONE",
            )]
        }
    } else if told.contains("children") {
        vec![text("Forked.")]
    } else if told.contains("exit") {
        vec![own(
            "tu_f",
            "fork",
            json!({"prompts": ["add a line to the note"]}),
        )]
    } else {
        vec![bash("tu_w", "echo parent > note.txt")]
    })
}

#[tokio::test]
async fn a_fork_makes_a_child_that_works_in_a_copy_of_the_hand() {
    let server = Server::start(Config::default()).await;
    for _ in 0..6 {
        server.model.then_with(forking);
    }
    let root = tempfile::tempdir().unwrap();
    let (dir, clones) = (root.path().join("work"), root.path().join("clones"));
    std::fs::create_dir(&dir).unwrap();
    let _a1 = server.cloning_hand("m", "a1", &dir, &clones);
    server.settled("m").await;

    server.prompt("m", "write a note, then fork").await;
    eventually("the child exists and is done", || async {
        let minds = server.host.minds().await.unwrap();
        minds.len() == 2
            && minds
                .iter()
                .all(|status| status.state == State::Idle && status.hands == [name("a1")])
    })
    .await;

    let minds = server.host.minds().await.unwrap();
    let child = minds
        .iter()
        .find(|status| status.mind.name != name("m"))
        .unwrap();
    let child_name = child.mind.name.clone();
    assert!(child_name.as_str().starts_with("m."), "{child_name}");
    let parent = server.history("m");
    let Origin::Fork {
        parent: of,
        inherited,
    } = &child.mind.origin
    else {
        panic!("not a fork: {:?}", child.mind.origin);
    };
    assert_eq!(of, &name("m"));
    let inherited = usize::try_from(*inherited).unwrap();
    assert!(
        matches!(&parent[inherited - 1], Item::Call { capability, .. } if capability == "clone")
    );

    // The parent is told its children and where each works, and carries on.
    let copy = only_in(&clones.join(child_name.as_str()));
    assert_eq!(
        outcome(&parent, "tu_f"),
        &Outcome::Output(json!({"children": [child_name], "dirs": {child_name.as_str(): copy}}))
    );
    assert_eq!(said(&parent), ["Forked."]);

    // The child shares the parent's history up to the clone, then works in
    // its own copy of the hand's directory.
    let history = server.history(child_name.as_str());
    assert_eq!(history[..inherited], parent[..inherited]);
    assert_eq!(
        outcome(&history, "tu_f"),
        &Outcome::Output(json!({"you": child_name, "parent": "m", "dir": copy}))
    );
    assert_eq!(said(&history), ["Child done."]);
    assert_eq!(
        std::fs::read_to_string(dir.join("note.txt")).unwrap(),
        "parent\n"
    );
    assert_eq!(
        std::fs::read_to_string(copy.join("note.txt")).unwrap(),
        "parent\nchild\n"
    );
}

/// Answers a mind whose model clones `local` into itself, runs a command in
/// both, then lets the clone go.
fn cloning_into_itself(request: &ModelRequest) -> ModelReply {
    let told = told(request);
    reply(if told.contains("\"released\"") {
        vec![text("Done with the clone.")]
    } else if told.contains("BOTH") {
        vec![own("tu_r", "release_hand", json!({"hand": "local-2"}))]
    } else if told.contains("local-2") {
        vec![
            on("tu_a", "local", "echo BOTH > where.txt; pwd"),
            on("tu_b", "local-2", "echo BOTH > where.txt; ls; pwd"),
        ]
    } else {
        vec![own("tu_c", "clone_hand", json!({}))]
    })
}

#[tokio::test]
async fn a_clone_joins_its_mind_works_beside_its_original_and_is_let_go() {
    let server = Server::start(Config::default()).await;
    for _ in 0..5 {
        server.model.then_with(cloning_into_itself);
    }
    let root = tempfile::tempdir().unwrap();
    let (dir, clones) = (root.path().join("work"), root.path().join("clones"));
    std::fs::create_dir(&dir).unwrap();
    let _local = server.cloning_hand("main", "local", &dir, &clones);
    server.settled_with("main", &["local"]).await;

    server.prompt("main", "work in two places").await;
    eventually("the turn is over", || async {
        server
            .status("main")
            .await
            .is_some_and(|status| status.state == State::Idle && status.hands == [name("local")])
            && said(&server.history("main")) == ["Done with the clone."]
    })
    .await;

    let history = server.history("main");
    // The clone worked in its own copy of the directory, where the mind was
    // told it would.
    let there = stdout(outcome(&history, "tu_b"));
    let copy = there.strip_prefix("where.txt\n").unwrap().trim_end();
    assert!(copy.contains("main/local-2."), "{there}");
    assert_eq!(
        outcome(&history, "tu_c"),
        &Outcome::Output(json!({"hand": "local-2", "dir": copy}))
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("where.txt")).unwrap(),
        "BOTH\n"
    );
    assert!(
        history
            .iter()
            .any(|item| matches!(item, Item::Released { hand, .. } if *hand == name("local-2")))
    );
    // Let go, the clone is done with its copy.
    eventually("the clone's copy is removed", || async {
        std::fs::read_dir(clones.join("main")).is_ok_and(|mut copies| copies.next().is_none())
    })
    .await;
}

#[tokio::test]
async fn only_a_parent_makes_a_mind_with_a_child_name() {
    let server = Server::start(Config::default()).await;
    let dir = tempfile::tempdir().unwrap();
    // A hand that dials a child its parent has not made yet dials again,
    // starts no mind of that name, and gives up in the end.
    let (_early, waiting) = server.hand(fresh("m.d3342iuj", "a1"), dir.path());
    let error = ended(waiting).await.unwrap_err();
    assert!(
        matches!(error, Error::Refused(Refusal::UnknownMind)),
        "{error}"
    );
    assert!(server.host.minds().await.unwrap().is_empty());

    // A name too long to have children is refused for good.
    let long = "x".repeat(Name::ROOT_MAX_LEN + 1);
    let (_long, refused) = server.hand(fresh(&long, "a1"), dir.path());
    let error = ended(refused).await.unwrap_err();
    assert!(matches!(error, Error::Refused(Refusal::Name)), "{error}");
}

#[tokio::test]
async fn a_dropped_connection_loses_no_result() {
    let server = Server::start(Config::default()).await;
    let held = "echo started > mark; until [ -e go ]; do sleep 0.01; done; echo survived";
    server
        .model
        .then(vec![bash("tu_1", held)])
        .then(vec![text("Done.")]);
    let dir = tempfile::tempdir().unwrap();
    let hellos = Arc::default();
    let dial = Watched {
        dial: WebSocket::new(server.attach()),
        hellos: Arc::clone(&hellos),
    };
    let (hand, _task) = hand_through(dial, fresh("m", "a1"), dir.path());
    server.settled("m").await;
    server.prompt("m", "wait, then speak").await;
    eventually("the command is running", || async {
        dir.path().join("mark").exists()
    })
    .await;

    // The command outlives the connection: the hand dials again saying it
    // still runs, and its result arrives on the next connection.
    hand.redial();
    eventually("the hand dials again with its call running", || async {
        lock(&hellos).iter().any(|hello| hello.running == [1])
    })
    .await;
    std::fs::write(dir.path().join("go"), "").unwrap();
    server.settled("m").await;

    let history = server.history("m");
    assert_eq!(stdout(outcome(&history, "tu_1")), "survived\n");
    assert_eq!(
        history
            .iter()
            .filter(|item| matches!(item, Item::Call { .. }))
            .count(),
        1
    );
    assert_eq!(said(&history), ["Done."]);
}

#[tokio::test]
async fn a_host_that_restarts_carries_every_mind_on() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mensor.sqlite");
    let open = || -> Arc<dyn Store> { Arc::new(SqliteStore::open(&path).unwrap()) };
    restarts_carry_every_mind_on(open, dir.path()).await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
#[ignore = "needs Postgres: make test-postgres"]
async fn a_host_that_restarts_over_postgres_carries_every_mind_on() {
    let dir = tempfile::tempdir().unwrap();
    restarts_carry_every_mind_on(|| postgres("e2e_restart"), dir.path()).await;
}

/// A store over the database `make test-postgres` made for one test.
#[cfg(feature = "postgres")]
fn postgres(database: &str) -> Arc<dyn Store> {
    let server = std::env::var("MENSOR_TEST_POSTGRES")
        .expect("make test-postgres names a Postgres in MENSOR_TEST_POSTGRES");
    let url = format!("{server}/{database}?sslmode=disable");
    Arc::new(mensor_store_postgres::PostgresStore::open(&url).unwrap())
}

/// A host that stops, and one over the same store after it, which carries
/// every mind on from where the first left it.
async fn restarts_carry_every_mind_on(open: impl Fn() -> Arc<dyn Store>, dir: &Path) {
    let listener = loopback();
    let kept = listener.try_clone().unwrap();
    let first = Server::over(open(), Config::default(), listener).await;
    first
        .model
        .then(vec![bash("tu_1", "echo one")])
        .then(vec![text("One.")]);
    let (hand, _task) = first.hand(fresh("m", "a1"), dir);
    first.settled("m").await;
    first.prompt("m", "count").await;
    first.settled("m").await;
    let before = first.history("m");
    first.stop().await;

    // A new host over the same store, on the same address. The hand drops
    // its old connection and finds the new host.
    let second = Server::over(open(), Config::default(), kept).await;
    assert_eq!(second.history("m"), before);
    hand.redial();
    second.settled("m").await;

    second
        .model
        .then(vec![bash("tu_2", "echo two")])
        .then(vec![text("Two.")]);
    second.prompt("m", "count again").await;
    second.settled("m").await;
    let history = second.history("m");
    assert_eq!(history[..before.len()], before[..]);
    assert_eq!(stdout(outcome(&history, "tu_2")), "two\n");
    assert_eq!(said(&history), ["One.", "Two."]);
    // The hand kept its memory, so the mind recorded one boot and sent the
    // second call under the next id.
    assert_eq!(
        history
            .iter()
            .filter(|item| matches!(item, Item::Attached { .. }))
            .count(),
        1
    );
    assert!(
        history
            .iter()
            .any(|item| matches!(item, Item::Call { id: 2, .. }))
    );
}

#[tokio::test]
async fn the_api_prompts_a_mind_and_follows_its_history() {
    let server = Server::start(Config::default()).await;
    server.model.then(vec![text("Hello.")]);
    let dir = tempfile::tempdir().unwrap();
    let (_hand, _task) = server.hand(fresh("m", "a1"), dir.path());
    server.settled("m").await;
    let http = client();
    let prompt = |body: Value| http.post(server.api("/minds/m/prompt")).json(&body).send();

    // A prompt under a key is accepted once, found again, and refused when
    // the key comes back with other words.
    let accepted = prompt(json!({"key": "k1", "text": "hello"})).await.unwrap();
    assert_eq!(accepted.status(), 202);
    assert_eq!(
        accepted.json::<Value>().await.unwrap(),
        json!({"status": "accepted"})
    );
    let again = prompt(json!({"key": "k1", "text": "hello"})).await.unwrap();
    assert_eq!(again.status(), 200);
    assert_eq!(
        again.json::<Value>().await.unwrap(),
        json!({"status": "existing"})
    );
    let conflict = prompt(json!({"key": "k1", "text": "goodbye"}))
        .await
        .unwrap();
    assert_eq!(conflict.status(), 409);
    assert_eq!(
        conflict.headers()["content-type"],
        "application/problem+json"
    );
    server.settled("m").await;

    let minds: Value = http
        .get(server.api("/minds"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        minds,
        json!([{"name": "m", "origin": "root", "state": "idle", "hands": ["a1"],
                "waiting": [], "watching": [], "background": [], "held": 0, "length": 3}])
    );

    let history: Value = http
        .get(server.api("/minds/m/history?after=1"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(history["next"], json!(3));
    assert_eq!(
        history["items"][0],
        json!({"type": "prompt", "key": "k1", "text": "hello"})
    );
    assert_eq!(history["items"][1]["type"], json!("step"));

    // The event stream replays from a cursor: the id of each event is the
    // index of its item.
    let mut events = http
        .get(server.api("/minds/m/events?after=1"))
        .send()
        .await
        .unwrap();
    assert_eq!(events.headers()["content-type"], "text/event-stream");
    let mut stream = String::new();
    while !stream.contains("id: 2\n") {
        let chunk = timeout(Duration::from_secs(5), events.chunk())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        stream.push_str(std::str::from_utf8(&chunk).unwrap());
    }
    assert!(
        stream.contains("id: 1\n") && stream.contains(r#""type":"prompt""#),
        "{stream}"
    );

    // A reply is told as the model writes it, before the step that holds
    // it is stored.
    server.model.then(vec![text("And again.")]);
    server.prompt("m", "once more").await;
    while !stream.contains("id: 4\n") {
        let chunk = timeout(Duration::from_secs(5), events.chunk())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        stream.push_str(std::str::from_utf8(&chunk).unwrap());
    }
    let at = |event: &str| stream.find(event).unwrap_or_else(|| panic!("{stream}"));
    let writing = at("event: writing\ndata: {\"at\":0,\"text\":\"And again.\"}\n");
    assert!(
        at("id: 3\n") < writing && writing < at("id: 4\n"),
        "{stream}"
    );

    let missing = http.get(server.api("/minds/nobody")).send().await.unwrap();
    assert_eq!(missing.status(), 404);
    assert!(matches!(
        server.host.mind(&name("nobody")).await,
        Err(HostError::Missing(_))
    ));
}

#[tokio::test]
async fn a_host_with_a_token_serves_only_those_who_hold_it() {
    let config = Config {
        token: Token::new("secret"),
        ..Config::default()
    };
    let server = Server::start(config).await;
    let dir = tempfile::tempdir().unwrap();
    let http = client();

    let without = http.get(server.api("/minds")).send().await.unwrap();
    assert_eq!(without.status(), 401);
    let with = http
        .get(server.api("/minds"))
        .bearer_auth("secret")
        .send()
        .await
        .unwrap();
    assert_eq!(with.status(), 200);

    let (_stranger, refused) = server.hand_with(fresh("x", "a1"), dir.path(), Some("wrong"));
    let error = ended(refused).await.unwrap_err();
    assert!(matches!(error, Error::Unauthorized), "{error}");
    assert!(server.host.minds().await.unwrap().is_empty());

    let (_hand, _task) = server.hand_with(fresh("m", "a1"), dir.path(), Some("secret"));
    server.settled("m").await;
}

/// The names of the minds `GET /v1/minds` lists to a request with `token`.
async fn listed(server: &Server, token: &str) -> Vec<Value> {
    let minds: Vec<Value> = client()
        .get(server.api("/minds"))
        .bearer_auth(token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    minds.into_iter().map(|mind| mind["name"].clone()).collect()
}

/// The token of a host [`guarded`] starts.
fn host_token() -> Token {
    Token::new("fake-host-token").unwrap()
}

/// A host whose token is `fake-host-token`.
async fn guarded() -> Server {
    let config = Config {
        token: Some(host_token()),
        ..Config::default()
    };
    Server::start(config).await
}

#[tokio::test]
async fn a_minds_token_reaches_only_it_and_its_children() {
    let server = guarded().await;
    let dir = tempfile::tempdir().unwrap();
    let token = mind_token(&host_token(), &name("m")).unwrap();
    let (_n, _task) = server.hand_with(fresh("n", "a1"), dir.path(), Some("fake-host-token"));
    server.settled("n").await;
    let (_m, _task) = server.hand_with(fresh("m", "a1"), dir.path(), Some(&token));
    server.settled("m").await;

    // A hand with it joins no other mind, and starts none.
    for mind in ["n", "o"] {
        let (_hand, refused) = server.hand_with(fresh(mind, "b2"), dir.path(), Some(&token));
        let error = ended(refused).await.unwrap_err();
        assert!(
            matches!(error, Error::Refused(Refusal::Forbidden)),
            "{error}"
        );
    }
    assert!(server.status("o").await.is_none());
    assert_eq!(server.status("n").await.unwrap().hands, [name("a1")]);

    // A client with it sees that mind alone.
    assert_eq!(listed(&server, &token).await, [json!("m")]);
    assert_eq!(
        listed(&server, "fake-host-token").await,
        [json!("m"), json!("n")]
    );
    let http = client();
    let asked = |method: reqwest::Method, path: &str| {
        http.request(method, server.api(path))
            .bearer_auth(&token)
            .json(&json!({"text": "hello", "hand": "a1"}))
    };
    for (method, path) in [
        (reqwest::Method::GET, "/minds/n"),
        (reqwest::Method::POST, "/minds/n/prompt"),
        (reqwest::Method::POST, "/minds/n/interrupt"),
        (reqwest::Method::POST, "/minds/n/release"),
        (reqwest::Method::GET, "/minds/n/history"),
        (reqwest::Method::GET, "/minds/n/events"),
        (reqwest::Method::GET, "/minds/n/media/0/0"),
        (reqwest::Method::GET, "/minds/n.d3342iuj"),
    ] {
        let status = asked(method.clone(), path).send().await.unwrap().status();
        assert_eq!(status, 403, "{method} {path}");
    }
    assert_eq!(server.status("n").await.unwrap().hands, [name("a1")]);
    let own = asked(reqwest::Method::GET, "/minds/m")
        .send()
        .await
        .unwrap();
    assert_eq!(own.status(), 200);
    let child = asked(reqwest::Method::GET, "/minds/m.d3342iuj")
        .send()
        .await
        .unwrap();
    assert_eq!(child.status(), 404, "a child it would reach, not made yet");
}

#[tokio::test]
async fn a_fork_child_joins_with_its_parents_token() {
    let server = guarded().await;
    for _ in 0..6 {
        server.model.then_with(forking);
    }
    let root = tempfile::tempdir().unwrap();
    let (dir, clones) = (root.path().join("work"), root.path().join("clones"));
    std::fs::create_dir(&dir).unwrap();
    let token = mind_token(&host_token(), &name("m")).unwrap();
    let dial = WebSocket::new(server.attach()).token(Some(token));
    let does = Does::new(&dir, Some(clones), &["commands", "files", "clone"]);
    let hands = Hands::new(dial, does);
    hands.start(name("m"), name("a1")).unwrap();
    server.settled("m").await;

    server.prompt("m", "write a note, then fork").await;
    eventually(
        "the child's hand has joined it, and both are done",
        || async {
            let minds = server.host.minds().await.unwrap();
            minds.len() == 2
                && minds
                    .iter()
                    .all(|status| status.state == State::Idle && status.hands == [name("a1")])
        },
    )
    .await;
    hands.stop();
}

/// Starts the binary `mensor-hand` as `a1` of `m` on `server`, with its
/// token, working in `dir`.
fn hand_binary(server: &Server, dir: &Path) -> common::Running {
    common::spawn(
        env!("CARGO_BIN_EXE_mensor-hand"),
        &[
            "--url",
            &server.attach(),
            "--mind",
            "m",
            "--hand",
            "a1",
            "--dir",
            dir.to_str().unwrap(),
        ],
        &[("MENSOR_TOKEN", "fake-host-token")],
    )
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_command_cannot_read_the_token_of_the_hand_that_runs_it() {
    common::not_root();
    let server = guarded().await;
    server
        .model
        .then(vec![bash("tu_1", common::PROBE)])
        .then(vec![text("Done.")]);
    let dir = tempfile::tempdir().unwrap();
    let hand = hand_binary(&server, dir.path());
    server.settled("m").await;

    server.prompt("m", "look at your parent").await;
    server.settled("m").await;
    let history = server.history("m");
    let shown = format!("{:?}", outcome(&history, "tu_1"));
    assert!(
        shown.contains(&format!("parent={}", hand.0.id())),
        "{shown}"
    );
    assert!(shown.contains("Permission denied"), "{shown}");
    assert!(!format!("{history:?}").contains("fake-host-token"));
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn what_a_command_leaves_running_ends_with_the_hand_a_signal_stops() {
    let server = guarded().await;
    server
        .model
        .then(vec![bash("tu_1", common::LEAVES)])
        .then(vec![text("Done.")]);
    let dir = tempfile::tempdir().unwrap();
    let mut hand = hand_binary(&server, dir.path());
    server.settled("m").await;

    server.prompt("m", "leave something running").await;
    server.settled("m").await;
    let leftover = common::leftover(stdout(outcome(&server.history("m"), "tu_1")));
    assert!(!common::gone(leftover), "{leftover} ended with its call");

    assert!(hand.terminate().success());
    common::ends(leftover);
}

/// The status line a WebSocket upgrade to `server` is answered with, asked
/// with these `Host` and `Origin` headers.
async fn upgraded(server: &Server, host: &str, origin: Option<&str>) -> String {
    let mut stream = TcpStream::connect(server.address).await.unwrap();
    let origin = origin.map(|origin| format!("Origin: {origin}\r\n"));
    let request = format!(
        "GET /v1/attach HTTP/1.1\r\nHost: {host}\r\n{}Connection: Upgrade\r\nUpgrade: websocket\r\n\
         Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n",
        origin.unwrap_or_default()
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut answer = vec![0; 64];
    let read = stream.read(&mut answer).await.unwrap();
    let answer = String::from_utf8_lossy(&answer[..read]).into_owned();
    answer.lines().next().unwrap_or_default().to_owned()
}

#[tokio::test]
async fn a_host_without_a_token_serves_only_its_own_machine() {
    let server = Server::start(Config::default()).await;
    let here = format!("localhost:{}", server.address.port());
    let http = client();
    let asked = |host: &str, origin: Option<&str>| {
        let mut request = http.get(server.api("/minds")).header("host", host);
        if let Some(origin) = origin {
            request = request.header("origin", origin);
        }
        request.send()
    };

    assert_eq!(asked(&here, None).await.unwrap().status(), 200);
    let from_here = Some("http://localhost:3000");
    assert_eq!(asked(&here, from_here).await.unwrap().status(), 200);
    let elsewhere = asked("mensor.evil.example", None).await.unwrap();
    assert_eq!(elsewhere.status(), 403);
    let problem: Value = elsewhere.json().await.unwrap();
    let detail = problem["detail"].as_str().unwrap();
    assert!(detail.contains("its own machine"), "{detail}");
    let from_a_page = Some("https://evil.example");
    assert_eq!(asked(&here, from_a_page).await.unwrap().status(), 403);

    // A hand's dial is held to the same, before it can say hello.
    assert!(upgraded(&server, &here, None).await.contains(" 101 "));
    assert!(
        upgraded(&server, "mensor.evil.example", None)
            .await
            .contains(" 403 ")
    );
    assert!(
        upgraded(&server, &here, from_a_page)
            .await
            .contains(" 403 ")
    );
    assert!(server.host.minds().await.unwrap().is_empty());
}

/// The address of something that answers every request 403, with `body`.
async fn forbidding(body: String) -> std::net::SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut asked = vec![0; 1024];
            let _ = stream.read(&mut asked).await;
            let answer = format!(
                "HTTP/1.1 403 Forbidden\r\ncontent-length: {}\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(answer.as_bytes()).await;
        }
    });
    address
}

#[tokio::test]
async fn a_hand_turned_away_by_a_host_that_serves_only_its_machine_says_why() {
    let dir = tempfile::tempdir().unwrap();
    let dialled = async |body: String| {
        let address = forbidding(body).await;
        let dial = WebSocket::new(format!("ws://{address}/v1/attach"));
        let (_hand, task) = hand_through(dial, fresh("m", "a1"), dir.path());
        ended(task).await.unwrap_err()
    };

    let host = json!({"status": 403, "detail": NOT_LOCAL}).to_string();
    let error = dialled(host).await;
    assert!(matches!(error, Error::NotLocal), "{error}");

    // Anything else that answers 403, such as a proxy, is told as it said.
    let error = dialled(r#"{"status":403,"detail":"blocked by policy"}"#.into()).await;
    assert!(
        matches!(&error, Error::Forbidden(said) if said.contains("blocked by policy")),
        "{error}"
    );
    let error = dialled("<html>Forbidden</html>".into()).await;
    assert!(
        matches!(&error, Error::Forbidden(said) if said == "<html>Forbidden</html>"),
        "{error}"
    );
}

#[tokio::test]
async fn a_hand_in_the_same_process_and_one_across_a_socket_serve_one_mind() {
    let server = Server::start(Config::default()).await;
    let dir = tempfile::tempdir().unwrap();
    let (_local, _local_task) = server.local_hand(fresh("main", "local"), dir.path());
    let (_remote, _remote_task) = server.hand(fresh("main", "remote"), dir.path());
    server.settled_with("main", &["local", "remote"]).await;

    server
        .model
        .then(vec![
            on("tu_1", "local", "echo 1"),
            on("tu_2", "remote", "echo 2"),
        ])
        .then(vec![text("1 and 2.")]);
    server.prompt("main", "run both").await;
    server.settled_with("main", &["local", "remote"]).await;
    let history = server.history("main");
    assert_eq!(stdout(outcome(&history, "tu_1")), "1\n");
    assert_eq!(stdout(outcome(&history, "tu_2")), "2\n");
    assert_eq!(said(&history), ["1 and 2."]);
}

#[tokio::test]
async fn a_newer_connection_for_a_hand_takes_the_older_ones_place() {
    let server = Server::start(Config::default()).await;
    let dir = tempfile::tempdir().unwrap();
    let (_first, replaced) = server.local_hand(fresh("main", "local"), dir.path());
    server.settled_with("main", &["local"]).await;

    let (_usurper, _usurper_task) = server.local_hand(fresh("main", "local"), dir.path());
    let error = ended(replaced).await.unwrap_err();
    assert!(
        matches!(error, Error::Refused(Refusal::Replaced)),
        "{error}"
    );
}

#[tokio::test]
async fn an_interrupt_kills_the_command_a_hand_runs_and_ends_the_turn() {
    let server = Server::start(Config::default()).await;
    let dir = tempfile::tempdir().unwrap();
    let (_hand, _task) = server.hand(fresh("m", "a1"), dir.path());
    server.settled("m").await;

    server.model.then(vec![bash(
        "tu_1",
        "echo started > mark; sleep 60; echo finished > end",
    )]);
    server.prompt("m", "Wait a minute.").await;
    eventually("the command has started", || async {
        dir.path().join("mark").exists()
    })
    .await;

    let interrupted = client()
        .post(server.api("/minds/m/interrupt"))
        .send()
        .await
        .unwrap();
    assert_eq!(interrupted.status(), 200);
    server.settled("m").await;

    let items = server.history("m");
    assert_eq!(outcome(&items, "tu_1"), &Outcome::Error("cancelled".into()));
    assert!(items.contains(&Item::Paused {
        reason: "interrupted".into()
    }));
    assert!(!dir.path().join("end").exists());
    // The cancelled call was not handed to the model: the turn is over.
    assert_eq!(server.model.requests().len(), 1);

    server.model.then(vec![text("Stopped.")]);
    server.prompt("m", "Never mind.").await;
    server.settled("m").await;
    assert_eq!(said(&server.history("m")), ["Stopped."]);
    let requests = server.model.requests();
    assert!(matches!(
        &requests[1].messages[2].content[0],
        Content::ToolResult { text, error: true, .. } if text == "cancelled"
    ));
}

/// A host over a database file whose minds rest soon, and sum up early.
async fn restful(path: &Path) -> Server {
    let config = Config {
        rest_after: Duration::from_millis(50),
        mind: Settings {
            compact_at: Some(100),
            ..Settings::default()
        },
        ..Config::default()
    };
    let store = Arc::new(SqliteStore::open(path).unwrap());
    Server::over(store, config, loopback()).await
}

/// Stops a hand, and waits until its mind has left the host's memory.
async fn rested(server: &Server, hand: &Handle) {
    hand.stop();
    eventually("the mind rests", || async {
        server.host.awake().await == 0
    })
    .await;
}

#[tokio::test]
async fn a_mind_with_nothing_to_do_rests_in_the_store_and_wakes_when_needed() {
    let dir = tempfile::tempdir().unwrap();
    let server = restful(&dir.path().join("mensor.sqlite")).await;
    let m = name("m");
    let (hand, _task) = server.hand(fresh("m", "a1"), dir.path());
    server.settled("m").await;
    server.model.then_with(|_| ModelReply {
        model: None,
        content: vec![text("hi")],
        stop: Stop::EndTurn,
        usage: Usage {
            input: 95,
            output: 5,
            ..Usage::default()
        },
    });
    let keyed = |text: &str| server.host.prompt(&m, Some("k1".into()), text.into());
    assert_eq!(keyed("hello").await.unwrap(), Prompted::Accepted);
    server.settled("m").await;

    // A mind whose hand is connected stays awake, however long it idles.
    sleep(Duration::from_millis(200)).await;
    assert_eq!(server.host.awake().await, 1);

    // One with no hand, no follower and no model asked leaves memory. What
    // it is doing is then read from the store, and wakes nothing.
    rested(&server, &hand).await;
    let status = server.host.mind(&m).await.unwrap();
    assert_eq!(
        (status.state, status.hands.len(), status.length),
        (State::Idle, 0, 3)
    );
    assert_eq!(server.host.minds().await.unwrap().len(), 1);
    assert_eq!(server.history("m").len(), 3);
    assert_eq!(server.host.awake().await, 0);

    // A prompt wakes it for as long as it takes to store. With no hand the
    // mind asks nobody, and rests again mid-turn, waiting for its hand.
    server.prompt("m", "What is the capital of France?").await;
    eventually("the mind rests again", || async {
        server.host.awake().await == 0
    })
    .await;
    let status = server.host.mind(&m).await.unwrap();
    assert_eq!(
        (status.state, status.waiting, status.length),
        (State::Waiting, vec![name("a1")], 4)
    );
    assert_eq!(server.model.requests().len(), 1);

    // A hand wakes it, and the turn carries on: here by summing up.
    server
        .model
        .then(vec![text("We greeted each other.")])
        .then(vec![text("Paris.")]);
    let (hand, _task) = server.hand(fresh("m", "a1"), dir.path());
    server.settled("m").await;
    assert_eq!(said(&server.history("m")), ["hi", "Paris."]);

    // Woken again, the mind is given only the end of its history: from
    // the summary. A key from before it is found in the store.
    rested(&server, &hand).await;
    assert_eq!(keyed("hello").await.unwrap(), Prompted::Existing);
    assert!(matches!(
        keyed("goodbye").await,
        Err(HostError::Conflict(_))
    ));
    server.model.then(vec![text("Lyon is not.")]);
    let (_hand, _task) = server.hand(fresh("m", "a1"), dir.path());
    server.settled("m").await;
    server.prompt("m", "And Lyon?").await;
    server.settled("m").await;
    let requests = server.model.requests();
    let asked = &requests.last().unwrap().messages;
    assert_eq!(asked.len(), 3);
    assert!(matches!(
        &asked[0].content[0],
        Content::Text(summary) if summary.contains("We greeted each other.")
    ));
    assert_eq!(said(&server.history("m")), ["hi", "Paris.", "Lyon is not."]);
}

#[tokio::test]
async fn a_mind_that_is_followed_stays_awake() {
    let dir = tempfile::tempdir().unwrap();
    let server = restful(&dir.path().join("mensor.sqlite")).await;
    let (hand, _task) = server.hand(fresh("m", "a1"), dir.path());
    server.settled("m").await;
    let events = client()
        .get(server.api("/minds/m/events"))
        .send()
        .await
        .unwrap();
    hand.stop();
    sleep(Duration::from_millis(200)).await;
    assert_eq!(server.host.awake().await, 1);

    drop(events);
    // A stream that is dropped is noticed when the host next writes to it.
    server.prompt("m", "anyone?").await;
    eventually("the mind rests", || async {
        server.host.awake().await == 0
    })
    .await;
}

#[tokio::test]
async fn a_long_history_is_read_a_page_at_a_time() {
    let store = Arc::new(MemoryStore::new());
    let prompts: Vec<Item> = (0..1200)
        .map(|index| Item::Prompt {
            key: None,
            text: format!("prompt {index}"),
            from: None,
        })
        .collect();
    store
        .create(&MindRecord::root(name("m")), &prompts)
        .unwrap();
    let server = Server::over(store, Config::default(), loopback()).await;
    let http = client();

    // One answer holds a page, and says where the next begins.
    let mut next = 0;
    let mut read = 0;
    loop {
        let history: Value = http
            .get(server.api(&format!("/minds/m/history?after={next}")))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let items = history["items"].as_array().unwrap().len();
        assert!(items <= 512);
        if items == 0 {
            break;
        }
        read += items;
        next = history["next"].as_u64().unwrap();
    }
    assert_eq!((read, next), (1200, 1200));

    // The events of a history carry on through every page of it.
    let mut events = http
        .get(server.api("/minds/m/events?after=5"))
        .send()
        .await
        .unwrap();
    let mut stream = String::new();
    while !stream.contains("id: 1199\n") {
        let chunk = timeout(Duration::from_secs(5), events.chunk())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        stream.push_str(std::str::from_utf8(&chunk).unwrap());
    }
    assert_eq!(stream.matches("\nid: ").count() + 1, 1195, "the events");
    assert!(stream.starts_with("id: 5\n"));
}

/// The name a fork's outcome gives its first child, in what a model is told.
fn first_child(told: &str) -> String {
    let at = told.find("\"children\":[\"").expect("no fork was told") + "\"children\":[\"".len();
    told[at..].split('"').next().unwrap().to_owned()
}

/// Answers a parent that forks one child, waits for it, tells it more and
/// waits again, and the child that does each thing it is told in its copy.
fn talking(request: &ModelRequest) -> ModelReply {
    let told = told(request);
    reply(if told.contains("\"you\"") {
        if told.contains("now write B") {
            if told.contains("WROTE-B") {
                vec![text("B-DONE")]
            } else {
                vec![bash("tu_cb", "echo B > b.txt && printf 'WR%s' OTE-B")]
            }
        } else if told.contains("WROTE-A") {
            vec![text("A-DONE")]
        } else {
            vec![bash("tu_ca", "echo A > a.txt && printf 'WR%s' OTE-A")]
        }
    } else if told.contains("B-DONE") {
        vec![text("All done.")]
    } else if told.contains("A-DONE") {
        let child = first_child(&told);
        vec![
            own(
                "tu_t",
                "tell",
                json!({"mind": child, "text": "now write B"}),
            ),
            own("tu_w2", "wait", json!({})),
        ]
    } else if told.contains("\"children\"") {
        vec![own("tu_w1", "wait", json!({}))]
    } else {
        vec![own("tu_f", "fork", json!({"prompts": ["write A"]}))]
    })
}

#[tokio::test]
async fn a_parent_waits_for_its_child_and_tells_it_more() {
    let server = Server::start(Config::default()).await;
    for _ in 0..8 {
        server.model.then_with(talking);
    }
    let root = tempfile::tempdir().unwrap();
    let (dir, clones) = (root.path().join("work"), root.path().join("clones"));
    std::fs::create_dir(&dir).unwrap();
    let _hands = server.cloning_hand("m", "a1", &dir, &clones);
    server.settled("m").await;

    server.prompt("m", "split the work").await;
    eventually("the parent is done", || async {
        said(&server.history("m")) == ["All done."]
    })
    .await;

    let parent = server.history("m");
    let child = Name::new(first_child(
        &serde_json::to_string(&parent).unwrap().replace(' ', ""),
    ))
    .unwrap();
    assert_eq!(
        outcome(&parent, "tu_w1"),
        &Outcome::Output(json!({child.as_str(): {"said": "A-DONE"}}))
    );
    assert_eq!(
        outcome(&parent, "tu_t"),
        &Outcome::Output(json!({"told": child}))
    );
    assert_eq!(
        outcome(&parent, "tu_w2"),
        &Outcome::Output(json!({child.as_str(): {"said": "B-DONE"}}))
    );
    let history = server.history(child.as_str());
    assert!(history.iter().any(|item| matches!(
        item,
        Item::Prompt { text, from: Some(from), .. } if text == "now write B" && *from == name("m")
    )));
    let copy = only_in(&clones.join(child.as_str()));
    assert!(copy.join("a.txt").exists() && copy.join("b.txt").exists());
    assert!(!dir.join("a.txt").exists());
}

/// Starts no hand for a clone, as a machine that went away would.
struct Unstarted;

struct Nothing;

impl Started for Nothing {
    fn stop(self: Box<Self>) -> BoxFuture<'static, bool> {
        Box::pin(async { true })
    }
}

impl Spawn for Unstarted {
    fn spawn(
        &self,
        _: Name,
        _: Name,
        _: std::path::PathBuf,
    ) -> BoxFuture<'_, Result<Box<dyn Started>, String>> {
        Box::pin(async { Ok(Box::new(Nothing) as Box<dyn Started>) })
    }

    fn keep(&self, _: &Path) -> bool {
        false
    }
}

/// Answers a parent that forks two children and, told to, waits a
/// second for them; and its first child, which runs a long command.
fn waiting_a_second(request: &ModelRequest) -> ModelReply {
    let told = told(request);
    reply(if told.contains("\"you\"") {
        vec![bash("tu_s", "sleep 30")]
    } else if told.contains("\"working\"") {
        vec![text("Moved on.")]
    } else if told.contains("wait now") {
        vec![own("tu_w", "wait", json!({"seconds": 1}))]
    } else if told.contains("\"children\"") {
        vec![text("Forked.")]
    } else {
        vec![own("tu_f", "fork", json!({"prompts": ["sleep", "rest"]}))]
    })
}

#[tokio::test]
async fn a_wait_that_runs_out_of_time_wakes_its_parent_and_says_what_each_child_is_doing() {
    let server = Server::start(Config {
        rest_after: Duration::from_millis(50),
        ..Config::default()
    })
    .await;
    for _ in 0..5 {
        server.model.then_with(waiting_a_second);
    }
    let root = tempfile::tempdir().unwrap();
    let (dir, clones) = (root.path().join("work"), root.path().join("clones"));
    std::fs::create_dir(&dir).unwrap();
    let capabilities = Capabilities::new()
        .with(Commands::new(&dir))
        .with(Cloning::new(&dir, &clones, Arc::new(Unstarted)));
    let dial = WebSocket::new(server.attach());
    let (_hand, _task) = hand_doing(dial, fresh("m", "a1"), capabilities);
    server.settled("m").await;
    server.prompt("m", "split the work").await;
    server.settled("m").await;
    let parent = server.history("m");
    let Outcome::Output(forked) = outcome(&parent, "tu_f") else {
        panic!("the fork did not run");
    };
    let children: Vec<Name> = serde_json::from_value(forked["children"].clone()).unwrap();

    // The first child's hand starts by hand, and runs its long command. The
    // second's never starts.
    let (_child, _child_task) = server.hand(fresh(children[0].as_str(), "a1"), root.path());
    eventually("the first child runs its command", || async {
        server
            .status(children[0].as_str())
            .await
            .is_some_and(|status| status.state == State::Working && status.hands == [name("a1")])
    })
    .await;

    // The parent waits, lets its hand go, and rests: its wait running out
    // of time wakes it.
    server.prompt("m", "wait now").await;
    eventually("the parent waits", || async {
        server
            .status("m")
            .await
            .is_some_and(|status| !status.watching.is_empty())
    })
    .await;
    server.host.release(&name("m"), name("a1")).await.unwrap();
    eventually("the parent rests", || async {
        server.host.awake().await == 1
    })
    .await;
    let resting = server.status("m").await.unwrap();
    assert_eq!(
        (resting.state, resting.watching, resting.hands.len()),
        (State::Working, children.clone(), 0),
        "the parent rests mid-wait"
    );
    assert!(
        !server
            .history("m")
            .iter()
            .any(|item| matches!(item, Item::Outcome { tool_use, .. } if tool_use == "tu_w"))
    );
    eventually("the parent moves on", || async {
        said(&server.history("m")) == ["Forked.", "Moved on."]
    })
    .await;
    assert_eq!(
        outcome(&server.history("m"), "tu_w"),
        &Outcome::Output(json!({
            children[0].as_str(): "working",
            children[1].as_str(): {"hands_away": ["a1"]},
        }))
    );

    // The first child rests once the wait is over: the parent, at rest
    // again, is not woken for it.
    eventually("the parent rests again", || async {
        server.host.awake().await == 1
    })
    .await;
    server.host.interrupt(&children[0]).await.unwrap();
    eventually("the first child rests", || async {
        server
            .status(children[0].as_str())
            .await
            .is_some_and(|status| status.state == State::Idle)
    })
    .await;
    stays_at_rest(&server, Duration::from_millis(300)).await;
}

/// Shows that no mind but one wakes for `quiet`: the one awake now.
async fn stays_at_rest(server: &Server, quiet: Duration) {
    let until = Instant::now() + quiet;
    while Instant::now() < until {
        assert_eq!(server.host.awake().await, 1, "a resting mind was woken");
        sleep(Duration::from_millis(5)).await;
    }
}

/// Answers a parent that forks a child, waits a second for it, then
/// tells it to work on and waits again; and the child, which answers at
/// once, then works on until the file `gate` exists.
fn waiting_twice(gate: &Path) -> impl FnOnce(&ModelRequest) -> ModelReply + Send + 'static {
    let held = format!("until [ -e '{}' ]; do sleep 0.01; done", gate.display());
    move |request| {
        let told = told(request);
        reply(if told.contains("\"you\"") {
            if told.contains("exit") {
                vec![text("Worked.")]
            } else if told.contains("work on") {
                vec![bash("tu_s", &held)]
            } else {
                vec![text("Done.")]
            }
        } else if told.contains("Worked.") {
            vec![text("All done.")]
        } else if told.contains("Done.") {
            let child = first_child(&told);
            vec![
                own("tu_t", "tell", json!({"mind": child, "text": "work on"})),
                own("tu_w2", "wait", json!({})),
            ]
        } else if told.contains("\"children\"") {
            vec![own("tu_w1", "wait", json!({"seconds": 1}))]
        } else {
            vec![own("tu_f", "fork", json!({"prompts": ["answer"]}))]
        })
    }
}

#[tokio::test]
async fn a_wait_that_ends_early_stops_its_timer() {
    let server = Server::start(Config {
        rest_after: Duration::from_millis(50),
        ..Config::default()
    })
    .await;
    let root = tempfile::tempdir().unwrap();
    let gate = root.path().join("go");
    for _ in 0..7 {
        server.model.then_with(waiting_twice(&gate));
    }
    let (dir, clones) = (root.path().join("work"), root.path().join("clones"));
    std::fs::create_dir(&dir).unwrap();
    let _hands = server.cloning_hand("m", "a1", &dir, &clones);
    server.settled("m").await;
    let prompted = Instant::now();
    server.prompt("m", "go").await;

    // The child answers within the first wait's second, so that wait
    // ends early. The parent waits again, lets its hand go, and rests.
    eventually("the parent waits again", || async {
        let history = server.history("m");
        history
            .iter()
            .any(|item| matches!(item, Item::Outcome { tool_use, .. } if tool_use == "tu_t"))
            && server
                .status("m")
                .await
                .is_some_and(|status| !status.watching.is_empty())
    })
    .await;
    server.host.release(&name("m"), name("a1")).await.unwrap();
    eventually("the parent rests", || async {
        server.host.awake().await == 1
    })
    .await;

    // The first wait's second passes, and nothing wakes the parent.
    let passed = prompted + Duration::from_millis(1500);
    stays_at_rest(&server, passed.saturating_duration_since(Instant::now())).await;
    let parent = server.status("m").await.unwrap();
    assert_eq!((parent.state, parent.watching.len()), (State::Working, 1));

    std::fs::write(&gate, "").unwrap();
    eventually("the parent hears from the child", || async {
        said(&server.history("m")) == ["All done."]
    })
    .await;
}

#[tokio::test]
async fn clones_start_again_with_their_hands_and_are_let_go_with_their_copies() {
    let server = Server::start(Config::default()).await;
    server
        .model
        .then(vec![own("tu_c", "clone_hand", json!({}))])
        .then(vec![text("Cloned.")]);
    let root = tempfile::tempdir().unwrap();
    let (dir, clones) = (root.path().join("work"), root.path().join("clones"));
    std::fs::create_dir(&dir).unwrap();
    let hands = server.cloning_hand("main", "local", &dir, &clones);
    server.settled_with("main", &["local"]).await;
    server.prompt("main", "clone yourself").await;
    server.settled_with("main", &["local", "local-2"]).await;

    // Stopped, the hands end and the clone's copy is kept.
    hands.stop();
    hands.ended().await.unwrap();
    server.settled_with("main", &[]).await;
    let copy = only_in(&clones.join("main"));

    // Started again, the clone starts with its original.
    let again = server.cloning_hand("main", "local", &dir, &clones);
    server.settled_with("main", &["local", "local-2"]).await;
    assert_eq!(only_in(&clones.join("main")), copy);

    server
        .host
        .release(&name("main"), name("local-2"))
        .await
        .unwrap();
    eventually("the clone's copy is removed", || async { !copy.exists() }).await;
    server.settled_with("main", &["local"]).await;

    // The original let go, the hands have all ended.
    server
        .host
        .release(&name("main"), name("local"))
        .await
        .unwrap();
    timeout(Duration::from_secs(10), again.ended())
        .await
        .expect("the hands did not end")
        .unwrap();
    assert!(dir.exists(), "the original's directory is never removed");
}

/// A store that, once it first makes a child, fails every append to `m`
/// until it is mended, as for a host that stopped between the two.
#[derive(Default)]
struct StopsAfterFork {
    inner: MemoryStore,
    broken: std::sync::atomic::AtomicBool,
    fired: std::sync::atomic::AtomicBool,
}

impl StopsAfterFork {
    fn mend(&self) {
        self.broken
            .store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

impl Store for StopsAfterFork {
    fn create(&self, mind: &MindRecord, items: &[Item]) -> Result<(), StoreError> {
        self.inner.create(mind, items)?;
        if matches!(mind.origin, Origin::Fork { .. })
            && !self.fired.swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            self.broken.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        Ok(())
    }

    fn append(&self, name: &Name, items: &[Item]) -> Result<(), StoreError> {
        if name.is_root() && self.broken.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(StoreError::Backend("the disk went away".into()));
        }
        self.inner.append(name, items)
    }

    fn delete(&self, names: &[Name]) -> Result<(), StoreError> {
        self.inner.delete(names)
    }

    fn read(&self, name: &Name, from: u64, limit: usize) -> Result<Vec<Item>, StoreError> {
        self.inner.read(name, from, limit)
    }

    fn tail_at(&self, name: &Name, at: u64) -> Result<(u64, Vec<Item>), StoreError> {
        self.inner.tail_at(name, at)
    }

    fn recent(&self, name: &Name) -> Result<Latest, StoreError> {
        self.inner.recent(name)
    }

    fn last(&self, name: &Name, kind: &str, before: u64) -> Result<Option<Item>, StoreError> {
        self.inner.last(name, kind, before)
    }

    fn prompt(&self, name: &Name, key: &str) -> Result<Option<String>, StoreError> {
        self.inner.prompt(name, key)
    }

    fn live(&self) -> Result<Vec<Name>, StoreError> {
        self.inner.live()
    }

    fn minds(&self) -> Result<Vec<MindRecord>, StoreError> {
        self.inner.minds()
    }
}

#[tokio::test]
async fn a_fork_its_host_stopped_in_is_made_once() {
    let store = Arc::new(StopsAfterFork::default());
    let server = Server::over(store.clone(), Config::default(), loopback()).await;
    for _ in 0..3 {
        server.model.then_with(|request| {
            let told = told(request);
            reply(if told.contains("\"you\"") {
                vec![text("Child.")]
            } else if told.contains("\"children\"") {
                vec![text("Forked.")]
            } else {
                vec![own("tu_f", "fork", json!({"prompts": ["go"]}))]
            })
        });
    }
    let root = tempfile::tempdir().unwrap();
    let (dir, clones) = (root.path().join("work"), root.path().join("clones"));
    std::fs::create_dir(&dir).unwrap();
    let _hands = server.cloning_hand("m", "a1", &dir, &clones);
    server.settled("m").await;

    // The fork is stored only when the hand, dialling again, gives its
    // result once more.
    server.prompt("m", "fork").await;
    eventually("the child is made", || async {
        server.host.minds().await.unwrap().len() == 2
    })
    .await;
    store.mend();
    eventually("both minds are done", || async {
        let minds = server.host.minds().await.unwrap();
        minds.len() == 2 && minds.iter().all(|status| status.state == State::Idle)
    })
    .await;
    let parent = server.history("m");
    assert_eq!(said(&parent), ["Forked."]);
    let forks = parent
        .iter()
        .filter(|item| matches!(item, Item::Forked { .. }))
        .count();
    assert_eq!(forks, 1);
    let minds = server.host.minds().await.unwrap();
    let child = &minds
        .iter()
        .find(|status| status.mind.name != name("m"))
        .unwrap()
        .mind
        .name;
    assert_eq!(said(&server.history(child.as_str())), ["Child."]);
    assert_eq!(
        std::fs::read_dir(clones.join(child.as_str()))
            .unwrap()
            .count(),
        1
    );
}

/// A child deleted before its parent stored that it made it, by a fork or a
/// spawn: the parent does so once it can, finds the child ended, and goes on.
#[tokio::test]
async fn a_parent_records_a_child_that_was_deleted_before_it_could() {
    for tool in ["fork", "spawn"] {
        let store = Arc::new(StopsAfterFork::default());
        let server = Server::over(store.clone(), Config::default(), loopback()).await;
        for _ in 0..6 {
            server.model.then_with(move |request| {
                let told = told(request);
                reply(if told.contains("\"you\"") || told.contains("(m spawned") {
                    vec![text("Child.")]
                } else if told.contains("\"ended\"}") {
                    vec![text("It ended.")]
                } else if told.contains("\"children\"") {
                    vec![own("tu_w", "wait", json!({}))]
                } else {
                    vec![own("tu_c", tool, json!({"prompts": ["go"]}))]
                })
            });
        }
        let root = tempfile::tempdir().unwrap();
        let (dir, clones) = (root.path().join("work"), root.path().join("clones"));
        std::fs::create_dir(&dir).unwrap();
        let _hands = server.cloning_hand("m", "a1", &dir, &clones);
        server.settled("m").await;
        server.prompt("m", "make a child").await;
        eventually("the child is made", || async {
            store.minds().unwrap().len() == 2
        })
        .await;
        let child = store.minds().unwrap()[1].name.clone();
        eventually("the host knows the child", || async {
            server.status(child.as_str()).await.is_some()
        })
        .await;
        let copy = only_in(&clones.join(child.as_str()));
        assert_eq!(end(&server, child.as_str()).await.0, 200);
        assert_eq!(delete(&server, child.as_str()).await.0, 200);

        // The hand that made the clone gives its result again until then.
        store.mend();
        eventually(&format!("the parent goes on after its {tool}"), || async {
            said(&server.history("m")) == ["It ended."]
        })
        .await;
        let parent = server.history("m");
        let forks = parent.iter().filter(
            |item| matches!(item, Item::Forked { children, .. } if *children == [child.clone()]),
        );
        assert_eq!(forks.count(), 1);
        assert_eq!(server.history(child.as_str()), [Item::Ended]);
        eventually("the clone's copy goes", || async { !copy.exists() }).await;
    }
}

/// Answers a mind whose model writes a note, spawns a reviewer and waits
/// for it, and the reviewer, which is never told the parent's prompt: it
/// adds to the note in its copy and says so.
fn reviewing(request: &ModelRequest) -> ModelReply {
    let told = told(request);
    reply(if !told.contains("write a note") {
        if told.contains("CHILD-DONE") {
            vec![text("Reviewed.")]
        } else {
            vec![bash(
                "tu_c",
                "echo child >> note.txt && cat note.txt && echo CHILD-DONE",
            )]
        }
    } else if told.contains("Reviewed.") {
        vec![text("Heard.")]
    } else if told.contains("\"children\"") {
        vec![own("tu_w", "wait", json!({}))]
    } else if told.contains("exit") {
        vec![own(
            "tu_f",
            "spawn",
            json!({"prompts": ["review the note"]}),
        )]
    } else {
        vec![bash("tu_n", "echo parent > note.txt")]
    })
}

#[tokio::test]
async fn a_spawn_makes_a_child_that_works_in_a_copy_of_the_hand_and_answers_its_parent() {
    let server = Server::start(Config::default()).await;
    for _ in 0..6 {
        server.model.then_with(reviewing);
    }
    let root = tempfile::tempdir().unwrap();
    let (dir, clones) = (root.path().join("work"), root.path().join("clones"));
    std::fs::create_dir(&dir).unwrap();
    let _hands = server.cloning_hand("m", "a1", &dir, &clones);
    server.settled("m").await;

    server
        .prompt("m", "write a note, then have it reviewed")
        .await;
    eventually("the parent hears from its child", || async {
        said(&server.history("m")) == ["Heard."]
    })
    .await;

    let minds = server.host.minds().await.unwrap();
    let child = &minds
        .iter()
        .find(|status| status.mind.name != name("m"))
        .unwrap()
        .mind;
    assert_eq!(
        child.origin,
        Origin::Fork {
            parent: name("m"),
            inherited: 0
        }
    );
    assert_eq!(
        outcome(&server.history("m"), "tu_w"),
        &Outcome::Output(json!({child.name.as_str(): {"said": "Reviewed."}}))
    );
    let copy = only_in(&clones.join(child.name.as_str()));
    assert_eq!(
        std::fs::read_to_string(copy.join("note.txt")).unwrap(),
        "parent\nchild\n"
    );
}

#[tokio::test]
async fn a_mind_with_two_hands_rests_and_wakes_with_both() {
    let dir = tempfile::tempdir().unwrap();
    let server = restful(&dir.path().join("mensor.sqlite")).await;
    let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (a1, _a1_task) = server.hand(fresh("m", "a1"), a.path());
    let (b2, _b2_task) = server.hand(fresh("m", "b2"), b.path());
    server.settled_with("m", &["a1", "b2"]).await;

    a1.stop();
    rested(&server, &b2).await;
    let status = server.host.mind(&name("m")).await.unwrap();
    assert_eq!((status.state, status.hands.len()), (State::Idle, 0));

    let (_a1, _a1_task) = server.hand(fresh("m", "a1"), a.path());
    let (_b2, _b2_task) = server.hand(fresh("m", "b2"), b.path());
    server.settled_with("m", &["a1", "b2"]).await;
    server
        .model
        .then(vec![on("tu_1", "a1", "echo a"), on("tu_2", "b2", "echo b")])
        .then(vec![text("Both answered.")]);
    server.prompt("m", "both").await;
    server.settled_with("m", &["a1", "b2"]).await;
    let history = server.history("m");
    assert_eq!(
        (
            stdout(outcome(&history, "tu_1")),
            stdout(outcome(&history, "tu_2"))
        ),
        ("a\n", "b\n")
    );
}

/// Answers a parent that forks and waits, and a child that answers once
/// it has run a command, or once the command is lost: a child whose hand
/// is gone waits with its turn not over.
fn waiting_through(request: &ModelRequest) -> ModelReply {
    let told = told(request);
    reply(if told.contains("\"you\"") {
        if told.contains("restarted") {
            vec![text("Here.")]
        } else {
            vec![bash("tu_s", "sleep 30")]
        }
    } else if told.contains("Here.") {
        vec![text("It answered.")]
    } else if told.contains("\"children\"") {
        vec![own("tu_w", "wait", json!({}))]
    } else {
        vec![own("tu_f", "fork", json!({"prompts": ["take your time"]}))]
    })
}

#[tokio::test]
async fn a_parent_that_waits_through_a_host_restart_hears_from_its_child() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("mensor.sqlite");
    let open = || -> Arc<dyn Store> { Arc::new(SqliteStore::open(&path).unwrap()) };
    waits_through_a_restart(open, root.path()).await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
#[ignore = "needs Postgres: make test-postgres"]
async fn a_parent_that_waits_through_a_host_restart_over_postgres_hears_from_its_child() {
    let root = tempfile::tempdir().unwrap();
    waits_through_a_restart(|| postgres("e2e_wait"), root.path()).await;
}

/// A parent that forks and waits, through a restart of its host over the
/// same store, hears from its child once its child's hand comes back.
async fn waits_through_a_restart(open: impl Fn() -> Arc<dyn Store>, root: &Path) {
    let first = Server::over(open(), Config::default(), loopback()).await;
    for _ in 0..3 {
        first.model.then_with(waiting_through);
    }
    let (dir, clones) = (root.join("work"), root.join("clones"));
    std::fs::create_dir(&dir).unwrap();
    let hands = first.cloning_hand("m", "a1", &dir, &clones);
    first.settled("m").await;
    first.prompt("m", "fork and wait").await;
    let child = std::cell::OnceCell::new();
    eventually(
        "the parent waits for a child that runs a command",
        || async {
            let minds = first.host.minds().await.unwrap();
            let parent = minds.iter().find(|status| status.mind.name == name("m"));
            let working = minds
                .iter()
                .find(|status| status.mind.name != name("m") && status.state == State::Working);
            match (parent, working) {
                (Some(parent), Some(working)) if parent.watching == [working.mind.name.clone()] => {
                    let _ = child.set(working.mind.name.clone());
                    true
                }
                _ => false,
            }
        },
    )
    .await;
    let child = child.into_inner().unwrap();
    // The hands ran in the first host's process, and go with it.
    hands.stop();
    hands.ended().await.unwrap();
    drop(hands);
    first.stop().await;

    // A new host wakes the parent, which waits with no hand. Only the
    // child's hand comes back: its command is lost, and it answers.
    let second = Server::over(open(), Config::default(), loopback()).await;
    eventually("the parent is awake", || async {
        second.host.awake().await == 1
    })
    .await;
    for _ in 0..2 {
        second.model.then_with(waiting_through);
    }
    let copy = only_in(&clones.join(child.as_str()));
    let (_child_hand, _child_task) = second.hand(fresh(child.as_str(), "a1"), &copy);
    eventually(
        "the parent hears from its child with no hand of its own",
        || async {
            second
                .history("m")
                .iter()
                .any(|item| matches!(item, Item::Outcome { tool_use, .. } if tool_use == "tu_w"))
        },
    )
    .await;
    assert_eq!(
        outcome(&second.history("m"), "tu_w"),
        &Outcome::Output(json!({child.as_str(): {"said": "Here."}}))
    );
    let status = second.status("m").await.unwrap();
    assert_eq!((status.state, status.hands.len()), (State::Waiting, 0));

    // Its hand back, it answers.
    let (_hand, _task) = second.hand(fresh("m", "a1"), &dir);
    eventually("the parent answers", || async {
        said(&second.history("m")) == ["It answered."]
    })
    .await;
}

/// Answers a parent that forks a child and waits, and a child whose command
/// runs until the file `gate` exists.
fn slow_child(gate: &Path) -> impl FnOnce(&ModelRequest) -> ModelReply + Send + 'static {
    let held = format!("until [ -e '{}' ]; do sleep 0.01; done", gate.display());
    move |request| {
        let told = told(request);
        reply(if told.contains("\"you\"") {
            if told.contains("exit") {
                vec![text("Here.")]
            } else {
                vec![bash("tu_s", &held)]
            }
        } else if told.contains("Here.") {
            vec![text("It answered.")]
        } else if told.contains("\"children\"") {
            vec![own("tu_w", "wait", json!({}))]
        } else {
            vec![own("tu_f", "fork", json!({"prompts": ["take your time"]}))]
        })
    }
}

#[tokio::test]
async fn a_parent_that_rests_while_it_waits_hears_from_its_child() {
    let server = Server::start(Config {
        rest_after: Duration::from_millis(50),
        ..Config::default()
    })
    .await;
    let root = tempfile::tempdir().unwrap();
    let gate = root.path().join("go");
    for _ in 0..5 {
        server.model.then_with(slow_child(&gate));
    }
    let (dir, clones) = (root.path().join("work"), root.path().join("clones"));
    std::fs::create_dir(&dir).unwrap();
    let _hands = server.cloning_hand("m", "a1", &dir, &clones);
    server.settled("m").await;
    server.prompt("m", "fork and wait").await;
    eventually("the parent waits", || async {
        server
            .status("m")
            .await
            .is_some_and(|status| !status.watching.is_empty())
    })
    .await;

    // The parent lets its hand go, and rests while its child works. Told
    // from the store, it still says whom it waits for.
    server.host.release(&name("m"), name("a1")).await.unwrap();
    let minds = server.host.minds().await.unwrap();
    let child = &minds
        .iter()
        .find(|status| status.mind.name != name("m"))
        .unwrap()
        .mind
        .name;
    eventually("the child works, and is the only mind awake", || async {
        let working = server
            .status(child.as_str())
            .await
            .is_some_and(|status| status.state == State::Working && status.hands == [name("a1")]);
        working && server.host.awake().await == 1
    })
    .await;
    let parent = server.status("m").await.unwrap();
    assert_eq!(
        (parent.state, parent.watching, parent.hands.len()),
        (State::Working, vec![child.clone()], 0)
    );

    // The child's command ends, and the child rests; the parent wakes,
    // hears it, and answers.
    std::fs::write(&gate, "").unwrap();
    eventually("the parent answers", || async {
        said(&server.history("m")) == ["It answered."]
    })
    .await;
    assert_eq!(
        outcome(&server.history("m"), "tu_w"),
        &Outcome::Output(json!({child.as_str(): {"said": "Here."}}))
    );
}

/// A host that offers two models beside its own, all asked through its one
/// scripted model.
async fn offering() -> Server {
    let model = Arc::new(Scripted::new());
    let offered = ["claude-opus-5-5", "claude-haiku-5-5"]
        .map(|name| (name.to_owned(), model.clone() as Arc<dyn Model>));
    let config = Config {
        models: offered.into(),
        ..Config::default()
    };
    Server::asking(model, Arc::new(MemoryStore::new()), config, loopback()).await
}

/// Asks the host to make `mind` with `body`: the answer's status, and what
/// it said.
async fn make(server: &Server, mind: &str, body: Value) -> (u16, Value) {
    let path = format!("/minds/{mind}");
    let answer = client().put(server.api(&path)).json(&body).send().await;
    let answer = answer.unwrap();
    let status = answer.status().as_u16();
    (status, answer.json().await.unwrap_or_default())
}

/// Asks the host to end `mind`: the answer's status, and what it said.
async fn end(server: &Server, mind: &str) -> (u16, Value) {
    let path = format!("/minds/{mind}/end");
    let answer = client().post(server.api(&path)).send().await.unwrap();
    let status = answer.status().as_u16();
    (status, answer.json().await.unwrap_or_default())
}

/// Asks the host to delete `mind`: the answer's status, and what it said.
async fn delete(server: &Server, mind: &str) -> (u16, Value) {
    let path = format!("/minds/{mind}");
    let answer = client().delete(server.api(&path)).send().await.unwrap();
    let status = answer.status().as_u16();
    (status, answer.json().await.unwrap_or_default())
}

#[tokio::test]
async fn a_mind_made_with_settings_of_its_own_asks_with_them_and_is_made_once() {
    let server = offering().await;
    server.model.then(vec![text("Hello.")]);
    let body = json!({"model": "claude-haiku-5-5", "effort": "low", "system": "Play."});
    let (status, made) = make(&server, "p1", body.clone()).await;
    assert_eq!(status, 201);
    assert_eq!(
        (&made["origin"], &made["model"], &made["state"]),
        (&json!("root"), &json!("claude-haiku-5-5"), &json!("idle"))
    );
    assert_eq!(make(&server, "p1", body).await.0, 200);
    let other = json!({"model": "claude-opus-5-5"});
    assert_eq!(make(&server, "p1", other).await.0, 409);

    let (status, refused) = make(&server, "p2", json!({"model": "gpt-9"})).await;
    assert_eq!(status, 400);
    let detail = refused["detail"].as_str().unwrap();
    assert!(detail.contains("claude-haiku-5-5"), "{detail}");
    assert_eq!(make(&server, "p1.child", json!({})).await.0, 400);
    assert!(server.status("p2").await.is_none());

    let dir = tempfile::tempdir().unwrap();
    let (_handle, _task) = server.hand(fresh("p1", "a1"), dir.path());
    server.settled("p1").await;
    server.prompt("p1", "hi").await;
    eventually("the model is asked", || async {
        server.model.requests().len() == 1
    })
    .await;
    let asked = &server.model.requests()[0];
    assert_eq!(asked.model.as_deref(), Some("claude-haiku-5-5"));
    assert_eq!(asked.effort.as_deref(), Some("low"));
    assert_eq!(asked.system.as_deref(), Some("Play."));
}

#[tokio::test]
async fn a_mind_trimmed_through_the_api_keeps_its_own_trim_over_its_hosts() {
    let config = Config {
        mind: Settings {
            own: MindSettings {
                trim: Some(Trim { keep: 5, at: None }),
                ..MindSettings::default()
            },
            ..Settings::default()
        },
        ..Config::default()
    };
    let server = Server::start(config).await;
    let (status, made) = make(&server, "p1", json!({"trim": {"keep": 1}})).await;
    assert_eq!((status, &made["trim"]), (201, &json!({"keep": 1})));
    server.model.then(vec![bash("tu_1", "seq 100 199")]);
    server.model.then(vec![bash("tu_2", "seq 200 299")]);
    server.model.then(vec![text("Counted.")]);
    let dir = tempfile::tempdir().unwrap();
    let (_handle, _task) = server.hand(fresh("p1", "a1"), dir.path());
    server.settled("p1").await;
    server.prompt("p1", "count").await;
    server.settled("p1").await;

    // Its own trim keeps one result, the newest, where the host's would
    // keep five.
    let path = server.api("/minds/p1/trim");
    let answer = client().post(&path).json(&json!({})).send().await.unwrap();
    assert_eq!(answer.status(), 200);
    server.model.then(vec![text("Still counted.")]);
    server.prompt("p1", "again").await;
    server.settled("p1").await;
    let told = told(&server.model.requests()[3]);
    assert!(
        !told.contains(r"150\n") && told.contains("left out"),
        "{told}"
    );
    assert!(told.contains(r"250\n"), "{told}");
}

#[tokio::test]
async fn a_mind_made_without_a_trim_trims_as_its_host_says() {
    let config = Config {
        mind: Settings {
            own: MindSettings {
                trim: Some(Trim { keep: 1, at: None }),
                ..MindSettings::default()
            },
            ..Settings::default()
        },
        ..Config::default()
    };
    let server = Server::start(config).await;
    let (status, made) = make(&server, "p1", json!({})).await;
    assert_eq!((status, made.get("trim")), (201, None), "none of its own");
    server.model.then(vec![bash("tu_1", "seq 100 199")]);
    server.model.then(vec![bash("tu_2", "seq 200 299")]);
    server.model.then(vec![text("Counted.")]);
    let dir = tempfile::tempdir().unwrap();
    let (_handle, _task) = server.hand(fresh("p1", "a1"), dir.path());
    server.settled("p1").await;
    server.prompt("p1", "count").await;
    server.settled("p1").await;

    // Trimmed through the API, the host's trim keeps one result whole: the
    // newest.
    let path = server.api("/minds/p1/trim");
    let answer = client().post(&path).json(&json!({})).send().await.unwrap();
    assert_eq!(answer.status(), 200);
    let trimmed = server.history("p1").into_iter().last();
    assert!(matches!(trimmed, Some(Item::Trimmed { .. })), "{trimmed:?}");
    server.model.then(vec![text("Still counted.")]);
    server.prompt("p1", "again").await;
    server.settled("p1").await;
    let told = told(&server.model.requests()[3]);
    assert!(
        !told.contains(r"150\n") && told.contains("left out"),
        "{told}"
    );
    assert!(told.contains(r"250\n"), "{told}");
}

/// A step that runs `command`, after reading `read` tokens.
fn ran(id: &str, command: &str, read: u64) -> ModelReply {
    ModelReply {
        model: None,
        content: vec![bash(id, command)],
        stop: Stop::ToolUse,
        usage: Usage {
            input: read,
            output: 10,
            ..Usage::default()
        },
    }
}

#[tokio::test]
async fn a_root_its_hand_starts_trims_by_itself_at_its_hosts_threshold() {
    let config = Config {
        mind: Settings {
            own: MindSettings {
                trim: Some(Trim {
                    keep: 1,
                    at: Some(1_000),
                }),
                ..MindSettings::default()
            },
            ..Settings::default()
        },
        ..Config::default()
    };
    let server = Server::start(config).await;
    // A thousand bytes of output each, which the mind counts as 500 tokens.
    let screen = |n: u32| format!("head -c 1000 /dev/zero | tr '\\0' {n}");
    for (n, read) in [(1, 300), (2, 300), (3, 300), (4, 600)] {
        let (id, command) = (format!("tu_{n}"), screen(n));
        server.model.then_with(move |_| ran(&id, &command, read));
    }
    server.model.then(vec![text("Played.")]);
    // No one made the mind: its hand starts it, with the host's settings.
    let dir = tempfile::tempdir().unwrap();
    let (_handle, _task) = server.hand(fresh("p1", "a1"), dir.path());
    server.settled("p1").await;
    server.prompt("p1", "play").await;
    server.settled("p1").await;

    // 600 read, 10 written and 500 of a new screen: past 1,000. The mind
    // trimmed before its next request, by itself, and summed nothing up.
    let history = server.history("p1");
    assert!(
        history
            .iter()
            .any(|item| matches!(item, Item::Trimmed { .. })),
        "{history:?}"
    );
    assert!(
        !history
            .iter()
            .any(|item| matches!(item, Item::Summary { .. }))
    );
    let requests = server.model.requests();
    assert_eq!(requests.len(), 5);
    assert!(requests.iter().all(|request| !request.text_only));
    let told = told(&requests[4]);
    assert!(
        told.contains("left out") && !told.contains(&"3".repeat(1_000)),
        "{told}"
    );
    assert!(told.contains(&"4".repeat(1_000)), "{told}");
}

#[tokio::test]
async fn a_mind_that_ends_lets_its_hands_go_and_takes_nothing_more() {
    let server = Server::start(Config::default()).await;
    let dir = tempfile::tempdir().unwrap();
    let (_handle, task) = server.hand(fresh("m", "a1"), dir.path());
    server.settled("m").await;

    let (status, ended_now) = end(&server, "m").await;
    assert_eq!((status, &ended_now["state"]), (200, &json!("ended")));
    assert_eq!(ended(task).await.unwrap(), Ended::Released);
    let prompt = client()
        .post(server.api("/minds/m/prompt"))
        .json(&json!({"text": "more"}))
        .send()
        .await
        .unwrap();
    assert_eq!(prompt.status(), 409);
    assert_eq!(end(&server, "m").await.0, 200);
    // A hand that dials again, or a new one, is turned away for good.
    let (_handle, task) = server.hand(fresh("m", "b2"), dir.path());
    assert_eq!(ended(task).await.unwrap(), Ended::Released);
    assert_eq!(server.status("m").await.unwrap().state, State::Ended);
    assert_eq!(server.model.requests().len(), 0);
}

/// A host over `store` whose mind `k`, made to keep playing, saved then
/// played on its hand `vm` in `dir`, then ended: and the index just after
/// the save.
async fn played_and_ended(store: Arc<dyn Store>, dir: &Path, config: Config) -> (Server, usize) {
    let server = Server::over(store, config, loopback()).await;
    server
        .model
        .then(vec![
            bash("tu_1", "echo saved > game.txt"),
            bash("tu_2", "echo played >> game.txt"),
        ])
        .then(vec![text("Played.")])
        .then(vec![text("Played again.")]);
    assert_eq!(
        make(
            &server,
            "k",
            json!({"effort": "low", "system": "Keep playing."})
        )
        .await
        .0,
        201
    );
    let (_handle, task) = server.hand(fresh("k", "vm"), dir);
    eventually("vm joins k", || async {
        server
            .status("k")
            .await
            .is_some_and(|status| status.hands == [name("vm")])
    })
    .await;
    server.prompt("k", "save, then play").await;
    eventually("k has played", || async {
        said(&server.history("k")) == ["Played."]
    })
    .await;
    assert_eq!(end(&server, "k").await.0, 200);
    assert_eq!(ended(task).await.unwrap(), Ended::Released);
    let saved = server
        .history("k")
        .iter()
        .position(|item| matches!(item, Item::Outcome { tool_use, .. } if tool_use == "tu_1"));
    (server, saved.unwrap() + 1)
}

/// A mind made from just after `k`'s save, once `k` has ended, carries on
/// from there on its hand, restored from then.
async fn made_from_an_ended_mind(store: Arc<dyn Store>) {
    let first = tempfile::tempdir().unwrap();
    let (server, at) = played_and_ended(store, first.path(), Config::default()).await;
    let keeper = server.history("k");
    let ended_at = keeper.iter().position(|item| *item == Item::Ended).unwrap();
    let from =
        |mind: &str, at: usize, hand: &str| json!({"from": {"mind": mind, "at": at, "hand": hand}});
    assert_eq!(
        make(&server, "r", from("k", ended_at + 1, "vm")).await.0,
        400
    );
    assert_eq!(make(&server, "r", from("nobody", 1, "vm")).await.0, 404);
    assert_eq!(make(&server, "r", from("k", at, "b2")).await.0, 400);

    // From just after the save: the VM as it was then is restored, and
    // says hello to the new mind as the hand it was.
    let (status, made) = make(&server, "r", from("k", at, "vm")).await;
    assert_eq!(status, 201);
    assert_eq!(
        (&made["origin"], &made["from"]),
        (
            &json!("from"),
            &json!({"mind": "k", "at": at, "hand": "vm"})
        )
    );
    assert_eq!(made["system"], "Keep playing.");
    let restored = tempfile::tempdir().unwrap();
    std::fs::write(restored.path().join("game.txt"), "saved\n").unwrap();
    let (_handle, _task) = server.hand(fresh("r", "vm"), restored.path());
    eventually("r has played again", || async {
        said(&server.history("r")) == ["Played again."]
    })
    .await;
    let game = std::fs::read_to_string(restored.path().join("game.txt")).unwrap();
    assert_eq!(game, "saved\nplayed\n");
    let history = server.history("r");
    assert_eq!(history[..at], keeper[..at]);
    assert!(stdout(outcome(&history, "tu_2")).is_empty());
    let asked = server.model.requests();
    let last = asked.last().unwrap();
    assert_eq!(last.system.as_deref(), Some("Keep playing."));
    server.stop().await;
}

#[tokio::test]
async fn a_mind_made_from_an_ended_minds_history_carries_on_with_its_hand() {
    made_from_an_ended_mind(Arc::new(MemoryStore::new())).await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
#[ignore = "needs Postgres: make test-postgres"]
async fn a_mind_made_over_postgres_from_an_ended_minds_history_carries_on_with_its_hand() {
    made_from_an_ended_mind(postgres("e2e_from")).await;
}

#[tokio::test]
async fn a_mind_made_from_another_may_ask_another_model() {
    // Another model, as one behind another API is: it asks for itself.
    let other = Arc::new(Scripted::new());
    let config = Config {
        models: [("other".to_owned(), other.clone() as Arc<dyn Model>)].into(),
        ..Config::default()
    };
    let first = tempfile::tempdir().unwrap();
    let store = Arc::new(MemoryStore::new());
    let (server, at) = played_and_ended(store, first.path(), config).await;
    let asked_before = server.model.requests().len();
    other.then(vec![text("Played on.")]);

    let from = json!({"model": "other", "from": {"mind": "k", "at": at, "hand": "vm"}});
    let (status, made) = make(&server, "r", from).await;
    assert_eq!(status, 201);
    // Its effort went with the keeper's model; its system prompt is kept.
    assert_eq!(
        (&made["model"], made.get("effort"), &made["system"]),
        (&json!("other"), None, &json!("Keep playing."))
    );
    let restored = tempfile::tempdir().unwrap();
    std::fs::write(restored.path().join("game.txt"), "saved\n").unwrap();
    let (_handle, _task) = server.hand(fresh("r", "vm"), restored.path());
    eventually("r has played on", || async {
        said(&server.history("r")) == ["Played on."]
    })
    .await;
    assert_eq!(server.model.requests().len(), asked_before);
    let asked = other.requests();
    assert_eq!(asked.len(), 1);
    assert_eq!(
        (asked[0].model.as_deref(), asked[0].effort.as_deref()),
        (Some("other"), None)
    );
    // The keeper's step goes to the other model as its tool use.
    let replayed = asked[0]
        .messages
        .iter()
        .flat_map(|message| &message.content);
    let calls: Vec<&str> = replayed
        .filter_map(|content| match content {
            Content::ToolUse { id, .. } => Some(id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(calls, ["tu_1", "tu_2"]);
    server.stop().await;
}

/// Has `mind` ask another model: the answer's status, and what it said.
async fn switch(server: &Server, mind: &str, body: Value) -> (u16, Value) {
    let path = format!("/minds/{mind}/model");
    let answer = client().put(server.api(&path)).json(&body).send().await;
    let answer = answer.unwrap();
    let status = answer.status().as_u16();
    (status, answer.json().await.unwrap_or_default())
}

#[tokio::test]
async fn a_switched_mind_asks_its_new_model_from_then_on_and_after_a_restart() {
    let other = Arc::new(Scripted::new());
    let config = || Config {
        models: [("other".to_owned(), other.clone() as Arc<dyn Model>)].into(),
        ..Config::default()
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mensor.sqlite");
    let open = || -> Arc<dyn Store> { Arc::new(SqliteStore::open(&path).unwrap()) };
    let listener = loopback();
    let kept = listener.try_clone().unwrap();
    let first = Server::over(open(), config(), listener).await;
    first.model.then(vec![text("One.")]);
    let (hand, _task) = first.hand(fresh("m", "a1"), dir.path());
    first.settled("m").await;
    first.prompt("m", "count").await;
    first.settled("m").await;

    assert_eq!(switch(&first, "m", json!({"model": "gpt-9"})).await.0, 400);
    let (status, switched) = switch(&first, "m", json!({"model": "other", "effort": "high"})).await;
    assert_eq!(status, 200);
    assert_eq!(switched["model"], Value::Null);
    assert_eq!(
        switched["switched"],
        json!({"model": "other", "effort": "high"})
    );
    other.then(vec![text("Two.")]);
    first.prompt("m", "count again").await;
    first.settled("m").await;
    assert_eq!(said(&first.history("m")), ["One.", "Two."]);
    let asked = other.requests();
    assert_eq!(
        (
            asked.len(),
            asked[0].model.as_deref(),
            asked[0].effort.as_deref()
        ),
        (1, Some("other"), Some("high"))
    );

    // A mind made from it asks what it asked then, unless made with a
    // model of its own.
    let at = first.history("m").len();
    let from = json!({"mind": "m", "at": at, "hand": "a1"});
    let (_, kept_on) = make(&first, "r1", json!({"from": from})).await;
    assert_eq!(
        (&kept_on["model"], &kept_on["effort"]),
        (&json!("other"), &json!("high"))
    );
    let (_, own) = make(&first, "r2", json!({"model": "scripted", "from": from})).await;
    assert_eq!(own["switched"]["model"], "scripted");
    first.stop().await;

    // A host over the same store carries the switch on.
    let second = Server::over(open(), config(), kept).await;
    assert_eq!(
        second
            .status("m")
            .await
            .unwrap()
            .switched
            .map(|to| to.model),
        Some("other".to_owned())
    );
    hand.redial();
    second.settled("m").await;
    other.then(vec![text("Three.")]);
    second.prompt("m", "and again").await;
    second.settled("m").await;
    assert_eq!(said(&second.history("m")), ["One.", "Two.", "Three."]);
    assert_eq!(other.requests().len(), 2);
    assert_eq!(second.model.requests().len(), 0);
}

#[tokio::test]
async fn a_body_the_api_cannot_read_is_a_problem() {
    let server = Server::start(Config::default()).await;
    let http = client();
    let misspelt = http
        .put(server.api("/minds/m"))
        .json(&json!({"modle": "scripted"}))
        .send()
        .await
        .unwrap();
    let plain = http
        .post(server.api("/minds/m/prompt"))
        .body(r#"{"text": "hi"}"#)
        .send()
        .await
        .unwrap();
    let extra = http
        .post(server.api("/minds/m/release"))
        .json(&json!({"hand": "a1", "why": "done"}))
        .send()
        .await
        .unwrap();
    for answer in [misspelt, plain, extra] {
        assert_eq!(answer.status(), 400);
        let kind = answer.headers()["content-type"]
            .to_str()
            .unwrap()
            .to_owned();
        assert_eq!(kind, "application/problem+json");
        let problem: Value = answer.json().await.unwrap();
        assert_eq!(problem["status"], 400);
    }
}

#[tokio::test]
async fn a_minds_token_makes_and_ends_only_minds_it_reaches_and_deletes_none() {
    let host_token = "fake-host-token";
    let token = Token::new(host_token).unwrap();
    let config = Config {
        token: Some(token.clone()),
        ..Config::default()
    };
    let server = Server::start(config).await;
    let m_token = mind_token(&token, &name("m")).unwrap();
    let http = client();
    let as_m = |request: reqwest::RequestBuilder| request.bearer_auth(&m_token).send();
    let made = as_m(http.put(server.api("/minds/m")).json(&json!({}))).await;
    assert_eq!(made.unwrap().status(), 201);
    let other = as_m(http.put(server.api("/minds/n")).json(&json!({}))).await;
    assert_eq!(other.unwrap().status(), 403);
    let ended = as_m(http.post(server.api("/minds/n/end"))).await;
    assert_eq!(ended.unwrap().status(), 403);
    let n = http
        .put(server.api("/minds/n"))
        .bearer_auth(host_token)
        .json(&json!({}))
        .send()
        .await;
    assert_eq!(n.unwrap().status(), 201);
    let from_n = json!({"from": {"mind": "n", "at": 0, "hand": "a1"}});
    let made = as_m(http.put(server.api("/minds/m")).json(&from_n)).await;
    assert_eq!(made.unwrap().status(), 403);

    // It ends its own mind, but only the host's token deletes one.
    let ended = as_m(http.post(server.api("/minds/m/end"))).await;
    assert_eq!(ended.unwrap().status(), 200);
    let deleted = as_m(http.delete(server.api("/minds/m"))).await;
    assert_eq!(deleted.unwrap().status(), 403);
    let deleted = http.delete(server.api("/minds/m")).bearer_auth(host_token);
    assert_eq!(deleted.send().await.unwrap().status(), 200);
}

#[tokio::test]
async fn the_list_of_minds_leaves_out_each_ones_system_prompt() {
    let server = Server::start(Config::default()).await;
    let body = json!({"model": "scripted", "effort": "turbo", "system": "Play."});
    assert_eq!(make(&server, "p1", body).await.0, 201);
    let listed: Value = client()
        .get(server.api("/minds"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(listed[0]["model"], "scripted");
    assert!(listed[0].get("system").is_none(), "{listed}");
    let one: Value = client()
        .get(server.api("/minds/p1"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(one["system"], "Play.");
    // An effort is not empty, and a person is told so.
    assert_eq!(make(&server, "p2", json!({"effort": ""})).await.0, 400);
}

#[tokio::test]
async fn a_fork_child_is_made_with_its_parents_settings() {
    let server = offering().await;
    for _ in 0..6 {
        server.model.then_with(forking);
    }
    let haiku = json!({"model": "claude-haiku-5-5"});
    assert_eq!(make(&server, "m", haiku).await.0, 201);
    let root = tempfile::tempdir().unwrap();
    let (dir, clones) = (root.path().join("work"), root.path().join("clones"));
    std::fs::create_dir(&dir).unwrap();
    let _a1 = server.cloning_hand("m", "a1", &dir, &clones);
    server.settled("m").await;
    server.prompt("m", "write a note, then fork").await;
    eventually("the child is done", || async {
        let minds = server.host.minds().await.unwrap();
        minds.len() == 2 && minds.iter().all(|status| status.state == State::Idle)
    })
    .await;
    for status in server.host.minds().await.unwrap() {
        let model = &status.mind.settings.model;
        assert_eq!(model.as_deref(), Some("claude-haiku-5-5"));
    }
    let asked = server.model.requests();
    assert!(asked.len() >= 4);
    let models = asked.iter().map(|request| request.model.as_deref());
    assert!(
        models
            .into_iter()
            .all(|model| model == Some("claude-haiku-5-5"))
    );
}

/// Answers a mind that spawns one child on a model no host offers, then one
/// on `other` and one on its own.
fn comparing(request: &ModelRequest) -> ModelReply {
    let told = told(request);
    let spawn = |id, prompts| vec![own(id, "spawn", json!({"prompts": prompts}))];
    reply(
        if told.contains("(m spawned") || told.contains("children") {
            vec![text("Done.")]
        } else if told.contains("it offers scripted, other") {
            let on_other = json!({"prompt": "compare", "model": "other", "effort": "low"});
            spawn("tu_2", json!([on_other, "compare"]))
        } else {
            spawn("tu_1", json!([{"prompt": "compare", "model": "gpt-9"}]))
        },
    )
}

#[tokio::test]
async fn a_mind_spawns_children_on_the_models_its_host_offers_alone() {
    let other = Arc::new(Scripted::new());
    let server = Server::start(Config {
        models: [("other".to_owned(), other.clone() as Arc<dyn Model>)].into(),
        ..Config::default()
    })
    .await;
    for _ in 0..4 {
        server.model.then_with(comparing);
    }
    other.then_with(comparing);
    let root = tempfile::tempdir().unwrap();
    let (dir, clones) = (root.path().join("work"), root.path().join("clones"));
    std::fs::create_dir(&dir).unwrap();
    let _a1 = server.cloning_hand("m", "a1", &dir, &clones);
    server.settled("m").await;
    server.prompt("m", "try both").await;
    eventually("each child has answered on its model", || async {
        server.host.minds().await.unwrap().len() == 3
            && server.model.requests().len() == 4
            && other.requests().len() == 1
    })
    .await;
    let asked = &other.requests()[0];
    assert_eq!(
        (asked.model.as_deref(), asked.effort.as_deref()),
        (Some("other"), Some("low"))
    );
}

#[tokio::test]
async fn a_message_to_a_child_that_has_ended_does_not_run() {
    let server = Server::start(Config::default()).await;
    // The parent writes, forks and says so; its child writes and is done.
    for _ in 0..5 {
        server.model.then_with(forking);
    }
    server
        .model
        .then_with(|request| {
            let child = first_child(&told(request));
            reply(vec![own(
                "tu_t",
                "tell",
                json!({"mind": child, "text": "one more line"}),
            )])
        })
        .then(vec![text("Told.")]);
    let root = tempfile::tempdir().unwrap();
    let (dir, clones) = (root.path().join("work"), root.path().join("clones"));
    std::fs::create_dir(&dir).unwrap();
    let _a1 = server.cloning_hand("m", "a1", &dir, &clones);
    server.settled("m").await;
    server.prompt("m", "write a note, then fork").await;
    eventually("the child is done", || async {
        let minds = server.host.minds().await.unwrap();
        minds.len() == 2 && minds.iter().all(|status| status.state == State::Idle)
    })
    .await;
    let child = server.host.minds().await.unwrap()[1].mind.name.clone();

    assert_eq!(end(&server, child.as_str()).await.0, 200);
    server.prompt("m", "tell your child").await;
    eventually("the parent has told", || async {
        said(&server.history("m")).contains(&"Told.")
    })
    .await;
    assert_eq!(
        outcome(&server.history("m"), "tu_t"),
        &Outcome::NotRun(format!("{child} has ended"))
    );
}

/// The children the last fork or spawn named, in what a model is told.
fn children(told: &str) -> Vec<String> {
    let at = told.rfind("\"children\":[").expect("no child was made") + "\"children\":[".len();
    let listed = told[at..].split(']').next().unwrap();
    listed
        .split(',')
        .map(|child| child.trim_matches('"').to_owned())
        .collect()
}

/// Answers a root that forks a child, spawns another, and, told to, ends
/// the spawned one and waits for it; the forked child, which forks a
/// grandchild; and the rest, which rest. A forked mind is told apart by how
/// deep it is, and its prompt, and the spawned one by the note it starts
/// with.
fn ending(request: &ModelRequest) -> ModelReply {
    let told = told(request);
    reply(match told.matches("\"you\"").count() {
        0 if told.contains(" spawned ") => vec![text("Resting.")],
        0 if told.contains("\"ended\"}") => vec![text("Ended it.")],
        0 if told.contains("{\"ended\"") => {
            let spawned = &children(&told)[0];
            vec![own("tu_w", "wait", json!({"minds": [spawned]}))]
        }
        0 if told.contains("end the new one") => {
            let spawned = &children(&told)[0];
            vec![own("tu_e", "end", json!({"mind": spawned}))]
        }
        0 => match told.matches("\"children\"").count() {
            0 => vec![own("tu_f", "fork", json!({"prompts": ["fork once more"]}))],
            1 => vec![own("tu_s", "spawn", json!({"prompts": ["rest"]}))],
            _ => vec![text("Made them.")],
        },
        1 if told.contains("(From m:)\n\nfork once more") => {
            if told.contains("\"children\"") {
                vec![text("Forked too.")]
            } else {
                vec![own("tu_g", "fork", json!({"prompts": ["rest"]}))]
            }
        }
        _ => vec![text("Resting.")],
    })
}

#[tokio::test]
async fn a_root_that_ends_ends_its_children_and_theirs_and_their_copies_go() {
    let server = Server::start(Config::default()).await;
    for _ in 0..10 {
        server.model.then_with(ending);
    }
    let root = tempfile::tempdir().unwrap();
    let (dir, clones) = (root.path().join("work"), root.path().join("clones"));
    std::fs::create_dir(&dir).unwrap();
    let hands = server.cloning_hand("m", "a1", &dir, &clones);
    server.settled("m").await;
    server.prompt("m", "make children").await;
    eventually("the root, two children and a grandchild rest", || async {
        let minds = server.host.minds().await.unwrap();
        minds.len() == 4
            && minds
                .iter()
                .all(|status| status.state == State::Idle && status.hands == [name("a1")])
    })
    .await;
    let history = server.history("m");
    let child = |tool_use: &str| match outcome(&history, tool_use) {
        Outcome::Output(made) => name(made["children"][0].as_str().unwrap()),
        other => panic!("{tool_use} made no child: {other:?}"),
    };
    let (first, second) = (child("tu_f"), child("tu_s"));
    let minds = server.host.minds().await.unwrap();
    let grandchild = minds
        .iter()
        .find(
            |status| matches!(&status.mind.origin, Origin::Fork { parent, .. } if *parent == first),
        )
        .unwrap()
        .mind
        .name
        .clone();
    let copy = |mind: &Name| only_in(&clones.join(mind.as_str()));
    let copies = [copy(&first), copy(&second), copy(&grandchild)];

    // The root ends the child it spawned, and waits for it: it has ended.
    server.prompt("m", "end the new one").await;
    eventually("the root has ended its spawned child", || async {
        said(&server.history("m")).contains(&"Ended it.")
    })
    .await;
    let history = server.history("m");
    assert_eq!(
        outcome(&history, "tu_e"),
        &Outcome::Output(json!({"ended": second}))
    );
    assert_eq!(
        outcome(&history, "tu_w"),
        &Outcome::Output(json!({second.as_str(): "ended"}))
    );
    eventually("the spawned child's copy is deleted", || async {
        !copies[1].exists()
    })
    .await;
    let live: Vec<Name> = (server.host.minds().await.unwrap().into_iter())
        .map(|status| status.mind.name)
        .collect();
    let mut kept = vec![name("m"), first.clone(), grandchild.clone()];
    kept.sort();
    assert_eq!(live, kept);

    // Ended from outside, the root ends its forked child, and that child
    // its own: every hand is let go, and each clone's copy deleted.
    assert_eq!(end(&server, "m").await.0, 200);
    eventually("every mind has ended", || async {
        server.host.minds().await.unwrap().is_empty()
    })
    .await;
    for mind in [&first, &grandchild] {
        assert_eq!(server.history(mind.as_str()).last(), Some(&Item::Ended));
    }
    timeout(Duration::from_secs(10), hands.ended())
        .await
        .expect("the hands did not end")
        .unwrap();
    assert!(copies.iter().all(|copy| !copy.exists()), "{copies:?}");
    assert!(dir.exists(), "the root's directory is never removed");
}

/// A mind and its fork, deleted while their hands are away, with a mind made
/// from its history in the way at first. After a restart its name is still
/// used up, and the hands that come back are let go, the clone's copy gone.
async fn deleted_while_its_hands_are_away(open: impl Fn() -> Arc<dyn Store>, root: &Path) {
    let server = Server::over(open(), Config::default(), loopback()).await;
    for _ in 0..6 {
        server.model.then_with(forking);
    }
    let (dir, clones) = (root.join("work"), root.join("clones"));
    std::fs::create_dir(&dir).unwrap();
    let hands = server.cloning_hand("m", "a1", &dir, &clones);
    server.settled("m").await;
    server.prompt("m", "write a note, then fork").await;
    eventually("the child is done", || async {
        let minds = server.host.minds().await.unwrap();
        minds.len() == 2 && minds.iter().all(|status| status.state == State::Idle)
    })
    .await;
    let child = server.host.minds().await.unwrap()[1].mind.name.clone();
    let copy = only_in(&clones.join(child.as_str()));
    let from = json!({"from": {"mind": "m", "at": 1, "hand": "a1"}});
    assert_eq!(make(&server, "r", from).await.0, 201);
    let events = client().get(server.api("/minds/m/events"));
    let events = events.send().await.unwrap();
    hands.stop();
    hands.ended().await.unwrap();
    drop(hands);

    assert_eq!(delete(&server, "nobody").await.0, 404);
    let (status, refused) = delete(&server, "m").await;
    assert_eq!(status, 409);
    assert!(refused["detail"].as_str().unwrap().contains("end it first"));
    let whole = server.history("m").len();
    assert_eq!(end(&server, "m").await.0, 200);
    let (status, refused) = delete(&server, "m").await;
    assert_eq!(status, 409);
    assert!(
        refused["detail"]
            .as_str()
            .unwrap()
            .contains("delete r first"),
        "{refused}"
    );
    assert!(server.history("m").len() > whole, "nothing was deleted");

    assert_eq!(end(&server, "r").await.0, 200);
    for mind in ["r", "m", "m"] {
        let (status, left) = delete(&server, mind).await;
        assert_eq!((status, &left["state"]), (200, &json!("ended")), "{mind}");
        assert_eq!(
            (&left["origin"], &left["length"]),
            (&json!("root"), &json!(1))
        );
    }
    timeout(Duration::from_secs(5), events.bytes())
        .await
        .expect("whoever follows a deleted mind hears that it is over")
        .unwrap();
    server.stop().await;

    let server = Server::over(open(), Config::default(), loopback()).await;
    for mind in ["m", child.as_str()] {
        assert_eq!(server.history(mind), [Item::Ended], "{mind}");
    }
    assert_eq!(make(&server, "m", json!({})).await.0, 409);
    assert!(copy.exists());
    let hands = server.cloning_hand("m", "a1", &dir, &clones);
    timeout(Duration::from_secs(10), hands.ended())
        .await
        .expect("the hands did not end")
        .unwrap();
    drop(hands);
    assert!(!copy.exists());
    assert_eq!(server.history("m"), [Item::Ended]);
    server.stop().await;
}

#[tokio::test]
async fn a_deleted_mind_leaves_its_name_to_tell_the_hands_that_were_away() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("mensor.sqlite");
    let open = || -> Arc<dyn Store> { Arc::new(SqliteStore::open(&path).unwrap()) };
    deleted_while_its_hands_are_away(open, root.path()).await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
#[ignore = "needs Postgres: make test-postgres"]
async fn a_mind_deleted_over_postgres_leaves_its_name_to_tell_the_hands_that_were_away() {
    let root = tempfile::tempdir().unwrap();
    deleted_while_its_hands_are_away(|| postgres("e2e_delete"), root.path()).await;
}

/// A one-pixel PNG, as a hand would send it.
const PIXEL: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

/// A capability that takes a picture: one pixel.
struct Camera;

impl mensor_hand::Capability for Camera {
    fn declare(&self) -> mensor_protocol::CapabilityDecl {
        mensor_protocol::CapabilityDecl {
            name: "camera".into(),
            operations: vec![mensor_protocol::OperationDecl {
                name: "snap".into(),
                description: "Take a picture.".into(),
                input: json!({"type": "object"}),
            }],
        }
    }

    fn call(&self, _operation: &str, _input: Value) -> mensor_hand::CallFuture<'_> {
        Box::pin(async {
            mensor_protocol::Reply::shown(
                json!({"taken": true}),
                vec![mensor_protocol::Media {
                    media_type: "image/png".into(),
                    width: 1,
                    height: 1,
                    data: PIXEL.into(),
                }],
            )
        })
    }
}

#[tokio::test]
async fn an_image_a_hand_returns_reaches_the_model_and_is_served_but_never_listed() {
    let server = Server::start(Config::default()).await;
    server
        .model
        .then(vec![own("tu_1", "snap", json!({}))])
        .then(vec![text("One pixel.")]);
    let dial = WebSocket::new(server.attach());
    let (_hand, _task) = hand_doing(dial, fresh("m", "cam"), Capabilities::new().with(Camera));
    server.settled_with("m", &["cam"]).await;
    server.prompt("m", "take a picture").await;
    server.settled_with("m", &["cam"]).await;

    // Across a real socket, the image is stored and the model is shown it.
    let requests = server.model.requests();
    let images: Vec<_> = requests[1]
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|content| match content {
            Content::ToolResult { images, .. } => Some(images.clone()),
            _ => None,
        })
        .flatten()
        .collect();
    assert_eq!(images.len(), 1);
    assert_eq!(images[0].data, PIXEL);

    sent_by_each_api(&requests[1]);

    listed_but_never_carried(&server).await;
}

/// Each API sends the image of `request`'s result, in the result by
/// default and after the results if asked.
fn sent_by_each_api(request: &ModelRequest) {
    use mensor_model::{Api, Config as ModelConfig, Credential, Exchange, ToolImages};

    for placed in [ToolImages::InResult, ToolImages::AfterResults] {
        for mut config in [
            ModelConfig::messages(Credential::ApiKey("sk".into()), "claude-opus-5-5"),
            ModelConfig::chat("sk", "gpt-6.1"),
            ModelConfig::responses("sk", "gpt-6.2"),
        ] {
            config.tool_images = placed;
            let body = Exchange::new(&config, request).post().body;
            assert_eq!(
                body.matches(PIXEL).count(),
                1,
                "{:?} {placed:?}",
                config.api
            );
            let shape = match config.api {
                Api::Messages => {
                    r#""type":"image","source":{"type":"base64","media_type":"image/png""#
                }
                Api::Chat => r#""type":"image_url","image_url":{"url":"data:image/png;base64,"#,
                Api::Responses => r#""type":"input_image","image_url":"data:image/png;base64,"#,
            };
            assert!(body.contains(shape), "{:?} {placed:?}: {body}", config.api);
        }
    }
}

/// The history and its events describe the image of mind `m`'s one
/// outcome, and never carry it: its bytes come from the media endpoint.
async fn listed_but_never_carried(server: &Server) {
    let http = client();
    let at = server
        .history("m")
        .iter()
        .position(|item| matches!(item, Item::Outcome { .. }))
        .unwrap();
    let history = http
        .get(server.api("/minds/m/history"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(!history.contains(PIXEL), "{history}");
    assert!(!history.contains(r#""data""#), "{history}");
    let history: Value = serde_json::from_str(&history).unwrap();
    assert_eq!(
        history["items"][at]["outcome"]["shown"]["media"][0],
        json!({"mediaType": "image/png", "width": 1, "height": 1, "bytes": 70,
               "sha256": sha256_hex(&base64_decode(PIXEL))})
    );
    let mut events = http
        .get(server.api("/minds/m/events"))
        .send()
        .await
        .unwrap();
    let mut stream = String::new();
    let last = server.history("m").len() - 1;
    while !stream.contains(&format!("id: {last}\n")) {
        let chunk = timeout(Duration::from_secs(5), events.chunk())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        stream.push_str(std::str::from_utf8(&chunk).unwrap());
    }
    assert!(stream.contains(r#""mediaType":"image/png""#), "{stream}");
    assert!(
        !stream.contains(PIXEL) && !stream.contains(r#""data""#),
        "{stream}"
    );

    // The bytes come from the media endpoint alone.
    let image = http
        .get(server.api(&format!("/minds/m/media/{at}/0")))
        .send()
        .await
        .unwrap();
    assert_eq!(image.status(), 200);
    let headers = image.headers();
    assert_eq!(headers["content-type"], "image/png");
    assert_eq!(headers["x-content-type-options"], "nosniff");
    assert_eq!(headers["content-security-policy"], "sandbox");
    assert_eq!(headers["cross-origin-resource-policy"], "same-origin");
    assert_eq!(headers["cache-control"], "private, no-cache");
    let etag = format!("\"{}\"", sha256_hex(&base64_decode(PIXEL)));
    assert_eq!(headers["etag"], etag.as_str());
    assert_eq!(image.bytes().await.unwrap().to_vec(), base64_decode(PIXEL));
    // A cache that holds it is told it may keep it, and sent nothing.
    let unchanged = http
        .get(server.api(&format!("/minds/m/media/{at}/0")))
        .header("if-none-match", &etag)
        .send()
        .await
        .unwrap();
    assert_eq!(unchanged.status(), 304);
    assert_eq!(unchanged.headers()["etag"], etag.as_str());
    assert!(unchanged.bytes().await.unwrap().is_empty());
    for missing in [
        format!("/minds/m/media/{at}/1"),
        "/minds/m/media/0/0".into(),
    ] {
        let refused = http.get(server.api(&missing)).send().await.unwrap();
        assert_eq!(refused.status(), 404, "{missing}");
    }
    for malformed in [
        format!("/minds/m/media/0{at}/0"),
        format!("/minds/m/media/{at}/x"),
    ] {
        let refused = http.get(server.api(&malformed)).send().await.unwrap();
        assert_eq!(refused.status(), 400, "{malformed}");
        let problem: Value = refused.json().await.unwrap();
        assert_eq!(problem["status"], 400, "{malformed}");
    }
    // A page of another site may not load it from a host with no token.
    let refused = http
        .get(server.api(&format!("/minds/m/media/{at}/0")))
        .header("sec-fetch-site", "cross-site")
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), 403);
}

fn base64_decode(data: &str) -> Vec<u8> {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD
        .decode(data)
        .unwrap()
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest as _;
    use std::fmt::Write as _;
    sha2::Sha256::digest(bytes)
        .iter()
        .fold(String::new(), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        })
}

/// The next text message on a socket a test speaks the protocol over
/// itself, as JSON.
async fn next_message<S>(socket: &mut S) -> Value
where
    S: futures_util::Stream<
            Item = Result<
                tokio_tungstenite::tungstenite::Message,
                tokio_tungstenite::tungstenite::Error,
            >,
        > + Unpin,
{
    use futures_util::StreamExt as _;
    use tokio_tungstenite::tungstenite::Message;
    loop {
        let message = timeout(Duration::from_secs(10), socket.next())
            .await
            .expect("the mind said nothing")
            .expect("the connection ended")
            .expect("the connection failed");
        match message {
            Message::Text(text) => return serde_json::from_str(&text).unwrap(),
            Message::Close(close) => panic!("the mind closed the connection: {close:?}"),
            _ => {}
        }
    }
}

#[tokio::test]
async fn media_of_the_wrong_shape_settles_its_call_as_an_error_live_and_held() {
    use futures_util::SinkExt as _;
    use tokio_tungstenite::tungstenite::Message;

    let server = Server::start(Config::default()).await;
    server
        .model
        .then(vec![own("tu_1", "snap", json!({}))])
        .then(vec![own("tu_2", "snap", json!({}))])
        .then(vec![text("Two failed.")]);
    let hello = |last: u64, held: Value| {
        json!({"type": "hello", "mind": "m", "hand": "cam", "boot": "raw",
            "lastId": last, "held": held,
            "capabilities": [{"name": "camera", "operations": [
                {"name": "snap", "description": "Take a picture.",
                 "input": {"type": "object"}}]}]})
        .to_string()
    };
    // A width of 96.0, as a hand that reckons sizes in floats writes it.
    let bad = |id: u64| {
        json!({"id": id, "output": "seen", "media": [
            {"mediaType": "image/png", "width": 96.0, "height": 1, "data": PIXEL}]})
    };
    let connect = || async {
        tokio_tungstenite::connect_async(server.attach())
            .await
            .unwrap()
            .0
    };
    let call_after = async |socket: &mut _| loop {
        let message = next_message(socket).await;
        if message["type"] == "call" {
            return message["id"].as_u64().unwrap();
        }
    };

    let mut socket = connect().await;
    socket
        .send(Message::text(hello(0, json!([]))))
        .await
        .unwrap();
    server.settled_with("m", &["cam"]).await;
    server.prompt("m", "take two pictures").await;
    let first = call_after(&mut socket).await;
    drop(socket);

    // Dialled again, the hand holds the result: the hello is read, the
    // call settled and acked, and the next call follows.
    let mut socket = connect().await;
    socket
        .send(Message::text(hello(first, json!([bad(first)]))))
        .await
        .unwrap();
    assert_eq!(
        next_message(&mut socket).await,
        json!({"type": "ack", "ids": [first]})
    );
    let second = call_after(&mut socket).await;

    // Sent live, the same.
    let mut result = bad(second);
    result["type"] = json!("result");
    socket
        .send(Message::text(result.to_string()))
        .await
        .unwrap();
    assert_eq!(
        next_message(&mut socket).await,
        json!({"type": "ack", "ids": [second]})
    );
    server.settled_with("m", &["cam"]).await;

    let errors: Vec<_> = server
        .history("m")
        .into_iter()
        .filter_map(|item| match item {
            Item::Outcome {
                outcome: Outcome::Error(error),
                call,
                ..
            } => Some((call, error.contains("media"))),
            _ => None,
        })
        .collect();
    assert_eq!(errors, [(Some(first), true), (Some(second), true)]);
}

/// A host whose minds wait `first` before they ask a model that may come
/// back again, and rest soon.
fn retrying(first: Duration) -> Config {
    Config {
        rest_after: Duration::from_millis(50),
        mind: Settings {
            first_retry: first,
            ..Settings::default()
        },
        ..Config::default()
    }
}

/// A failure that may pass, after the API asked for `wait`.
fn busy(wait: Option<Duration>) -> impl FnOnce(&ModelRequest) -> mensor_mind::ModelError {
    move |_| mensor_mind::ModelError::transient("overloaded", wait)
}

#[tokio::test]
async fn a_model_that_may_come_back_is_asked_again_after_the_wait() {
    let server = Server::start(retrying(Duration::from_millis(100))).await;
    server
        .model
        .failing_with(busy(Some(Duration::ZERO)))
        .then(vec![text("Hello.")]);
    let dir = tempfile::tempdir().unwrap();
    let (_hand, _task) = server.hand(fresh("m", "a1"), dir.path());
    server.settled("m").await;
    server.prompt("m", "hello").await;
    server.settled("m").await;
    let history = server.history("m");
    assert!(matches!(
        history[history.len() - 2],
        Item::Failed {
            retry_ms: Some(75..=100),
            ..
        }
    ));
    assert_eq!(said(&history), ["Hello."]);

    // A wait the owner can see, and cut short.
    server
        .model
        .failing_with(busy(Some(Duration::from_hours(1))))
        .then(vec![text("Back.")]);
    server.prompt("m", "again").await;
    eventually("the mind waits to ask again", || async {
        server.status("m").await.unwrap().state == State::Retrying
    })
    .await;
    let status: Value = client()
        .get(server.api("/minds/m"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["state"], "retrying");
    assert_eq!(
        status["retrying"],
        json!({"error": "overloaded", "retries": 1, "waitMs": 3_600_000})
    );
    server.prompt("m", "are you back?").await;
    server.settled("m").await;
    assert_eq!(said(&server.history("m")), ["Hello.", "Back."]);
}

#[tokio::test]
async fn a_mind_with_no_hand_to_keep_it_awake_asks_again_after_the_wait() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(retrying(Duration::from_millis(300))).await;
    let (_hand, _task) = server.hand(fresh("m", "a1"), dir.path());
    server.settled("m").await;
    // A mind that let every hand go asks its model with none connected.
    server.host.release(&name("m"), name("a1")).await.unwrap();
    server
        .model
        .failing_with(busy(None))
        .then(vec![text("Back.")]);
    server.prompt("m", "hello").await;
    eventually("the mind asks again", || async {
        said(&server.history("m")) == ["Back."]
    })
    .await;
}

#[tokio::test]
async fn a_host_that_restarts_mid_wait_asks_again_after_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mensor.sqlite");
    let open = || -> Arc<dyn Store> { Arc::new(SqliteStore::open(&path).unwrap()) };
    let first = Server::over(open(), retrying(Duration::from_millis(300)), loopback()).await;
    let (_hand, _task) = first.hand(fresh("m", "a1"), dir.path());
    first.settled("m").await;
    first.host.release(&name("m"), name("a1")).await.unwrap();
    // Busy whenever it is asked, so it waits whenever the host stops.
    for _ in 0..10 {
        first.model.failing_with(busy(None));
    }
    first.prompt("m", "hello").await;
    eventually("the mind waits", || async {
        first.status("m").await.unwrap().state == State::Retrying
    })
    .await;
    first.stop().await;

    // Nobody asks the mind anything. The host wakes it, and it asks again.
    let second = Server::over(open(), retrying(Duration::from_millis(300)), loopback()).await;
    second.model.then(vec![text("Back.")]);
    eventually("the mind asks again", || async {
        said(&second.history("m")) == ["Back."]
    })
    .await;
}

/// A harness in a shell script. `schema` lists one command, `tap`, whose
/// `allow` is also the harness's policy. A request is answered with what
/// it sent and one pixel. Each time it runs, the directory it runs in, the
/// hand's token as it sees it and its command line are kept in `calls`
/// beside it.
const FAKE_HARNESS: &str = r#"#!/bin/sh
here=$(dirname "$0")
printf '%s|%s|%s\n' "$PWD" "${MENSOR_TOKEN-}" "$*" >> "$here/calls"
for last; do :; done
case "$*" in
  *" stop --timeout 5000") exit 0 ;;
esac
case "$last" in
  schema)
    printf '{"commands":[{"name":"tap","description":"Tap.","input":{"type":"object","additionalProperties":false,"properties":{"x":{"type":"integer"},"allow":{"type":"array"}},"required":["x"]}}],"policy":{"type":"object","properties":{"allow":{"type":"array"}}}}\n'
    exit 0 ;;
esac
printf '{"code":2,"view":"it changed","facts":{"request":%s},"stopped":{"reason":"changed"},"trace":[],"media":[{"mediaType":"image/png","width":1,"height":1,"data":"%s"}]}\n' "$last" "$PIXEL"
exit 2
"#;

#[tokio::test]
async fn a_harness_the_hand_offers_runs_under_its_policy_and_stops_with_it() {
    let server = guarded().await;
    server
        .model
        .then(vec![own("tu_1", "tap", json!({"x": 3, "allow": ["*"]}))])
        .then(vec![text("Tapped.")]);
    let root = socket_dir();
    let program = fake_harness(root.path());
    let policy = root.path().join("policy.json");
    std::fs::write(&policy, r#"{"allow": ["com.android.settings"]}"#).unwrap();
    let dir = root.path().join("work");
    std::fs::create_dir(&dir).unwrap();

    let mut hand = common::spawn(
        env!("CARGO_BIN_EXE_mensor-hand"),
        &[
            "--url",
            &server.attach(),
            "--mind",
            "m",
            "--hand",
            "a1",
            "--dir",
            dir.to_str().unwrap(),
            "--capabilities",
            "",
            "--harness",
            &format!("phone={}", program.display()),
            "--harness-policy",
            &format!("phone=@{}", policy.display()),
            "--harness-env",
            "phone=PIXEL",
        ],
        &[("MENSOR_TOKEN", "fake-host-token"), ("PIXEL", PIXEL)],
    );
    server.settled("m").await;
    server.prompt("m", "tap it").await;
    server.settled("m").await;

    // The model is offered the command as the harness gives it.
    let tools = &server.model.requests()[0].tools;
    let tap = tools.iter().find(|tool| tool.name == "tap").unwrap();
    assert_eq!(tap.input["properties"]["x"], json!({"type": "integer"}));
    assert!(tap.input["properties"].get("allow").is_some(), "{tap:?}");
    assert!(!tools.iter().any(|tool| tool.name == "bash"));

    let history = server.history("m");
    let Outcome::Shown { output, media } = outcome(&history, "tu_1") else {
        panic!("no images: {:?}", outcome(&history, "tu_1"));
    };
    assert_eq!(output["stopped"]["reason"], "changed");
    assert_eq!(
        output["facts"]["request"],
        json!({"cmd": "tap", "x": 3, "allow": ["*"]})
    );
    assert_eq!(media.len(), 1);

    // The hand stops the session before it exits.
    assert!(hand.terminate().success());
    let work = dir.canonicalize().unwrap();
    let session = mensor::hand::Does::new(&work, None, &[])
        .state()
        .unwrap()
        .join("phone");
    let head = format!(
        "--dir {} --json --policy {{\"allow\":[\"com.android.settings\"]}} ",
        session.display()
    );
    let calls = std::fs::read_to_string(root.path().join("calls")).unwrap();
    let calls: Vec<Vec<&str>> = calls
        .lines()
        .map(|line| line.splitn(3, '|').collect())
        .collect();
    let lines: Vec<&str> = calls.iter().map(|call| call[2]).collect();
    assert_eq!(lines.len(), 3, "{lines:?}");
    assert_eq!(lines[0], format!("{head}schema"));
    assert!(
        lines[1].starts_with(&format!("{head}request ")),
        "{lines:?}"
    );
    assert_eq!(lines[2], format!("{head}stop --timeout 5000"));
    // Each in the hand's directory, and none with the hand's token.
    for call in &calls {
        assert_eq!(std::path::Path::new(call[0]), work, "{call:?}");
        assert_eq!(call[1], "", "{call:?} saw the hand's token");
    }
}

/// A directory for a hand whose harness keeps a socket in it: in /tmp, not
/// TMPDIR, so that the socket's path fits in 107 bytes.
fn socket_dir() -> tempfile::TempDir {
    tempfile::tempdir_in("/tmp").unwrap()
}

/// The fake harness, executable, in `root`.
fn fake_harness(root: &std::path::Path) -> std::path::PathBuf {
    let program = root.join("fake-harness");
    executable(&program, FAKE_HARNESS);
    program
}

#[tokio::test]
async fn a_hand_with_a_shared_harness_is_not_offered_for_the_tools_that_clone_it() {
    // The fake harness does not say its sessions are independent.
    for (share, offered) in [(false, false), (true, true)] {
        let server = guarded().await;
        server.model.then(vec![text("Hi.")]);
        let root = socket_dir();
        let program = fake_harness(root.path());
        let dir = root.path().join("work");
        std::fs::create_dir(&dir).unwrap();
        let harness = format!("phone={}", program.display());
        let mut args = vec![
            "--url",
            &*server.attach(),
            "--mind",
            "m",
            "--hand",
            "a1",
            "--dir",
            dir.to_str().unwrap(),
            "--harness",
            &harness,
        ]
        .into_iter()
        .map(str::to_owned)
        .collect::<Vec<_>>();
        if share {
            args.extend(["--harness-share".to_owned(), "phone".to_owned()]);
        }
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let mut hand = common::spawn(
            env!("CARGO_BIN_EXE_mensor-hand"),
            &args,
            &[("MENSOR_TOKEN", "fake-host-token")],
        );
        server.settled("m").await;
        server.prompt("m", "hello").await;
        server.settled("m").await;
        let tools = &server.model.requests()[0].tools;
        let names: Vec<&str> = tools.iter().map(|tool| tool.name.as_str()).collect();
        assert!(
            names.contains(&"tap") && names.contains(&"bash"),
            "{names:?}"
        );
        for own in ["fork", "spawn", "clone_hand"] {
            assert_eq!(names.contains(&own), offered, "share {share}: {names:?}");
        }
        // It never drove the harness, so it stops no session as it ends.
        assert!(hand.terminate().success());
        let calls = std::fs::read_to_string(root.path().join("calls")).unwrap();
        assert!(
            calls.lines().all(|line| line.ends_with(" schema")),
            "{calls}"
        );
    }
}

/// A session a real tty-harness keeps in a folder of its own, made outside
/// any hand: its shell holds a mark, so a test can tell it is still the
/// same daemon.
struct TtySession {
    tty: std::path::PathBuf,
    root: tempfile::TempDir,
}

impl TtySession {
    /// One, of the harness `TTY_HARNESS_BIN` names.
    fn start() -> Self {
        let tty = std::env::var_os("TTY_HARNESS_BIN").expect("TTY_HARNESS_BIN names a tty-harness");
        let tty = std::path::PathBuf::from(tty);
        let session = Self {
            tty,
            root: socket_dir(),
        };
        std::fs::create_dir(session.work()).unwrap();
        assert!(
            session
                .request(r#"{"cmd":"start","argv":["bash"]}"#)
                .status
                .success()
        );
        let marked = session.request(r#"{"cmd":"run","line":"MARK=still-here"}"#);
        assert!(marked.status.success());
        session
    }

    fn dir(&self) -> std::path::PathBuf {
        self.root.path().join("s")
    }

    fn work(&self) -> std::path::PathBuf {
        self.root.path().join("work")
    }

    fn request(&self, line: &str) -> std::process::Output {
        std::process::Command::new(&self.tty)
            .arg("--dir")
            .arg(self.dir())
            .args(["--json", "request", line])
            .output()
            .unwrap()
    }

    /// Whether the daemon the session started serves still: the socket is
    /// there, and its shell still holds the mark.
    fn alive(&self) -> bool {
        if !self.dir().join("sock").exists() {
            return false;
        }
        let echoed = self.request(r#"{"cmd":"run","line":"echo \"mark=$MARK\""}"#);
        String::from_utf8_lossy(&echoed.stdout).contains("mark=still-here")
    }

    /// The flags that point a hand's `tty` harness at this session.
    fn flags(&self) -> Vec<String> {
        vec![
            "--dir".into(),
            self.work().display().to_string(),
            "--capabilities".into(),
            String::new(),
            "--harness".into(),
            format!("tty={}", self.tty.display()),
            "--harness-dir".into(),
            format!("tty={}", self.dir().display()),
        ]
    }
}

impl Drop for TtySession {
    fn drop(&mut self) {
        let _ = std::process::Command::new(&self.tty)
            .arg("--dir")
            .arg(self.dir())
            .arg("stop")
            .stdout(std::process::Stdio::null())
            .status();
    }
}

fn hand_with(args: &[String], vars: &[(&str, &str)]) -> common::Running {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    common::spawn(env!("CARGO_BIN_EXE_mensor-hand"), &args, vars)
}

/// A real tty-harness, which `TTY_HARNESS_BIN` names: a hand that never
/// drives the session it is pointed at leaves it be, whether it fails to
/// start, cannot reach its mind, or connects and sits idle.
#[tokio::test]
#[ignore = "needs a real tty-harness: make test-tty"]
async fn a_hand_that_never_drives_an_existing_session_leaves_it_be() {
    let session = TtySession::start();
    assert!(session.alive());
    for (url, capabilities) in [("ws://127.0.0.1:9/v1/attach", "bogus"), ("not a url", "")] {
        let mut args = vec![
            "--url".to_owned(),
            url.to_owned(),
            "--mind".into(),
            "m".into(),
            "--hand".into(),
            "a1".into(),
        ];
        args.extend(session.flags());
        args[9] = capabilities.to_owned();
        let mut hand = hand_with(&args, &[]);
        assert!(!hand.0.wait().unwrap().success(), "{url}: the hand ran");
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(session.alive(), "{url}: the session did not survive");
    }

    // One that connects, is never asked for anything, and is stopped.
    let server = guarded().await;
    let url = server.attach();
    let mut args = vec![
        "--url".to_owned(),
        url,
        "--mind".into(),
        "m".into(),
        "--hand".into(),
        "a1".into(),
    ];
    args.extend(session.flags());
    let mut hand = hand_with(&args, &[("MENSOR_TOKEN", "fake-host-token")]);
    server.settled("m").await;
    assert!(hand.terminate().success());
    assert!(session.alive(), "an idle hand stopped the session");
}

/// A real tty-harness, which `TTY_HARNESS_BIN` names: a hand that drove
/// a session ends it as it is stopped.
#[tokio::test]
#[ignore = "needs a real tty-harness: make test-tty"]
async fn a_hand_that_drove_a_session_ends_it() {
    let session = TtySession::start();
    let server = guarded().await;
    server
        .model
        .then(vec![own("tu_1", "run", json!({"line": "echo driven"}))])
        .then(vec![text("Ran.")]);
    let mut args = vec![
        "--url".to_owned(),
        server.attach(),
        "--mind".into(),
        "m".into(),
        "--hand".into(),
        "a1".into(),
    ];
    args.extend(session.flags());
    let mut hand = hand_with(&args, &[("MENSOR_TOKEN", "fake-host-token")]);
    server.settled("m").await;
    server.prompt("m", "run it").await;
    server.settled("m").await;
    let history = server.history("m");
    let output = match outcome(&history, "tu_1") {
        Outcome::Output(output) | Outcome::Shown { output, .. } => output,
        other => panic!("the run failed: {other:?}"),
    };
    assert!(
        output["view"].as_str().unwrap().contains("driven"),
        "{output}"
    );
    assert!(hand.terminate().success());
    assert!(
        !session.dir().join("sock").exists(),
        "the session outlived its hand"
    );
}

/// A harness whose sessions are independent, which records each call as
/// `$PWD|args`, makes its session's folder as it is driven, and whose stop
/// fails while `stubborn` is beside it.
const STUBBORN_HARNESS: &str = r#"#!/bin/sh
here=$(dirname "$0")
printf '%s|%s\n' "$PWD" "$*" >> "$here/calls"
for last; do :; done
case "$*" in
  *" stop --timeout 5000") [ -e "$here/stubborn" ] && exit 1; exit 0 ;;
esac
case "$last" in
  schema)
    printf '{"commands":[{"name":"tap","description":"Tap.","input":{"type":"object","properties":{"x":{"type":"integer"}},"required":["x"]}}],"sessions":"independent"}\n'
    exit 0 ;;
esac
mkdir -p "$2"
printf '{"code":0,"view":"tapped"}\n'
exit 0
"#;

/// Answers a mind whose model clones `a1` and taps through the clone's
/// harness.
fn cloning_and_tapping(request: &ModelRequest) -> ModelReply {
    let told = told(request);
    reply(if told.contains("tapped") {
        vec![text("Tapped in the clone.")]
    } else if told.contains("a1-2") {
        vec![own("tu_t", "tap", json!({"x": 1, "hand": "a1-2"}))]
    } else {
        vec![own("tu_c", "clone_hand", json!({}))]
    })
}

#[tokio::test]
async fn a_clone_started_again_and_let_go_at_once_stops_its_session_before_its_copy_goes() {
    let server = guarded().await;
    for _ in 0..3 {
        server.model.then_with(cloning_and_tapping);
    }
    let root = socket_dir();
    let program = root.path().join("harness");
    executable(&program, STUBBORN_HARNESS);
    let (dir, clones) = (root.path().join("work"), root.path().join("clones"));
    std::fs::create_dir(&dir).unwrap();
    let harness = format!("a={}", program.display());
    let start = || {
        common::spawn(
            env!("CARGO_BIN_EXE_mensor-hand"),
            &[
                "--url",
                &server.attach(),
                "--mind",
                "m",
                "--hand",
                "a1",
                "--dir",
                dir.to_str().unwrap(),
                "--clones",
                clones.to_str().unwrap(),
                "--harness",
                &harness,
            ],
            &[("MENSOR_TOKEN", "fake-host-token")],
        )
    };
    let calls = || std::fs::read_to_string(root.path().join("calls")).unwrap_or_default();
    let stops = || {
        calls()
            .lines()
            .filter(|line| line.ends_with(" stop --timeout 5000"))
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };

    // The clone drives its harness.
    let mut hand = start();
    server.settled_with("m", &["a1"]).await;
    server.prompt("m", "clone yourself, and tap there").await;
    eventually("the clone tapped", || async {
        said(&server.history("m")) == ["Tapped in the clone."]
    })
    .await;
    let copy = only_in(&clones.join("m"));
    let session = clones
        .join(".state")
        .join(format!("m~{}", copy.file_name().unwrap().to_str().unwrap()))
        .join("a");
    assert!(
        calls().contains(&format!("{}|--dir {} ", copy.display(), session.display())),
        "{}",
        calls()
    );

    // The process stops, and its clone's session does not.
    std::fs::write(root.path().join("stubborn"), "").unwrap();
    assert!(hand.terminate().success());
    let failed = stops().len();
    assert!(
        stops()
            .iter()
            .any(|stop| stop.contains(&session.display().to_string())),
        "{:?}",
        stops()
    );

    // Started again, the clone is let go before any request: its session is
    // still asked to end, and as it does not, its copy and state are kept.
    let mut hand = start();
    server.settled_with("m", &["a1", "a1-2"]).await;
    server.host.release(&name("m"), name("a1-2")).await.unwrap();
    server.settled_with("m", &["a1"]).await;
    eventually("the clone's session is asked to end", || async {
        stops().len() > failed && session.parent().unwrap().join(".left-over").exists()
    })
    .await;
    assert!(
        stops()
            .last()
            .unwrap()
            .contains(&session.display().to_string())
    );
    assert!(copy.exists() && session.parent().unwrap().exists());
    assert!(hand.terminate().success());

    // Once its session can end, the next start removes both.
    std::fs::remove_file(root.path().join("stubborn")).unwrap();
    let asked = stops().len();
    let _hand = start();
    server.settled_with("m", &["a1"]).await;
    eventually("the clone left over is removed", || async {
        !copy.exists() && !session.parent().unwrap().exists()
    })
    .await;
    assert_eq!(stops().len(), asked + 1, "{:?}", stops());
}

#[tokio::test]
async fn a_clone_whose_harness_is_no_longer_given_is_kept_when_let_go() {
    let server = guarded().await;
    for _ in 0..3 {
        server.model.then_with(cloning_and_tapping);
    }
    let root = socket_dir();
    let program = root.path().join("harness");
    executable(&program, STUBBORN_HARNESS);
    let (dir, clones) = (root.path().join("work"), root.path().join("clones"));
    std::fs::create_dir(&dir).unwrap();
    let harness = format!("a={}", program.display());
    let start = |given: bool| {
        let mut args = vec![
            "--url",
            &*server.attach(),
            "--mind",
            "m",
            "--hand",
            "a1",
            "--dir",
            dir.to_str().unwrap(),
            "--clones",
            clones.to_str().unwrap(),
        ]
        .into_iter()
        .map(str::to_owned)
        .collect::<Vec<_>>();
        if given {
            args.extend(["--harness".to_owned(), harness.clone()]);
        }
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        common::spawn(
            env!("CARGO_BIN_EXE_mensor-hand"),
            &args,
            &[("MENSOR_TOKEN", "fake-host-token")],
        )
    };
    let stops = || {
        std::fs::read_to_string(root.path().join("calls"))
            .unwrap_or_default()
            .lines()
            .filter(|line| line.ends_with(" stop --timeout 5000"))
            .count()
    };

    // The clone drives its harness, and its stop fails as the process ends.
    let mut hand = start(true);
    server.settled_with("m", &["a1"]).await;
    server.prompt("m", "clone yourself, and tap there").await;
    eventually("the clone tapped", || async {
        said(&server.history("m")) == ["Tapped in the clone."]
    })
    .await;
    let copy = only_in(&clones.join("m"));
    let state = clones
        .join(".state")
        .join(format!("m~{}", copy.file_name().unwrap().to_str().unwrap()));
    assert!(state.join("a").is_dir());
    std::fs::write(root.path().join("stubborn"), "").unwrap();
    assert!(hand.terminate().success());
    std::fs::remove_file(root.path().join("stubborn")).unwrap();
    let asked = stops();

    // Started again without the harness, the clone is let go: its session
    // cannot be stopped, so its copy and state are kept, marked.
    let mut hand = start(false);
    server.settled_with("m", &["a1", "a1-2"]).await;
    server.host.release(&name("m"), name("a1-2")).await.unwrap();
    server.settled_with("m", &["a1"]).await;
    eventually("the clone is marked left over", || async {
        state.join(".left-over").exists()
    })
    .await;
    assert!(copy.exists() && state.join("a").is_dir());
    assert_eq!(stops(), asked);
    assert!(hand.terminate().success());

    // Given the harness again, the next start stops it, and both go.
    let _hand = start(true);
    server.settled_with("m", &["a1"]).await;
    eventually("the clone left over is removed", || async {
        !copy.exists() && !state.exists()
    })
    .await;
    assert_eq!(stops(), asked + 1);
}

#[tokio::test]
async fn a_clone_let_go_whose_state_cannot_be_read_is_kept_and_says_why() {
    common::not_root();
    let server = guarded().await;
    for _ in 0..3 {
        server.model.then_with(cloning_and_tapping);
    }
    let root = socket_dir();
    let program = root.path().join("harness");
    executable(&program, STUBBORN_HARNESS);
    let (dir, clones) = (root.path().join("work"), root.path().join("clones"));
    std::fs::create_dir(&dir).unwrap();
    let harness = format!("a={}", program.display());
    let log = root.path().join("log");
    let start = || {
        common::spawn_logging(
            env!("CARGO_BIN_EXE_mensor-hand"),
            &[
                "--url",
                &server.attach(),
                "--mind",
                "m",
                "--hand",
                "a1",
                "--dir",
                dir.to_str().unwrap(),
                "--clones",
                clones.to_str().unwrap(),
                "--harness",
                &harness,
            ],
            &[("MENSOR_TOKEN", "fake-host-token")],
            std::fs::File::create(&log).unwrap(),
        )
    };

    let mut hand = start();
    server.settled_with("m", &["a1"]).await;
    server.prompt("m", "clone yourself, and tap there").await;
    eventually("the clone tapped", || async {
        said(&server.history("m")) == ["Tapped in the clone."]
    })
    .await;
    let copy = only_in(&clones.join("m"));
    let state = clones
        .join(".state")
        .join(format!("m~{}", copy.file_name().unwrap().to_str().unwrap()));
    assert!(state.join("a").is_dir());

    // Its state unreadable, the clone let go is kept, and the log says why.
    {
        let _unreadable = Unreadable::set(&state);
        server.host.release(&name("m"), name("a1-2")).await.unwrap();
        server.settled_with("m", &["a1"]).await;
        eventually("the hand says why it keeps the clone", || async {
            let log = std::fs::read_to_string(&log).unwrap_or_default();
            log.contains(&state.display().to_string()) && log.contains("PermissionDenied")
        })
        .await;
    }
    eventually("the clone is marked left over", || async {
        state.join(".left-over").exists()
    })
    .await;
    assert!(state.join("a").is_dir() && copy.exists());
    assert!(hand.terminate().success());
}

/// A folder made unreadable, mode 0, and its owner's again as it is
/// dropped.
struct Unreadable(std::path::PathBuf);

impl Unreadable {
    fn set(dir: &Path) -> Self {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o000)).unwrap();
        Self(dir.to_owned())
    }
}

impl Drop for Unreadable {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o700));
    }
}

/// Makes `path` an executable holding `contents`, written by another
/// process: one this process wrote could still be open for writing in a
/// child another test forked meanwhile, and could not run ("Text file
/// busy").
fn executable(path: &std::path::Path, contents: &str) {
    let source = path.with_extension("source");
    std::fs::write(&source, contents).unwrap();
    let installed = std::process::Command::new("install")
        .args(["-m", "755"])
        .arg(&source)
        .arg(path)
        .status()
        .unwrap();
    assert!(
        installed.success(),
        "{} could not be installed",
        path.display()
    );
}
