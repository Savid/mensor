//! An object driven as a host drives it, over storage that outlives it.

use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use mensor_hand::{Capabilities, Core, FileSystem, Files, FsFuture};
use mensor_mind::{
    Block, Content, Item, MindSettings, ModelError, ModelReply, ModelRequest, Outcome, Settings,
    State, Stop, Usage,
};
use mensor_object::{
    LOCAL, MAX_OUTPUT, MemoryStorage, Model, Object, Outgoing, PromptError, Storage, StorageError,
    Stored, Work, rows, step,
};
use mensor_protocol::{
    CallResult, CapabilityDecl, FromMind, Hello, Name, OperationDecl, Refusal, Reply,
};
use serde_json::{Value, json};

/// Runs a future whose every await is ready at once, as all are here.
fn now<F: Future>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future);
    let mut context = Context::from_waker(Waker::noop());
    loop {
        if let Poll::Ready(output) = future.as_mut().poll(&mut context) {
            return output;
        }
    }
}

/// A model that answers from a script and remembers what it was asked.
#[derive(Default)]
struct Script {
    replies: RefCell<VecDeque<Result<ModelReply, ModelError>>>,
    requests: RefCell<Vec<ModelRequest>>,
}

impl Script {
    fn then(&self, content: Vec<Block>) -> &Self {
        let uses_tools = content
            .iter()
            .any(|block| matches!(block, Block::ToolUse { .. }));
        self.replies.borrow_mut().push_back(Ok(ModelReply {
            model: None,
            content,
            stop: if uses_tools {
                Stop::ToolUse
            } else {
                Stop::EndTurn
            },
            usage: Usage::default(),
        }));
        self
    }

    fn fails(&self, error: ModelError) -> &Self {
        self.replies.borrow_mut().push_back(Err(error));
        self
    }

    fn asked(&self) -> usize {
        self.requests.borrow().len()
    }
}

impl Model for Script {
    async fn ask(&self, request: &ModelRequest) -> Result<ModelReply, ModelError> {
        self.requests.borrow_mut().push(request.clone());
        self.replies
            .borrow_mut()
            .pop_front()
            .unwrap_or_else(|| Err(ModelError::new("the script has no reply left")))
    }
}

/// Files as rows in memory. Its clones share the rows.
#[derive(Clone, Default)]
struct Rows(Arc<Mutex<BTreeMap<String, Vec<u8>>>>);

impl Rows {
    fn text(&self, path: &str) -> Option<String> {
        let rows = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        rows.get(path)
            .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
    }
}

impl FileSystem for Rows {
    fn read(&self, path: &str) -> FsFuture<'_, Vec<u8>> {
        let found = rows::key(path).and_then(|key| {
            let rows = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            rows.get(&key).cloned().ok_or("no such file".into())
        });
        Box::pin(async move { found })
    }

    fn write(&self, path: &str, content: Vec<u8>) -> FsFuture<'_, ()> {
        let wrote = rows::key(path).map(|key| {
            let mut rows = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            rows.insert(key, content);
        });
        Box::pin(async move { wrote })
    }

    fn list(&self, path: &str) -> FsFuture<'_, Vec<String>> {
        let listed = rows::key(path).and_then(|directory| {
            let rows = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            rows::children(&directory, rows.keys().map(String::as_str))
                .ok_or("no such directory".into())
        });
        Box::pin(async move { listed })
    }
}

/// What a host holds: the storage and files that last, and the object and
/// model of this run.
struct Host {
    storage: MemoryStorage,
    files: Rows,
    capabilities: Capabilities,
    model: Script,
    object: RefCell<Object<MemoryStorage>>,
    boots: u32,
}

impl Host {
    fn new() -> Self {
        let storage = MemoryStorage::new();
        let files = Rows::default();
        Self::over(storage, files, 1, &[])
    }

    /// Opens what `storage` holds, with `connected` hands connected still, or
    /// starts it.
    fn over(storage: MemoryStorage, files: Rows, boots: u32, connected: &[(Name, u64)]) -> Self {
        let capabilities = Capabilities::new().with(Files::new(files.clone()));
        // As the worker gives it: none of the mind's own tools.
        let settings = Settings {
            own: MindSettings {
                system: Some("Be brief.".into()),
                ..MindSettings::default()
            },
            compact_at: Some(100),
            tools: Vec::new(),
            ..Settings::default()
        };
        let declared = capabilities.declare();
        let opened = Object::open(
            declared.clone(),
            connected,
            settings.clone(),
            storage.clone(),
        );
        let object = opened.unwrap().unwrap_or_else(|| {
            let name = Name::new("a1").unwrap();
            let boot = format!("boot-{boots}");
            let made = MindSettings::default();
            Object::start(name, boot, made, declared, settings, storage.clone()).unwrap()
        });
        Self {
            storage,
            files,
            capabilities,
            model: Script::default(),
            object: RefCell::new(object),
            boots,
        }
    }

    /// The object stops where it is, and is opened again over what it
    /// stored. No other hand is connected any more.
    fn reopened(self) -> Self {
        self.reopened_with(&[])
    }

    /// As [`reopened`](Self::reopened), but the connections of these hands
    /// stayed open.
    fn reopened_with(self, connected: &[(Name, u64)]) -> Self {
        Self::over(self.storage, self.files, self.boots + 1, connected)
    }

    fn prompt(&self, text: &str) {
        self.object.borrow_mut().prompt(None, text.into()).unwrap();
    }

    /// Does work until none is left.
    fn run(&self) {
        while now(step(&self.object, &self.capabilities, &self.model)).unwrap() {}
    }

    fn items(&self) -> Vec<Item> {
        self.object.borrow().read(0, usize::MAX).unwrap()
    }

    fn state(&self) -> State {
        self.object.borrow().state()
    }
}

fn uses(id: &str, name: &str, input: Value) -> Block {
    Block::ToolUse {
        id: id.into(),
        name: name.into(),
        input,
    }
}

fn says(text: &str) -> Block {
    Block::Text { text: text.into() }
}

fn kinds(items: &[Item]) -> Vec<&'static str> {
    items.iter().map(Item::kind).collect()
}

fn outcome<'a>(items: &'a [Item], of: &str) -> &'a Outcome {
    items
        .iter()
        .find_map(|item| match item {
            Item::Outcome {
                tool_use, outcome, ..
            } if tool_use == of => Some(outcome),
            _ => None,
        })
        .unwrap_or_else(|| panic!("{of} has no outcome"))
}

/// The text of every tool result in a request, with whether it is an error.
fn told(request: &ModelRequest) -> Vec<(String, bool)> {
    request
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|content| match content {
            Content::ToolResult { text, error, .. } => Some((text.clone(), *error)),
            _ => None,
        })
        .collect()
}

#[test]
fn a_prompt_is_answered_through_the_hand() {
    let host = Host::new();
    host.model
        .then(vec![uses(
            "tu_1",
            "write",
            json!({"path": "notes/haiku.txt", "content": "an old pond\n"}),
        )])
        .then(vec![says("Written.")]);

    host.prompt("Write a haiku to notes/haiku.txt.");
    assert_eq!(host.state(), State::Thinking);
    host.run();

    assert_eq!(host.state(), State::Idle);
    assert_eq!(
        kinds(&host.items()),
        ["attached", "prompt", "step", "call", "outcome", "step"]
    );
    assert_eq!(
        host.files.text("notes/haiku.txt").as_deref(),
        Some("an old pond\n")
    );
    assert_eq!(
        outcome(&host.items(), "tu_1"),
        &Outcome::Output(json!("wrote 12 bytes to notes/haiku.txt"))
    );

    // The model was offered the hand's operations as tools, with the
    // system prompt, and was told how its call ended.
    let requests = host.model.requests.borrow();
    let tools: Vec<_> = requests[0]
        .tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect();
    assert_eq!(tools, ["read", "write", "edit", "list"]);
    assert_eq!(requests[0].system.as_deref(), Some("Be brief."));
    assert_eq!(
        told(&requests[1]),
        [("wrote 12 bytes to notes/haiku.txt".to_owned(), false)]
    );

    // Everything in memory is also stored.
    assert_eq!(host.storage.stored().items, host.items());
}

#[test]
fn an_object_opened_again_is_the_same_hand_and_stores_nothing_new() {
    let host = Host::new();
    host.model.then(vec![says("Hello.")]);
    host.prompt("Say hello.");
    host.run();
    let before = host.storage.stored();

    let host = host.reopened();
    assert_eq!(host.state(), State::Idle);
    assert!(!host.object.borrow().has_work());
    assert_eq!(host.storage.stored(), before);
    assert_eq!(kinds(&host.items()), ["attached", "prompt", "step"]);
}

#[test]
fn nothing_opens_where_no_mind_has_started() {
    let storage = MemoryStorage::new();
    let opened = Object::open(Vec::new(), &[], Settings::default(), storage.clone()).unwrap();
    assert!(opened.is_none());
    assert_eq!(storage.stored().items, []);

    let host = Host::over(storage.clone(), Rows::default(), 1, &[]);
    host.prompt("Say hello.");
    let opened = Object::open(Vec::new(), &[], Settings::default(), storage)
        .unwrap()
        .unwrap();
    assert_eq!(opened.name().as_str(), "a1");
    assert_eq!(opened.read(0, usize::MAX).unwrap(), host.items());
}

#[test]
fn an_object_that_stops_while_the_model_is_asked_asks_again() {
    let host = Host::new();
    host.prompt("Say hello.");
    // The host takes the request, and stops before any answer.
    assert!(matches!(
        host.object.borrow_mut().take(),
        Some(Work::Ask(_))
    ));
    let stored = host.storage.stored().items.len();

    let host = host.reopened();
    assert_eq!(host.storage.stored().items.len(), stored);
    host.model.then(vec![says("Hello.")]);
    host.run();

    assert_eq!(host.model.asked(), 1);
    assert_eq!(kinds(&host.items()), ["attached", "prompt", "step"]);
    assert_eq!(host.state(), State::Idle);
}

#[test]
fn a_call_that_was_running_when_the_object_stopped_is_lost_and_never_run_again() {
    let host = Host::new();
    host.model.then(vec![uses(
        "tu_1",
        "write",
        json!({"path": "a.txt", "content": "one"}),
    )]);
    host.prompt("Write a.txt.");
    assert!(now(step(&host.object, &host.capabilities, &host.model)).unwrap());
    // The host takes the call, and stops before it reports how it ended.
    assert!(matches!(
        host.object.borrow_mut().take(),
        Some(Work::Call(call)) if call.id == 1
    ));

    let host = host.reopened();
    let items = host.items();
    assert_eq!(
        kinds(&items),
        ["attached", "prompt", "step", "call", "outcome"]
    );
    let Outcome::Error(error) = outcome(&items, "tu_1") else {
        panic!("the call should have ended as an error");
    };
    assert!(error.contains("its outcome is unknown"), "{error}");

    // The call is not offered again: the model is asked what to do next.
    host.model.then(vec![says("I will check before I retry.")]);
    host.run();
    assert_eq!(host.files.text("a.txt"), None);
    let requests = host.model.requests.borrow();
    assert_eq!(requests.len(), 1);
    assert!(matches!(&told(&requests[0])[..], [(_, true)]));
    assert_eq!(host.state(), State::Idle);
}

#[test]
fn a_prompt_mid_turn_drops_a_call_the_host_has_not_taken() {
    let host = Host::new();
    host.model
        .then(vec![uses(
            "tu_1",
            "write",
            json!({"path": "a.txt", "content": "x"}),
        )])
        .then(vec![says("Done.")]);
    // Counted from what the model read, the request stays short of a
    // summary.
    if let Some(Ok(reply)) = host.model.replies.borrow_mut().front_mut() {
        reply.usage.input = 20;
    }
    host.prompt("Write a.txt.");
    assert!(now(step(&host.object, &host.capabilities, &host.model)).unwrap());

    // The model has asked for a write, queued for the host. A second prompt
    // arrives before the host takes it: the write never starts.
    host.prompt("Stop.");
    assert_eq!(host.state(), State::Thinking);
    host.run();

    assert_eq!(host.files.text("a.txt"), None);
    assert!(
        matches!(outcome(&host.items(), "tu_1"), Outcome::NotRun(why) if why.contains("newer prompt")),
        "{:?}",
        outcome(&host.items(), "tu_1")
    );
    let requests = host.model.requests.borrow();
    assert_eq!(requests.len(), 2);
    let last = requests[1].messages.last().unwrap();
    assert!(
        last.content
            .iter()
            .any(|content| matches!(content, Content::Text(text) if text == "Stop.")),
        "{last:?}"
    );
    drop(requests);
    assert_eq!(host.state(), State::Idle);

    // The hand forgot the call: opened again, it holds nothing to settle.
    let length = host.items().len();
    let host = host.reopened();
    assert_eq!(host.items().len(), length);
}

#[test]
fn a_call_the_host_took_runs_on_after_a_prompt() {
    let host = Host::new();
    host.model
        .then(vec![uses(
            "tu_1",
            "write",
            json!({"path": "notes/kept.txt", "content": "kept\n"}),
        )])
        .then(vec![says("Written, and noted.")]);
    host.prompt("Write notes/kept.txt.");
    assert!(now(step(&host.object, &host.capabilities, &host.model)).unwrap());

    // The host takes the write and is running it when the prompt arrives.
    let Some(Work::Call(call)) = host.object.borrow_mut().take() else {
        panic!("the host has no call to take");
    };
    host.prompt("Also: be quick.");
    assert_eq!(host.state(), State::Working);
    let capability = host.capabilities.get(&call.capability).unwrap();
    let reply = now(capability.call(&call.operation, call.input));
    host.object.borrow_mut().finished(call.id, reply).unwrap();
    host.run();

    assert_eq!(host.files.text("notes/kept.txt").as_deref(), Some("kept\n"));
    assert!(matches!(outcome(&host.items(), "tu_1"), Outcome::Output(_)));
    assert_eq!(host.model.asked(), 2);
    assert_eq!(host.state(), State::Idle);
}

#[test]
fn a_prompt_abandons_the_request_the_host_is_asking() {
    let host = Host::new();
    host.model.then(vec![says("Hello again.")]);
    host.prompt("Say hello.");
    let Some(Work::Ask(old)) = host.object.borrow_mut().take() else {
        panic!("the host has no request to take");
    };
    assert!(host.object.borrow().wants(old.seen));
    assert!(!host.object.borrow().abandoned());

    // A prompt arrives while the host asks: the request answers nobody, so
    // the host may stop it, and tells nobody what it writes.
    host.prompt("Say it twice.");
    assert!(host.object.borrow().abandoned());
    assert!(!host.object.borrow().wants(old.seen));

    // Its answer, if it comes anyway, is dropped.
    let stale = ModelReply {
        model: None,
        content: vec![says("STALE")],
        stop: Stop::EndTurn,
        usage: Usage::default(),
    };
    host.object
        .borrow_mut()
        .replied(old.seen, Ok(stale))
        .unwrap();
    assert!(!kinds(&host.items()).contains(&"step"));
    host.run();
    assert_eq!(host.model.asked(), 1);
    let items = host.items();
    let steps: Vec<&Item> = (items.iter())
        .filter(|item| matches!(item, Item::Step { .. }))
        .collect();
    assert_eq!(steps.len(), 1);
    assert!(!format!("{steps:?}").contains("STALE"));
    assert!(!host.object.borrow().abandoned());
}

#[test]
fn a_model_that_may_come_back_is_asked_again_once_the_host_has_waited() {
    let host = Host::new();
    let busy = ModelError::transient("the model answered 529", Some(Duration::from_mins(10)));
    host.model.fails(busy);
    host.prompt("Say hello.");
    host.run();
    assert_eq!(host.state(), State::Retrying);
    assert_eq!(
        host.object.borrow().retrying(),
        Some(Duration::from_mins(10))
    );

    // Opened again mid-wait, it waits the whole time again.
    let host = host.reopened();
    assert_eq!(
        host.object.borrow().retrying(),
        Some(Duration::from_mins(10))
    );
    assert!(!host.object.borrow().has_work());
    host.model.then(vec![says("Hello.")]);
    host.object.borrow_mut().retry().unwrap();
    host.run();
    assert_eq!(
        kinds(&host.items()),
        ["attached", "prompt", "failed", "step"]
    );
    assert_eq!(host.object.borrow().retrying(), None);
}

#[test]
fn a_prompt_before_the_host_asks_replaces_the_request_it_had_not_taken() {
    let host = Host::new();
    host.prompt("Say hello.");
    host.prompt("In French.");
    let Some(Work::Ask(request)) = host.object.borrow_mut().take() else {
        panic!("the model should be asked");
    };
    assert_eq!(request.seen, 3, "with both prompts in view");
    assert!(!host.object.borrow().has_work());
}

#[test]
fn an_interrupt_ends_the_turn_whatever_the_host_was_doing() {
    // While the model is asked.
    let host = Host::new();
    host.prompt("Write a long essay.");
    let Some(Work::Ask(request)) = host.object.borrow_mut().take() else {
        panic!("the model should be asked");
    };
    host.object.borrow_mut().interrupt().unwrap();
    assert_eq!(host.state(), State::Idle);
    assert_eq!(kinds(&host.items()), ["attached", "prompt", "paused"]);
    assert!(host.object.borrow().abandoned());
    assert!(!host.object.borrow().wants(request.seen));
    // The answer comes anyway, and changes nothing.
    let late = ModelReply {
        model: None,
        content: vec![says("Once upon a time")],
        stop: Stop::EndTurn,
        usage: Usage::default(),
    };
    let mut object = host.object.borrow_mut();
    object.replied(request.seen, Ok(late)).unwrap();
    assert_eq!(object.length(), 3);
    assert!(!object.has_work());
    drop(object);

    // Before the host has asked the model at all.
    let host = Host::new();
    host.prompt("Write a long essay.");
    host.object.borrow_mut().interrupt().unwrap();
    assert!(!host.object.borrow().has_work());
    host.run();
    assert_eq!(host.model.asked(), 0);

    // While a call waits to run: it never does.
    let host = Host::new();
    host.model.then(vec![uses(
        "tu_1",
        "write",
        json!({"path": "a.txt", "content": "one"}),
    )]);
    host.prompt("Write a.txt.");
    assert!(now(step(&host.object, &host.capabilities, &host.model)).unwrap());
    host.object.borrow_mut().interrupt().unwrap();
    host.run();
    assert_eq!(host.files.text("a.txt"), None);
    assert_eq!(host.model.asked(), 1);
    assert_eq!(host.state(), State::Idle);
    let items = host.items();
    assert_eq!(
        kinds(&items),
        ["attached", "prompt", "step", "call", "paused", "outcome"]
    );
    assert_eq!(outcome(&items, "tu_1"), &Outcome::Error("cancelled".into()));

    // The next prompt starts a turn that reads how the last one ended.
    host.model.then(vec![says("Stopped, as you asked.")]);
    host.prompt("Never mind.");
    host.run();
    assert_eq!(host.state(), State::Idle);
    assert!(matches!(
        &told(&host.model.requests.borrow()[1])[..],
        [(_, true)]
    ));
}

#[test]
fn a_conversation_that_grew_too_long_carries_on_from_a_summary() {
    let host = Host::new();
    host.model.replies.borrow_mut().push_back(Ok(ModelReply {
        model: None,
        content: vec![says("hi")],
        stop: Stop::EndTurn,
        usage: Usage {
            input: 95,
            output: 5,
            ..Usage::default()
        },
    }));
    host.model
        .then(vec![says("We greeted each other.")])
        .then(vec![says("Paris.")]);
    let keyed = |host: &Host, text: &str| {
        let mut object = host.object.borrow_mut();
        object.prompt(Some("k1".into()), text.into())
    };
    assert_eq!(keyed(&host, "hello"), Ok(false));
    host.run();
    host.prompt("What is the capital of France?");
    host.run();

    assert_eq!(
        kinds(&host.items()),
        ["attached", "prompt", "step", "prompt", "summary", "step"]
    );
    let requests = host.model.requests.borrow();
    assert!(requests[1].text_only);
    assert_eq!(requests[2].messages.len(), 1);
    drop(requests);

    // The summary is where the object starts when it is opened again: it
    // holds the end of its history, and its storage the whole.
    let host = host.reopened();
    assert_eq!(host.object.borrow().length(), 6);
    assert_eq!(host.items().len(), 6);
    host.model.then(vec![says("Lyon is not.")]);
    host.prompt("And Lyon?");
    host.run();
    assert_eq!(host.model.requests.borrow()[0].messages.len(), 3);

    // A key from before the summary is still the prompt it was.
    assert_eq!(keyed(&host, "hello"), Ok(true));
    assert!(matches!(
        keyed(&host, "goodbye"),
        Err(PromptError::Conflict(_))
    ));
    assert_eq!(host.items().len(), 8);
}

/// What the hand `laptop`, which runs commands, says when it connects, having
/// read `last_id` and running every call up to it.
fn laptop(last_id: u64) -> Hello {
    Hello {
        hand: Name::new("laptop").unwrap(),
        boot: "boot-laptop".into(),
        last_id,
        running: (1..=last_id).collect(),
        held: Vec::new(),
        capabilities: vec![CapabilityDecl {
            name: "commands".into(),
            operations: vec![OperationDecl {
                name: "bash".into(),
                description: "Runs a command.".into(),
                input: json!({"type": "object"}),
            }],
        }],
    }
}

/// A host whose mind has asked `laptop`, which dialled in, to run a command.
fn running_on_the_laptop() -> Host {
    let host = Host::new();
    let joined = host.object.borrow_mut().attach(laptop(0));
    assert_eq!(joined, Ok(Ok(())));
    host.model.then(vec![uses("tu_1", "bash", json!({}))]);
    host.prompt("Run it.");
    host.run();
    host
}

/// The ids of the calls the object has for `laptop`, and of the results it acks.
fn sent(host: &Host) -> (Vec<u64>, Vec<u64>) {
    let (mut calls, mut acks) = (Vec::new(), Vec::new());
    for (hand, outgoing) in host.object.borrow_mut().outgoing() {
        assert_eq!(hand.as_str(), "laptop");
        match outgoing {
            Outgoing::Message(FromMind::Call(call)) => calls.push(call.id),
            Outgoing::Message(FromMind::Ack { ids }) => acks.extend(ids),
            other => panic!("{other:?}"),
        }
    }
    (calls, acks)
}

fn finish(host: &Host, id: u64) {
    let reply = Reply::Output(json!("done"));
    let (hand, result) = (laptop(0).hand, CallResult { id, reply });
    host.object.borrow_mut().result(&hand, result).unwrap();
}

#[test]
fn a_hand_connected_while_the_object_was_out_of_memory_answers_the_call_it_was_sent() {
    let host = running_on_the_laptop();
    assert_eq!(sent(&host), (vec![1], vec![]));
    assert!(
        !host.object.borrow().has_work(),
        "nothing to stay awake for"
    );

    let host = host.reopened_with(&[(laptop(0).hand, 0)]);
    assert_eq!(host.state(), State::Working);
    assert_eq!(sent(&host), (vec![], vec![]), "the call is not sent twice");

    finish(&host, 1);
    assert_eq!(sent(&host), (vec![], vec![1]));
    host.model.then(vec![says("Done.")]);
    host.run();
    assert_eq!(
        *outcome(&host.items(), "tu_1"),
        Outcome::Output(json!("done"))
    );
    assert_eq!(host.state(), State::Idle);
}

#[test]
fn a_hand_whose_connection_ended_is_waited_for_and_sent_the_call_it_never_read() {
    let host = running_on_the_laptop().reopened();
    assert_eq!(host.state(), State::Waiting);
    assert_eq!(host.object.borrow().status().waiting, [laptop(0).hand]);
    let joined = host.object.borrow_mut().attach(laptop(0));
    assert_eq!(joined, Ok(Ok(())));
    assert_eq!(sent(&host), (vec![1], vec![]));
}

#[test]
fn a_hand_that_read_calls_of_an_earlier_mind_is_sent_only_later_ones() {
    // A mind of this name was deleted, and the hand kept running.
    let read = Hello {
        last_id: 41,
        running: Vec::new(),
        ..laptop(0)
    };
    let host = Host::new();
    assert_eq!(host.object.borrow_mut().attach(read.clone()), Ok(Ok(())));
    let host = host.reopened_with(&[(read.hand, 41)]);
    host.model.then(vec![uses("tu_1", "bash", json!({}))]);
    host.prompt("Run it.");
    host.run();
    assert_eq!(sent(&host), (vec![42], vec![]));
}

#[test]
fn a_result_with_too_long_an_output_is_an_error_told_or_held() {
    let long = CallResult {
        id: 1,
        reply: Reply::Output(json!("x".repeat(MAX_OUTPUT))),
    };
    let told = running_on_the_laptop();
    let hand = laptop(0).hand;
    told.object
        .borrow_mut()
        .result(&hand, long.clone())
        .unwrap();
    let held = running_on_the_laptop().reopened();
    let hello = Hello {
        held: vec![long],
        running: Vec::new(),
        ..laptop(1)
    };
    assert_eq!(held.object.borrow_mut().attach(hello), Ok(Ok(())));
    for host in [told, held] {
        let items = host.items();
        let Outcome::Error(error) = outcome(&items, "tu_1") else {
            panic!("the output was taken");
        };
        assert!(error.contains("more than the 1048576"), "{error}");
    }
}

#[test]
fn no_hand_takes_the_name_of_the_objects_own_or_lets_it_go() {
    let host = Host::new();
    let local = Name::new(LOCAL).unwrap();
    let hello = Hello {
        hand: local.clone(),
        ..laptop(0)
    };
    let mut object = host.object.borrow_mut();
    assert_eq!(object.attach(hello), Ok(Err(Refusal::Replaced)));
    assert!(object.release(&local).unwrap().is_err());
    assert_eq!(object.connected(), [local]);
}

#[test]
fn a_mind_keeps_what_it_was_made_with_over_what_its_host_says() {
    let storage = MemoryStorage::new();
    let made = MindSettings {
        effort: Some("low".into()),
        system: Some("Be a judge.".into()),
        ..MindSettings::default()
    };
    let settings = |model: &str| Settings {
        own: MindSettings {
            model: Some(model.into()),
            system: Some("Be brief.".into()),
            ..MindSettings::default()
        },
        ..Settings::default()
    };
    let asked = |object: &mut Object<MemoryStorage>| match object.take() {
        Some(Work::Ask(request)) => (request.model, request.effort, request.system),
        other => panic!("the model is not asked: {other:?}"),
    };
    let own = |model: &str| {
        let own = ("low".to_owned(), "Be a judge.".to_owned());
        (Some(model.to_owned()), Some(own.0), Some(own.1))
    };

    let (name, boot) = (Name::new("a1").unwrap(), "b".to_owned());
    let started = Object::start(
        name,
        boot,
        made.clone(),
        Vec::new(),
        settings("first"),
        storage.clone(),
    );
    let mut object = started.unwrap();
    object.prompt(None, "Judge this.".into()).unwrap();
    assert_eq!(asked(&mut object), own("first"));

    // Opened again, it has its own still, and its host's for what it left out.
    let opened = Object::open(Vec::new(), &[], settings("second"), storage).unwrap();
    let mut object = opened.unwrap();
    assert_eq!(*object.record().settings, made);
    assert_eq!(asked(&mut object), own("second"));
}

/// The hello of a hand that dials in, which can do nothing.
fn phone() -> Hello {
    Hello {
        hand: Name::new("phone").unwrap(),
        boot: "p".into(),
        last_id: 0,
        running: Vec::new(),
        held: Vec::new(),
        capabilities: Vec::new(),
    }
}

#[test]
fn a_mind_that_ends_lets_its_hands_go_and_does_nothing_more() {
    // The host is running a call as the mind ends, or has it still to take.
    for taken in [true, false] {
        let host = Host::new();
        let hello = phone();
        let joined = host.object.borrow_mut().attach(hello.clone()).unwrap();
        assert_eq!(joined, Ok(()));
        let write = json!({"path": "a", "content": "x"});
        host.model.then(vec![uses("tu_1", "write", write)]);
        host.prompt("Write a file.");
        assert!(now(step(&host.object, &host.capabilities, &host.model)).unwrap());
        assert!(host.object.borrow().has_work());
        let call = taken.then(|| host.object.borrow_mut().take()).flatten();
        host.object.borrow_mut().outgoing();
        host.object.borrow_mut().end().unwrap();
        let phone = hello.hand.clone();
        assert_eq!(
            host.object.borrow_mut().outgoing(),
            [(phone, Outgoing::Close(Refusal::Released))]
        );
        assert!(!host.object.borrow().has_work());
        let ended = host.storage.stored().items;
        assert_eq!(ended.last(), Some(&Item::Ended));
        if let Some(Work::Call(call)) = call {
            let late = Reply::Output(json!("wrote it"));
            host.object.borrow_mut().finished(call.id, late).unwrap();
        }

        let host = host.reopened();
        assert_eq!(host.state(), State::Ended);
        assert_eq!(host.object.borrow().connected(), []);
        let prompted = host.object.borrow_mut().prompt(None, "Go on.".into());
        assert!(matches!(prompted, Err(PromptError::Conflict(_))));
        let joined = host.object.borrow_mut().attach(hello).unwrap();
        assert_eq!(joined, Err(Refusal::Released));
        host.object.borrow_mut().end().unwrap();
        assert!(!host.object.borrow().has_work());
        assert_eq!(host.storage.stored().items, ended);
    }
}

/// A storage that takes no append which holds the mind's end.
struct Endless(MemoryStorage);

impl Storage for Endless {
    fn load(&mut self) -> Result<Stored, StorageError> {
        self.0.load()
    }

    fn start(&mut self, hand: &Core, made: &MindSettings) -> Result<(), StorageError> {
        self.0.start(hand, made)
    }

    fn clear(&mut self, hand: &Core) -> Result<(), StorageError> {
        self.0.clear(hand)
    }

    fn append(&mut self, items: &[Item]) -> Result<(), StorageError> {
        if items.contains(&Item::Ended) {
            return Err(StorageError("full".into()));
        }
        self.0.append(items)
    }

    fn keep(&mut self, hand: &Core) -> Result<(), StorageError> {
        self.0.keep(hand)
    }

    fn read(&self, from: u64, limit: usize) -> Result<Vec<Item>, StorageError> {
        self.0.read(from, limit)
    }

    fn item(&self, at: u64) -> Result<Option<Item>, StorageError> {
        self.0.item(at)
    }

    fn prompt(&self, key: &str) -> Result<Option<String>, StorageError> {
        self.0.prompt(key)
    }
}

#[test]
fn an_end_that_cannot_be_stored_leaves_the_mind_its_hands() {
    let host = Host::new();
    let joined = host.object.borrow_mut().attach(phone()).unwrap();
    assert_eq!(joined, Ok(()));
    let before = host.storage.stored().items;
    let storage = Endless(host.storage.clone());
    let declared = host.capabilities.declare();
    let opened = Object::open(declared, &[], Settings::default(), storage);
    assert!(opened.unwrap().unwrap().end().is_err());
    assert_eq!(host.storage.stored().items, before);
}

#[test]
fn a_deleted_mind_leaves_its_name_and_nothing_it_was_told() {
    let host = Host::new();
    host.model
        .then(vec![uses(
            "tu_1",
            "write",
            json!({"path": "a", "content": "secret"}),
        )])
        .then(vec![says("The secret is out.")]);
    host.prompt("Keep a secret.");
    host.run();
    let before = host.storage.stored();
    let deleted = host.object.borrow_mut().delete("again".into());
    assert_eq!(deleted, Ok(false), "it has not ended");
    assert_eq!(host.storage.stored(), before);

    host.object.borrow_mut().end().unwrap();
    let deleted = host.object.borrow_mut().delete("again".into());
    assert_eq!(deleted, Ok(true));
    let left = host.storage.stored();
    assert_eq!(left.items, [Item::Ended]);
    assert!(
        !serde_json::to_string(&left.hand)
            .unwrap()
            .contains("secret")
    );

    let host = host.reopened();
    assert_eq!(host.state(), State::Ended);
    assert_eq!(host.object.borrow().name().as_str(), "a1");
    assert_eq!(host.storage.stored().items, [Item::Ended]);
}
