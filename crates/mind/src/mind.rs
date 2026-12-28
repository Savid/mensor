use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use mensor_protocol::{
    Call, CallId, CallResult, CapabilityDecl, FromMind, Hello, Name, Refusal, Reply, Settled,
    settle, too_deep,
};
use serde_json::{Map, Value, json};

use crate::fork::{Fork, child_name, fnv1a, shares};
use crate::tools::{
    CLONE, Child, Does, HAND, MindTool, Table, children, prompts_are, split, wait_time,
};
use crate::window::{
    after_images, image_bytes, image_trim, images_trimmed, sent, to_summarise, trimmed, window,
};
use crate::{
    Background, Block, Content, HandRecord, Image, Item, Latest, MadeFrom, Message, MindSettings,
    ModelError, ModelReply, ModelRequest, Offered, Outcome, Quiet, Stop, Switch, offers,
};

/// Something the host of a mind must do. A host performs a mind's outputs in
/// the order given, and makes each [`Output::Append`] and [`Output::Fork`]
/// durable before it performs what follows it.
#[derive(Clone, Debug, PartialEq)]
pub enum Output {
    /// Store this item at the end of the history.
    Append(Item),
    /// Send this to a hand, if it is connected. A hand that is not is told
    /// what it needs when it next says hello.
    Send {
        /// The hand.
        hand: Name,
        /// What to send it.
        message: FromMind,
    },
    /// End a hand's connection with this refusal, if it is connected.
    Close {
        /// The hand.
        hand: Name,
        /// Why.
        refusal: Refusal,
    },
    /// Ask the model, and answer with [`Mind::replied`] or [`Mind::failed`].
    Ask(ModelRequest),
    /// The request that carried `seen` answers nobody now: stop asking it,
    /// and tell nobody what it writes. Its answer, if one comes anyway, is
    /// dropped. It comes when a prompt, an interrupt or the mind's end
    /// gives a request up, whether or not another is asked.
    Abandon {
        /// The request's `seen`.
        seen: u64,
    },
    /// Make a child mind.
    Fork(Fork),
    /// Say `text` to the mind `to`, as a prompt from this one under `key`,
    /// and answer with [`Mind::told`]. The key makes a message said again,
    /// after a stop, the same prompt.
    Tell {
        /// The parent or child it is for.
        to: Name,
        /// The prompt's key.
        key: String,
        /// The message.
        text: String,
    },
    /// Answer under `key` with [`Mind::rested`] for each of these minds
    /// once it is at rest, at once for one that already is, and with
    /// [`Mind::timed_out`] once `timeout` has passed. A mind loaded mid-wait
    /// watches again under the same key: its wait keeps the time it had.
    Watch {
        /// Which wait this is.
        key: String,
        /// The minds.
        minds: Vec<Name>,
        /// How long the wait lasts.
        timeout: Duration,
    },
    /// The wait under `key` has ended: answer nothing more for it.
    Unwatch {
        /// Which wait it was.
        key: String,
    },
    /// Answer with [`Mind::retry`] once `after` has passed: the mind waits
    /// out the failure at index `at` before it asks its model again. A mind
    /// loaded mid-wait says this again, and waits the whole time again.
    Retry {
        /// The index of the [`Item::Failed`] it waits out.
        at: u64,
        /// How long it waits.
        after: Duration,
    },
    /// End the child `mind` as [`Mind::end`] does, and so every mind it
    /// forked or spawned, unless it has ended, and answer with [`Mind::told`]
    /// under `key`: [`Untold::Ended`] if it had. A host ends it on a task of
    /// its own, as it says an [`Output::Tell`]. A host that opens ends every
    /// mind with a fork ancestor that has ended
    /// ([`orphans`](crate::orphans)), as one that stopped before it ended
    /// them would leave them.
    End {
        /// The child.
        mind: Name,
        /// Which end this is.
        key: String,
    },
}

/// What the model is asked for a summary. A fact the user gave for later has
/// a heading of its own, as a model leaves out what no task has needed yet.
const SUMMARISE: &str = "\
This conversation is about to be replaced by a summary. Summarise it so that you can carry on \
from the summary alone, under these headings:

## Goal
What you were asked to do, with every requirement and constraint.

## Facts
Every name, value and fact you were given, exactly as given, whether or not it has been used yet.

## Progress
What is done and what you found.

## State
Exact file paths, commands, identifiers and unresolved errors.

## Next
The steps that remain, in order.

Keep every identifier and value exact and stay under 2000 words. Reply with the summary only.";

/// Why an interrupted mind is paused, as its history says it.
const INTERRUPTED: &str = "interrupted";

/// Why a tool use a mid-turn prompt overtook does not run.
const STEERED: &str =
    "a newer prompt arrived before this call started; plan the rest with it in view";

/// Why a call is unknown when its hand comes back as a new process.
const RESTARTED: &str =
    "the hand restarted after it was sent this call, and remembers nothing of it";

/// Why a call is unknown when its hand read it and holds no result.
const UNHELD: &str = "the hand read this call but holds no result for it";

/// Why a call in the background is unknown once an interrupt stopped it.
const STOPPED: &str = "the owner interrupted it before it ended";

/// Why a call in the background is unknown once the model cancelled it.
const CANCELLED: &str = "you cancelled it before it finished";

/// What the model is told at once of a call it runs in the background.
const RUNNING: &str = "in the background: you will be told when it ends; do not start it again";

/// What a tool of the mind's own is told when its step forks or spawns.
const ALONE: &str = "a step that forks or spawns runs none of the mind's other tools; ask for \
                     this again after it";

/// What a mind is doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// Nothing, until it is prompted.
    Idle,
    /// It is asking its model, or is about to.
    Thinking,
    /// It has a call for a hand, or waits on one that is connected, a
    /// message or its children.
    Working,
    /// It can go on only when a hand connects: one that is away, or its
    /// first.
    Waiting,
    /// Its model failed in a way that may pass, and it waits a while before
    /// it asks again.
    Retrying,
    /// Nothing, ever again: it has ended.
    Ended,
}

/// What a mind is doing, told from its history.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
    /// What it is doing.
    pub state: State,
    /// How many items its history holds.
    pub length: u64,
    /// The hands a call or a tool use of its turn waits for, because they
    /// are not connected.
    pub waiting: Vec<Name>,
    /// The children a `wait` of its turn waits for.
    pub watching: Vec<Name>,
    /// Its calls running in the background, oldest first.
    pub background: Vec<Background>,
    /// How many returns are held after a visual stop or wake limit for the owner's
    /// next prompt.
    pub held: usize,
    /// What it said when it came to rest, while it is at rest.
    pub report: Option<Report>,
    /// The failure it waits out before it asks its model again, while it
    /// does.
    pub retrying: Option<Retrying>,
    /// The model it asks, when a switch changed it from the one it was
    /// made with.
    pub switched: Option<Switch>,
}

impl Status {
    /// What a parent that waits for the mind is told of it now: what it
    /// said, if it is at rest, or else what it is doing.
    pub fn report_now(&self) -> Report {
        match (&self.report, self.state, &self.retrying) {
            (Some(report), ..) => report.clone(),
            (None, State::Waiting, _) => Report::HandsAway(self.waiting.clone()),
            (None, _, Some(retrying)) => Report::Retrying(retrying.clone()),
            (None, ..) => Report::Working,
        }
    }
}

/// A failure of its model a mind waits out before it asks again.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Retrying {
    /// Why its model could not answer.
    pub error: String,
    /// How many times in a row it has failed so, this time included: at
    /// most [`Settings::max_retries`].
    pub retries: usize,
    /// How long it waits from the failure, in milliseconds.
    pub wait_ms: u64,
}

/// What a parent that waits for a mind is told of it: what it said when it
/// came to rest, or, when the wait runs out of time first, what it is doing.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Report {
    /// It ended its turn, and said this last.
    Said(String),
    /// It ended its turn, said this last, and runs calls in the background that
    /// may wake it.
    Resting {
        /// What it said last.
        said: String,
        /// How many calls it runs in the background.
        background: usize,
    },
    /// It was stopped, for this reason, and waits for a prompt.
    Paused(String),
    /// Its model could not be asked, with this error, and it waits for a
    /// prompt.
    Failed(String),
    /// Its model failed in a way that may pass, and it asks again by
    /// itself once it has waited.
    Retrying(Retrying),
    /// No mind has this name: a fork whose outcome is unknown may not have
    /// made it.
    Missing,
    /// It has ended.
    Ended,
    /// It is still working, or asking its model.
    Working,
    /// It can go on only when one of these hands of its own, which are
    /// away, connects again: only whoever runs them can bring them back.
    HandsAway(Vec<Name>),
}

impl Report {
    /// Whether the mind it tells of is at rest, or does not exist: it says
    /// nothing more until it is prompted.
    pub fn rests(&self) -> bool {
        !matches!(self, Self::Working | Self::HandsAway(_) | Self::Retrying(_))
    }
}

/// What became of a prompt.
#[derive(Clone, Debug, PartialEq)]
pub struct Prompted {
    /// Whether the history already held this prompt under its key, so nothing
    /// was added.
    pub existing: bool,
    /// What the host must do.
    pub outputs: Vec<Output>,
}

/// Why a prompt is refused.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Conflict {
    /// The history already holds a prompt under its key, with other text.
    #[error("another prompt already has the key {key:?}")]
    Key {
        /// The key both prompts carry.
        key: String,
    },
    /// The mind has ended.
    #[error("the mind {0} has ended")]
    Ended(Name),
}

/// Why a message, or an end, did not reach the mind it was for.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Untold {
    /// That mind has ended.
    #[error("{0} has ended")]
    Ended(Name),
    /// It could not be given the message, for this reason.
    #[error("{0}")]
    Failed(String),
}

/// A hand the mind does not have, or has released.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("the mind has no hand named {0}")]
pub struct NoHand(pub Name);

/// Why a mind cannot be made from the first items of another's history.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Unbranched {
    /// The history holds fewer items.
    #[error("{mind}'s history ends at index {length}, before {at}")]
    Short {
        /// The mind whose history it is.
        mind: Name,
        /// How many items it holds.
        length: u64,
        /// How many were asked for.
        at: u64,
    },
    /// The mind had ended within those items.
    #[error("{mind} ended before index {at}: make a mind from fewer of its items")]
    Ended {
        /// The mind whose history it is.
        mind: Name,
        /// How many items were asked for.
        at: u64,
    },
    /// The mind had no such hand then.
    #[error("{mind} had no hand named {hand} at index {at}")]
    NoHand {
        /// The mind whose history it is.
        mind: Name,
        /// The hand asked for.
        hand: Name,
        /// How many items were asked for.
        at: u64,
    },
}

/// What a mind is told when it is made.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    /// Its model, how hard it works, and the system prompt it is given.
    /// A model or effort left out is the host's.
    pub own: MindSettings,
    /// How many tokens a request may hold before the mind has its model sum
    /// the conversation up, and carries on from the summary and not from the
    /// beginning: what the last step read and wrote, and the results since.
    /// A model counts a token for every two to four bytes, and the mind
    /// counts one for every two, so it sums up early and never late. `None`
    /// never does, and a conversation that outgrows its model then ends in
    /// a model error.
    pub compact_at: Option<u64>,
    /// How many bytes of results the model is shown for one step, shared
    /// equally between the tools that step used. A result longer than its
    /// share is shown with its middle left out. The history keeps it whole.
    pub max_results: usize,
    /// Whether the model is shown the images results carry. Without, each
    /// is a one-line note in its result, as one left out is.
    pub images: bool,
    /// How many images a request shows, the newest: before one would show
    /// more, an [`Item::ImagesTrimmed`] leaves the older out, all but the
    /// newest half, rounded up, so the images after it only add to the
    /// conversation until the count is reached again. Those of results no
    /// step has seen may exceed this count within the byte limit.
    pub max_images: usize,
    /// How many bytes of image data, as base64, the mind holds of the
    /// images its window shows, the newest: before it would hold more, an
    /// [`Item::ImagesTrimmed`] leaves the older out, shown or not, and the
    /// mind lets go of their data. Its store keeps it.
    pub max_image_bytes: usize,
    /// Which models are sent every step's reasoning, not only the newest
    /// step's, as those behind the Messages API are with a host's
    /// `--all-thinking`. While the mind asks one of them, after a switch
    /// too, a trim, which leaves results out and never reasoning, is weighed
    /// against all of it, and so is the request it would cut down.
    pub all_thinking: AllThinking,
    /// How many clones the mind may have made with `clone_hand` and not
    /// released. Hands that join by themselves are not counted.
    pub max_clones: usize,
    /// How many child minds a mind that starts from nothing may make, by
    /// `fork` or `spawn`, its children's included: each shares what remains
    /// of it between the mind and its children. `None` sets no limit, and
    /// splits nothing: whether children are made is then for the hand they
    /// clone to say.
    pub max_forks: Option<u64>,
    /// Which of the mind's own tools its model is offered, each while it
    /// applies.
    pub tools: Vec<MindTool>,
    /// The models its host offers, its own first: those a `fork` or a `spawn`
    /// may have a child ask. Its model is told of a choice only when there
    /// are two or more. A mind whose model is not among them asks the first,
    /// at the host's effort; with none here, it asks the one it names.
    pub models: Vec<Offered>,
    /// How many returns from the background may wake the mind after the owner
    /// last wrote. Later ones are stored and told at the next prompt.
    pub max_wakes: usize,
    /// How many times in a row the mind asks its model again by itself,
    /// after a failure that may pass ([`ModelError::transient`]): it waits
    /// [`first_retry`](Self::first_retry), doubling up to five minutes,
    /// each less up to a quarter that its name decides, so that minds
    /// forked together ask again apart; or as long as the API asked, up to
    /// an hour, when that is longer. The next such failure stops it until
    /// it is prompted, as any other failure does. A reply, a summary or the
    /// owner's prompt renews the count; a message from the parent or a
    /// child does not.
    pub max_retries: usize,
    /// The first wait of that backoff: 30 seconds.
    pub first_retry: Duration,
}

/// The default of [`Settings::max_image_bytes`]: 24 MiB of base64.
pub const MAX_IMAGE_BYTES: usize = 24 * 1024 * 1024;

/// The least [`Settings::max_image_bytes`] a host should be given: 1 MiB of
/// base64. A result whose images hold more than the limit is shown as notes
/// from the start.
pub const MIN_IMAGE_BYTES: usize = 1024 * 1024;

impl Default for Settings {
    /// The host's model, no system prompt, a summary once a request would
    /// pass 150,000 tokens, 96 KB of results a step (40,000 tokens at the
    /// most), images, the newest three of them and 24 MiB of them at the
    /// most, four clones, 64 forks, the [default](MindTool::DEFAULT) tools
    /// of the mind's own, five wakes from the background per prompt, and ten
    /// retries in a row of a model that is busy or cannot be reached, 28 to
    /// 37 minutes of waiting unless the API asks for longer. The summary is
    /// asked for with the last step's results, so a model that reads
    /// 200,000 has room for it.
    fn default() -> Self {
        Self {
            own: MindSettings::default(),
            compact_at: Some(150_000),
            max_results: 96 * 1024,
            images: true,
            max_images: 3,
            // Below the 32 MB a request may be on most platforms that serve
            // Claude (128 MB on Anthropic's own API, 20 MB on Bedrock, 30 MB
            // on Google-managed Vertex), with room for the text: see
            // https://platform.claude.com/docs/en/api/overview. OpenAI
            // takes up to 512 MiB of inline images a request:
            // https://developers.openai.com/api/docs/guides/images-vision.
            max_image_bytes: MAX_IMAGE_BYTES,
            all_thinking: AllThinking::default(),
            max_clones: 4,
            max_forks: Some(64),
            tools: MindTool::DEFAULT.to_vec(),
            models: Vec::new(),
            max_wakes: 5,
            max_retries: 10,
            first_retry: Duration::from_secs(30),
        }
    }
}

/// The longest wait a mind's own backoff comes to.
const LONGEST_RETRY: Duration = Duration::from_mins(5);

/// The longest wait an API may ask a mind for before it asks again.
const LONGEST_ASKED: Duration = Duration::from_hours(1);

/// The highest `lastId` a hello may say: the largest whole number every
/// JSON reader keeps, far above any id a mind reaches.
const LAST_ID: CallId = (1 << 53) - 1;

/// How long the mind `name` waits at least before it asks its model again
/// for the `retry`th time in a row, from 0: `first`, doubling up to
/// [`LONGEST_RETRY`], less up to a quarter that its name and `retry`
/// decide. Minds forked together fail together, and so they ask again
/// apart.
fn retry_wait(name: &Name, first: Duration, retry: usize) -> Duration {
    let full = first
        .saturating_mul(1 << retry.min(4))
        .min(LONGEST_RETRY.max(first));
    let seed = format!("{name}/{retry}");
    let thousandths = u32::try_from(fnv1a(seed.bytes()) % 1000).unwrap_or(0);
    full.saturating_sub(full / 4 * thousandths / 1000)
}

/// Which models a host sends every step's reasoning, as it routes them: a
/// model it does not offer, or no longer does, is asked by its own.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AllThinking {
    /// Whether its own model is: the one that asks a mind that names no
    /// model, its own name, or one the host does not offer.
    pub own: bool,
    /// The other models it offers, by name, and whether each is.
    pub offered: BTreeMap<String, bool>,
}

impl AllThinking {
    /// Whether `model`, as a mind names it, is sent every step's reasoning.
    #[must_use]
    pub fn sends(&self, model: Option<&str>) -> bool {
        model
            .and_then(|model| self.offered.get(model))
            .copied()
            .unwrap_or(self.own)
    }
}

/// One mind: a history, and the loop that extends it.
///
/// A mind holds the end of its history: everything, until a summary replaces
/// the conversation before it, and from then on only the items from the
/// index that summary names. What came before is in its host's store.
#[derive(Clone, Debug)]
pub struct Mind {
    name: Name,
    /// How many items of the history come before `items`.
    before: u64,
    items: Vec<Item>,
    settings: Settings,
    /// Every hand the history records, released ones included.
    hands: BTreeMap<Name, Hand>,
    /// Its parent, its children and its forks.
    kin: Kin,
    /// Whether it has ended.
    ended: bool,
    /// The request the model is answering now.
    asking: Option<Asking>,
    /// The message, or the end, on its way to another mind.
    telling: Option<Telling>,
    /// The `wait` in progress, and what the minds it waits for have said.
    watching: Option<Watching>,
    /// The model it asks, when a switch changed it from its settings'.
    switched: Option<Switch>,
    /// The index of the failure whose wait the host was told of
    /// ([`Output::Retry`]), and whether that wait is over.
    retrying: Option<(u64, bool)>,
    /// The highest `lastId` a hello has said: a hand starts no call at or
    /// below its own, even one a history the mind does not hold gave it. A
    /// hand says hello before it is sent anything, so none is stored.
    read: CallId,
}

/// What a history records of the minds a mind is kin to.
#[derive(Clone, Debug, Default)]
struct Kin {
    parent: Option<Name>,
    /// In the order they were made.
    children: Vec<Name>,
    /// How many more minds it may fork, or none for no limit.
    forks_left: Option<u64>,
}

#[derive(Clone, Debug)]
struct Telling {
    tool_use: String,
    to: Name,
    key: String,
    /// Whether it ends `to`, rather than saying something to it.
    ends: bool,
}

#[derive(Clone, Debug)]
struct Watching {
    tool_use: String,
    key: String,
    reports: BTreeMap<Name, Report>,
}

#[derive(Clone, Debug)]
struct Hand {
    record: HandRecord,
    attached: bool,
    /// Where the history first records it, or 0 for a hand a summary carries.
    joined: u64,
    /// Where it was released.
    released: Option<u64>,
    /// What it could do from where in the history: where its record
    /// first came from, then each change a hello made, oldest first. A tool
    /// use is routed by what its hands could do when its step was stored.
    declared: Vec<(u64, Vec<CapabilityDecl>)>,
}

#[derive(Clone, Debug)]
struct Asking {
    seen: u64,
    /// A final visible answer after a repeated visual action. Even a
    /// provider that emits a tool use without tools cannot run another call.
    finishing: bool,
    /// Whether the model was asked for a summary, not a step.
    summary: bool,
    /// Whether this request included image bytes.
    images: bool,
    /// The request's fingerprint, which the step it brings is stored with.
    under: String,
}

struct Asked {
    capability: String,
    operation: String,
    input: Value,
}

impl Asked {
    fn new(capability: &str, operation: &str, input: Value) -> Self {
        Self {
            capability: capability.to_owned(),
            operation: operation.to_owned(),
            input,
        }
    }
}

/// A call a hello is checked against: a tool use's, or one in the background.
enum Awaited {
    Use(String),
    Background,
}

/// Where a clone is to go.
enum Target {
    /// Into this mind, as a hand of this name.
    Hand(Name),
    /// Into this many children of a fork.
    Children(usize),
}

enum Next {
    /// A tool use that does not run, for this reason.
    Skip {
        tool_use: String,
        why: String,
    },
    /// A call; one in the background ends its tool use when it is sent.
    Issue {
        tool_use: String,
        hand: Name,
        call: Asked,
        background: bool,
    },
    Clone {
        tool_use: String,
        hand: Name,
        into: Target,
    },
    Release {
        tool_use: String,
        hand: Name,
    },
    Cancel {
        tool_use: String,
        call: Background,
    },
    /// A message or an end for another mind, which `output` sends.
    Reach {
        telling: Telling,
        output: Box<Output>,
    },
    Watch {
        tool_use: String,
        key: String,
        minds: Vec<Name>,
        timeout: Duration,
    },
    Waited {
        tool_use: String,
        reports: BTreeMap<Name, Report>,
    },
    /// Nothing, until the wait after the failure at `at` is over.
    Retry {
        at: u64,
        after: Duration,
    },
    /// Nothing, until a call that runs, a message or a child is done.
    Await,
    /// Nothing, until a hand that is away connects.
    Away,
    Ask,
    Idle,
}

impl Mind {
    /// A mind named `name` with no history.
    pub fn new(name: Name, settings: Settings) -> Self {
        Self::load(name, 0, Vec::new(), settings)
    }

    /// A mind with this history, as stored: its items from index `from`,
    /// which is 0 for all of it, or else the index a store gives with a
    /// history's tail. It does nothing until it is [started](Mind::start),
    /// and asks no model until a hand says hello.
    pub fn load(name: Name, from: u64, items: Vec<Item>, settings: Settings) -> Self {
        let mut mind = Self::whole(name, &[], from, items, settings);
        mind.shed();
        mind.shed_images();
        mind
    }

    /// What the mind of a history is doing, told from what a store gives as
    /// its [`recent`](crate::Store::recent) items: the latest of it, and
    /// the items before them that say what it knows of its hands and kin. A
    /// host says this of a mind it has not loaded, which has no hand
    /// connected.
    pub fn status(name: Name, latest: Latest) -> Status {
        let Latest { known, from, items } = latest;
        // A call in the background made before the last step is known only
        // from what came before the items.
        let background = background(known.iter().map(|(_, item)| item).chain(&items));
        Self::whole(name, &known, from, items, Settings::default()).status_with(background)
    }

    /// What the mind is doing.
    pub fn status_now(&self) -> Status {
        self.status_with(self.background())
    }

    fn status_with(&self, background: Vec<Background>) -> Status {
        Status {
            state: self.state(),
            length: self.length(),
            waiting: self.waiting(),
            watching: self.watching(),
            held: self.held(),
            report: self.report_with(background.len()),
            retrying: self.retrying_now(),
            background,
            switched: self.switched.clone(),
        }
    }

    /// Does what a mind just loaded can before any hand says hello: say a
    /// message it was saying, watch the children it waits for, or ask its
    /// model once it has let every hand go.
    pub fn start(&mut self) -> Vec<Output> {
        let mut outputs = Vec::new();
        self.drive(&mut outputs);
        outputs
    }

    /// The mind's name.
    pub fn name(&self) -> &Name {
        &self.name
    }

    /// The items this mind holds: the end of its history, but for the data
    /// of the images its window no longer shows, which it lets go of.
    pub fn items(&self) -> &[Item] {
        &self.items
    }

    /// The index of the first item this mind holds. The items before it
    /// are in its host's store alone.
    pub fn starts_at(&self) -> u64 {
        self.before
    }

    /// The model the mind asks, when a switch changed it from the one its
    /// settings name: what its host asks with.
    pub fn switched(&self) -> Option<&Switch> {
        self.switched.as_ref()
    }

    /// How many items the history holds.
    pub fn length(&self) -> u64 {
        self.before + index(self.items.len())
    }

    /// The hands connected and settled, by name.
    pub fn connected(&self) -> Vec<Name> {
        let hands = self.hands.iter().filter(|(_, hand)| hand.attached);
        hands.map(|(name, _)| name.clone()).collect()
    }

    /// What the mind is doing.
    pub fn state(&self) -> State {
        if self.ended {
            return State::Ended;
        }
        match self.next() {
            Next::Idle => State::Idle,
            Next::Ask if self.asking.is_some() || self.may_ask() => State::Thinking,
            Next::Ask | Next::Away => State::Waiting,
            Next::Retry { .. } => State::Retrying,
            Next::Skip { .. }
            | Next::Issue { .. }
            | Next::Clone { .. }
            | Next::Release { .. }
            | Next::Cancel { .. }
            | Next::Reach { .. }
            | Next::Watch { .. }
            | Next::Waited { .. }
            | Next::Await => State::Working,
        }
    }

    /// The children a `wait` of the turn waits for: those that have not
    /// come to rest since it began.
    pub fn watching(&self) -> Vec<Name> {
        let Some((at, content)) = self.last_step() else {
            return Vec::new();
        };
        let step = self.position(at);
        let table = self.table_at(step);
        for block in content {
            let Block::ToolUse { id, name, input } = block else {
                continue;
            };
            if self.outcome_of(id).is_some() {
                continue;
            }
            let (named, rest) = split(input);
            if let Some((Does::Mind(MindTool::Wait), _)) = Self::meant(&table, name, named.as_ref())
            {
                let heard = self
                    .watching
                    .as_ref()
                    .filter(|watching| watching.tool_use == *id)
                    .map(|watching| &watching.reports);
                let minds = self.waited_for(&rest).unwrap_or_default();
                return minds
                    .into_iter()
                    .filter(|mind| heard.is_none_or(|heard| !heard.contains_key(mind)))
                    .collect();
            }
        }
        Vec::new()
    }

    /// What the mind said when it came to rest, while it is at rest.
    pub fn report(&self) -> Option<Report> {
        self.report_with(self.background().len())
    }

    /// What it said when it came to rest, running `background` calls in the
    /// background.
    fn report_with(&self, background: usize) -> Option<Report> {
        match self.state() {
            State::Ended => return Some(Report::Ended),
            State::Thinking | State::Working | State::Waiting | State::Retrying => return None,
            State::Idle => {}
        }
        let last = self.items.iter().rev().find_map(|item| match item {
            Item::Step { content, stop, .. } => {
                let mut said: Vec<&str> = content
                    .iter()
                    .filter_map(|block| match block {
                        Block::Text { text } => Some(text.as_str()),
                        Block::ToolUse { .. } | Block::Other { .. } => None,
                    })
                    .collect();
                match stop {
                    Stop::MaxTokens => said.push("(Its reply was cut off here: it was too long.)"),
                    Stop::Refusal => said.push("(Its model declined to go on.)"),
                    Stop::EndTurn | Stop::ToolUse | Stop::Other => {}
                }
                let said = said.join("\n\n");
                Some(match background {
                    0 => Report::Said(said),
                    background => Report::Resting { said, background },
                })
            }
            Item::Paused { reason } => Some(Report::Paused(reason.clone())),
            Item::Failed { error, .. } => Some(Report::Failed(error.clone())),
            _ => None,
        });
        Some(last.unwrap_or(Report::Said(String::new())))
    }

    /// The hands a call or a tool use of the turn waits for, because they
    /// are not connected.
    pub fn waiting(&self) -> Vec<Name> {
        let mut waiting = BTreeSet::new();
        for (_, hand, _) in self.pending() {
            if !self.is_attached(&hand) {
                waiting.insert(hand);
            }
        }
        if let Some((at, content)) = self.last_step() {
            let at = self.position(at);
            let table = self.table_at(at);
            for block in content {
                let Block::ToolUse { id, name, input } = block else {
                    continue;
                };
                if self.outcome_of(id).is_some() || self.call_of(id).is_some() {
                    continue;
                }
                // The hand a use names, or else the one it would run on. A
                // mind told from its latest items alone may know no tools.
                let hand = match (split(input).0, table.find(name)) {
                    (Some(Ok(hand)), _) => Some(hand),
                    (_, Some((Does::Hand { .. }, holders))) => {
                        self.hand_for(&table, None, holders, name).ok()
                    }
                    (_, Some((Does::Mind(_), cloners))) => Self::only_cloner(cloners),
                    _ => None,
                };
                if let Some(hand) = hand.filter(|hand| !self.is_attached(hand)) {
                    waiting.insert(hand);
                }
            }
        }
        // A mind with its model to ask, not yet asked, and every hand away
        // waits for any.
        if waiting.is_empty()
            && self.asking.is_none()
            && matches!(self.next(), Next::Ask)
            && !self.may_ask()
        {
            let hands = self
                .hands
                .iter()
                .filter(|(_, hand)| hand.released.is_none());
            waiting.extend(hands.map(|(name, _)| name.clone()));
        }
        waiting.into_iter().collect()
    }

    /// Says something to the mind.
    ///
    /// A prompt that arrives mid-turn is stored at once. One from outside,
    /// with no `from`, steers the turn: a request for a step is given up
    /// ([`Output::Abandon`]) and the model asked again with the prompt in
    /// view, a `wait` in progress ends with what it heard, and no tool use
    /// of the step that has not started runs. What has started runs on. A
    /// message from the parent or a child joins the turn at the next
    /// request, and stops nothing.
    ///
    /// A prompt under a key the history already holds adds nothing; if its
    /// text differs, it is a [`Conflict`].
    ///
    /// A mind knows the keys of the items it holds. For a mind that
    /// [starts](Mind::starts_at) past the beginning of its history, its
    /// host looks the key up in its store, and `earlier` is the text of the
    /// prompt it found there.
    ///
    /// `from` is the mind that says it, when its parent or one of its
    /// children does.
    ///
    /// A mind that has ended takes no prompt it does not hold already.
    pub fn prompt(
        &mut self,
        key: Option<String>,
        text: String,
        from: Option<Name>,
        earlier: Option<&str>,
    ) -> Result<Prompted, Conflict> {
        if let Some(key) = &key {
            let held = crate::prompt_under(&self.items, key);
            match held.or(earlier) {
                Some(held) if held == text => {
                    return Ok(Prompted {
                        existing: true,
                        outputs: Vec::new(),
                    });
                }
                Some(_) => return Err(Conflict::Key { key: key.clone() }),
                None => {}
            }
        }
        if self.ended {
            return Err(Conflict::Ended(self.name.clone()));
        }
        let mut outputs = Vec::new();
        if from.is_none() {
            self.steer(&mut outputs);
        } else {
            // It may be a question the child cannot go on without.
            self.hear_the_rest(BTreeMap::new());
        }
        self.append(Item::Prompt { key, text, from }, &mut outputs);
        self.drive(&mut outputs);
        Ok(Prompted {
            existing: false,
            outputs,
        })
    }

    /// Makes way for a prompt from outside that arrives mid-turn, so the
    /// model sees it as soon as it can and nothing it did not inform runs:
    ///
    /// - A request for a step is given up ([`Output::Abandon`]): the model
    ///   is asked again at once with the prompt in view, and the reply to
    ///   the request given up is dropped when it comes. A request for a
    ///   summary is not: the prompt follows it.
    /// - A `wait` in progress ends at once with what it has heard, as when
    ///   it runs out of time: it has nothing to undo. A message from the
    ///   parent or a child does this alone of these.
    /// - Every tool use of the step that has not started does not run. What
    ///   has started runs on: calls on hands, and a `tell` or an `end` on
    ///   its way. A call a hand was sent and has not started does not run
    ///   either, once that is known: when the hand says hello having never
    ///   read it, or when its host [withdraws](Mind::withdraw) it.
    fn steer(&mut self, outputs: &mut Vec<Output>) {
        if self.asking.as_ref().is_some_and(|asking| !asking.summary) {
            self.give_up_asking(outputs);
        }
        self.hear_the_rest(BTreeMap::new());
        self.forgo_unstarted(STEERED, outputs);
    }

    /// Gives up the request the model is answering, if there is one: its
    /// answer is dropped when it comes.
    fn give_up_asking(&mut self, outputs: &mut Vec<Output>) {
        if let Some(asking) = self.asking.take() {
            outputs.push(Output::Abandon { seen: asking.seen });
        }
    }

    /// Stores every tool use of the last step that has not started as not
    /// run, for `why`. A `tell` or an `end` on its way and the `wait` in
    /// progress have started.
    fn forgo_unstarted(&mut self, why: &str, outputs: &mut Vec<Output>) {
        for tool_use in self.unissued() {
            let started = [
                self.telling.as_ref().map(|telling| &telling.tool_use),
                self.watching.as_ref().map(|watching| &watching.tool_use),
            ];
            if started.contains(&Some(&tool_use)) {
                continue;
            }
            let item = Item::Outcome {
                tool_use,
                call: None,
                outcome: Outcome::NotRun(why.into()),
            };
            self.append(item, outputs);
        }
    }

    /// Takes a hand's `hello` and settles every call the mind waits on from
    /// that hand.
    ///
    /// Results the hand holds are stored, calls it may have run without a
    /// result are stored as unknown, and only then is anything sent: acks for
    /// what the hand holds, and again each call it never read.
    ///
    /// A turn interrupted while the hand was away is stopped now: a call the
    /// hand never read does not run, and one it still runs is cancelled. So
    /// is any other call it runs that the mind no longer waits on.
    ///
    /// What the hand says it can do replaces what it said before, and the
    /// tools follow from the mind's next step.
    ///
    /// A hand the mind released is refused, and so is every hand of a mind
    /// that has ended.
    pub fn attach(&mut self, hello: &Hello) -> Result<Vec<Output>, Refusal> {
        if let Some(refusal) = self.refusal(hello) {
            return Err(refusal);
        }
        self.read = self.read.max(hello.last_id);
        let hand = hello.hand.clone();
        let background = self
            .background()
            .into_iter()
            .filter(|call| call.hand == hand);
        let mut pending: Vec<(CallId, Awaited)> = background
            .map(|call| (call.call, Awaited::Background))
            .collect();
        let calls = self.pending().into_iter().filter(|(_, of, _)| *of == hand);
        pending.extend(calls.map(|(id, _, tool_use)| (id, Awaited::Use(tool_use))));
        pending.sort_by_key(|(id, _)| *id);
        let ids: Vec<CallId> = pending.iter().map(|(id, _)| *id).collect();
        let recorded = self.hands.get(&hand).map(|known| known.record.boot.clone());
        let plan = settle(recorded.as_deref(), &ids, hello);
        let interrupted = self
            .round()
            .iter()
            .any(|item| matches!(item, Item::Paused { reason } if reason == INTERRUPTED));

        let mut outputs = Vec::new();
        let mut resend = Vec::new();
        let unawaited = hello.running.iter().filter(|id| !ids.contains(id));
        let mut cancel: Vec<CallId> = unawaited.copied().collect();
        for ((id, awaited), (_, settled)) in pending.into_iter().zip(plan.calls) {
            let Awaited::Use(tool_use) = awaited else {
                if self.settle_background(id, &hand, settled, plan.new_boot, &mut outputs) {
                    resend.push(id);
                }
                continue;
            };
            let outcome = match settled {
                Settled::Take(reply) => {
                    self.took(id, tool_use, reply, &mut outputs);
                    continue;
                }
                Settled::Unknown if plan.new_boot => {
                    self.unknown(id, tool_use, RESTARTED, &mut outputs);
                    continue;
                }
                Settled::Unknown => {
                    self.unknown(id, tool_use, UNHELD, &mut outputs);
                    continue;
                }
                Settled::Wait => {
                    if interrupted {
                        cancel.push(id);
                    }
                    continue;
                }
                Settled::Resend if interrupted => Outcome::NotRun(
                    "the turn was interrupted before the hand read this call".into(),
                ),
                Settled::Resend if self.overtaken(id) => Outcome::NotRun(STEERED.into()),
                Settled::Resend => {
                    resend.push(id);
                    continue;
                }
            };
            let item = Item::Outcome {
                tool_use,
                call: Some(id),
                outcome,
            };
            self.append(item, &mut outputs);
        }
        let can_else = self
            .hands
            .get(&hand)
            .is_some_and(|known| known.record.capabilities != hello.capabilities);
        if plan.new_boot || can_else {
            let item = Item::Attached {
                hand: hand.clone(),
                boot: hello.boot.clone(),
                capabilities: hello.capabilities.clone(),
            };
            self.append(item, &mut outputs);
        }
        if let Some(known) = self.hands.get_mut(&hand) {
            known.attached = true;
        }

        let send = |message| Output::Send {
            hand: hand.clone(),
            message,
        };
        if !plan.ack.is_empty() {
            outputs.push(send(FromMind::Ack { ids: plan.ack }));
        }
        for id in resend {
            if let Some(call) = self.call(id) {
                outputs.push(send(FromMind::Call(call)));
            }
        }
        for id in cancel {
            outputs.push(send(FromMind::Cancel { id }));
        }
        self.drive(&mut outputs);
        Ok(outputs)
    }

    /// Settles a call in the background as a hello says, and says whether to
    /// send it again: not one a prompt from outside overtook, which does not
    /// run and wakes nothing.
    fn settle_background(
        &mut self,
        id: CallId,
        hand: &Name,
        settled: Settled,
        new_boot: bool,
        outputs: &mut Vec<Output>,
    ) -> bool {
        let (outcome, quiet) = match settled {
            Settled::Take(reply) => (Outcome::from(reply), None),
            Settled::Unknown if new_boot => (Outcome::Unknown(RESTARTED.into()), None),
            Settled::Unknown => (Outcome::Unknown(UNHELD.into()), None),
            Settled::Wait => return false,
            Settled::Resend if self.overtaken(id) => {
                (Outcome::NotRun(STEERED.into()), Some(Quiet::LetGo))
            }
            Settled::Resend => return true,
        };
        self.returned(id, hand, outcome, quiet, outputs);
        false
    }

    /// Why a hand that says `hello` is refused, if it is.
    fn refusal(&self, hello: &Hello) -> Option<Refusal> {
        // Every tool's `hand` names the hand that runs it, so an operation
        // that takes one of its own could never be given it.
        let mut operations = hello
            .capabilities
            .iter()
            .flat_map(|capability| &capability.operations);
        if operations.any(|operation| {
            operation.input["properties"].get(HAND).is_some() || too_deep(&operation.input)
        }) {
            return Some(Refusal::Protocol);
        }
        // Calls are numbered above it, and it is no number JSON keeps. One this
        // mind gave, once a hand said the highest there is, is its own.
        if hello.last_id > LAST_ID.max(self.last_call()) {
            return Some(Refusal::Protocol);
        }
        let released = self
            .hands
            .get(&hello.hand)
            .is_some_and(|known| known.released.is_some());
        (self.ended || released).then_some(Refusal::Released)
    }

    /// The connection of `hand` outlived the mind in its host's memory: it
    /// is open still, and carried all the mind sent, so the hand says no hello.
    /// `last_id` is the last call it said it had read when it did, which the
    /// next call is numbered above. Said of a mind just [loaded](Self::load),
    /// before anything else.
    pub fn resume(&mut self, hand: &Name, last_id: CallId) {
        self.read = self.read.max(last_id);
        if let Some(known) = self.hands.get_mut(hand) {
            known.attached = true;
        }
    }

    /// A hand's connection dropped. The mind sends it nothing until it says
    /// hello again.
    pub fn detach(&mut self, hand: &Name) {
        if let Some(known) = self.hands.get_mut(hand) {
            known.attached = false;
        }
    }

    /// Takes a result from a hand. The first result for a call sent to that
    /// hand is stored and acked; any other is only acked.
    pub fn result(&mut self, hand: &Name, result: CallResult) -> Vec<Output> {
        let mut outputs = Vec::new();
        let background = self
            .background()
            .iter()
            .any(|call| call.call == result.id && call.hand == *hand);
        let waiting = || {
            self.pending()
                .into_iter()
                .find(|(id, of, _)| *id == result.id && of == hand)
        };
        if background {
            let outcome = Outcome::from(result.reply);
            self.returned(result.id, hand, outcome, None, &mut outputs);
        } else if let Some((id, _, tool_use)) = waiting() {
            self.took(id, tool_use, result.reply, &mut outputs);
        }
        outputs.push(Output::Send {
            hand: hand.clone(),
            message: FromMind::Ack {
                ids: vec![result.id],
            },
        });
        self.drive(&mut outputs);
        outputs
    }

    /// A host that holds call `id` for `hand` and has not started it says it
    /// need not run. When a prompt arrived after the call was made, it does
    /// not run: the mind stores that and acks the call, and the host drops
    /// it and runs nothing. Otherwise `None`: the host runs it.
    ///
    /// Only a host that queues calls it was sent, such as an object, can
    /// tell a call it has not started; a hand runs what it reads.
    pub fn withdraw(&mut self, hand: &Name, id: CallId) -> Option<Vec<Output>> {
        let (id, _, tool_use) = self
            .pending()
            .into_iter()
            .find(|(of, at, _)| *of == id && at == hand)?;
        if !self.overtaken(id) {
            return None;
        }
        let mut outputs = Vec::new();
        let item = Item::Outcome {
            tool_use,
            call: Some(id),
            outcome: Outcome::NotRun(STEERED.into()),
        };
        self.append(item, &mut outputs);
        outputs.push(Output::Send {
            hand: hand.clone(),
            message: FromMind::Ack { ids: vec![id] },
        });
        self.drive(&mut outputs);
        Some(outputs)
    }

    /// Takes the model's reply to the request that carried `seen`. A reply
    /// to any other request, such as one an interrupt or a prompt gave up on,
    /// is dropped.
    pub fn replied(&mut self, seen: u64, reply: ModelReply) -> Vec<Output> {
        let Some(asking) = self.asking.take_if(|asking| asking.seen == seen) else {
            return Vec::new();
        };
        let ModelReply {
            model,
            mut content,
            mut stop,
            usage,
        } = reply;
        if asking.finishing {
            // Keep the visible answer, even if the provider also requested a
            // call. Neither those calls nor reasoning bound to them are replayed.
            content
                .retain(|block| matches!(block, Block::Text { text } if !text.trim().is_empty()));
            if stop == Stop::ToolUse {
                stop = Stop::EndTurn;
            }
        }
        let item = if asking.finishing && content.is_empty() {
            Item::Failed {
                error: "Tool use stopped after repeated actions made no visible progress. \
                        The model returned no text."
                    .into(),
                seen,
                retry_ms: None,
            }
        } else if asking.summary {
            let said: Vec<&str> = content
                .iter()
                .filter_map(|block| match block {
                    Block::Text { text } => Some(text.as_str()),
                    Block::ToolUse { .. } | Block::Other { .. } => None,
                })
                .collect();
            let text = said.join("\n\n");
            // What it wrote replaces the conversation: never half of it, nor
            // what it says before a tool use.
            let unfinished = match stop {
                Stop::MaxTokens => Some(
                    "the summary of the conversation was cut short: it reached the most tokens a \
                     reply may hold (--max-tokens on the Messages API), or the model's window",
                ),
                Stop::ToolUse => Some("the model asked for a tool in place of a summary"),
                Stop::Refusal => Some("the model declined to write a summary"),
                Stop::EndTurn | Stop::Other => text
                    .trim()
                    .is_empty()
                    .then_some("the model wrote no summary of the conversation"),
            };
            if let Some(error) = unfinished {
                Item::Failed {
                    error: error.into(),
                    seen,
                    retry_ms: None,
                }
            } else {
                // A mind carries on from the last step's prompts, the hands
                // the history recorded and the last call it made.
                let from = match self.round().first() {
                    Some(Item::Step { seen, .. }) => *seen,
                    _ => self.length(),
                };
                Item::Summary {
                    text,
                    usage,
                    model,
                    from,
                    hands: self
                        .hands
                        .iter()
                        .map(|(name, hand)| (name.clone(), hand.record.clone()))
                        .collect(),
                    last_call: self.last_call(),
                    forks_left: self.kin.forks_left,
                    parent: self.kin.parent.clone(),
                    children: self.kin.children.clone(),
                    switched: self.switched.clone(),
                    background: background(&self.items[..self.local(from)]),
                    woke: self.wakes_used(),
                }
            }
        } else {
            Item::Step {
                seen,
                content: kept(content),
                stop,
                usage,
                model,
                under: asking.under,
            }
        };
        let mut outputs = Vec::new();
        self.append(item, &mut outputs);
        self.shed();
        self.drive(&mut outputs);
        outputs
    }

    /// The model could not answer the request that carried `seen`. The mind
    /// stops until it is prompted, and asks once more for a prompt the
    /// request did not see: one that came while a summary was written.
    ///
    /// Unless the request showed images and the API refused what it holds
    /// ([`ModelError::refused`]): it may have been refused for one of them,
    /// as a model refuses an image it cannot read, and every request after
    /// would show it again. So every image it showed is left out from then
    /// on, those no step has seen included, and the model is asked once
    /// more without them, even when a trim since has left them out
    /// already. That request shows no image, so if it fails too, the mind
    /// stops. Any other failure keeps its images, and the mind
    /// stops. The error is kept as it is: whoever asked the model leaves
    /// image data out of it ([`tidy_error`](crate::tidy_error)).
    ///
    /// A failure that may pass ([`ModelError::transient`]) does not stop
    /// the mind while [`Settings::max_retries`] allows another retry: it
    /// waits ([`Output::Retry`]), and then asks again as it did. The owner's
    /// prompt or an interrupt cuts the wait short; a message from the
    /// parent or a child joins the request after it.
    pub fn failed(&mut self, seen: u64, error: &ModelError) -> Vec<Output> {
        let Some(asking) = self.asking.take_if(|asking| asking.seen == seen) else {
            return Vec::new();
        };
        let mut outputs = Vec::new();
        // What the failed request carried decides, not the window now: a
        // trim since may have left its images out already.
        if asking.images && error.refused {
            self.leave_out_images(&mut outputs);
            self.drive(&mut outputs);
            return outputs;
        }
        let retries = self.retries();
        // The call waited out short asks already: the mind waits at least
        // its own backoff, so a rate limit spends its retries slowly, and
        // minds that failed together ask again apart.
        let retry_ms = (error.transient && retries < self.settings.max_retries).then(|| {
            let backoff = retry_wait(&self.name, self.settings.first_retry, retries);
            let asked = error.retry_after.unwrap_or_default().min(LONGEST_ASKED);
            u64::try_from(asked.max(backoff).as_millis()).unwrap_or(u64::MAX)
        });
        let item = Item::Failed {
            error: error.message.clone(),
            seen,
            retry_ms,
        };
        self.append(item, &mut outputs);
        // A prompt the request did not see is owed an answer.
        self.drive(&mut outputs);
        outputs
    }

    /// The wait after the failure at index `at` is over: the mind asks its
    /// model again, as it did before it failed. Unless it no longer waits
    /// for that failure, as after the owner's prompt or an interrupt: then
    /// it does nothing.
    pub fn retry(&mut self, at: u64) -> Vec<Output> {
        let mut outputs = Vec::new();
        if matches!(self.next(), Next::Retry { at: waits, .. } if waits == at) {
            self.retrying = Some((at, true));
            self.drive(&mut outputs);
        }
        outputs
    }

    /// How many times in a row the mind has failed in a way that may pass
    /// and waited to ask again: since its last reply or summary, or the
    /// owner's last prompt.
    fn retries(&self) -> usize {
        let run = self.items.iter().rev().take_while(|item| {
            !matches!(
                item,
                Item::Step { .. } | Item::Summary { .. } | Item::Prompt { from: None, .. }
            )
        });
        run.filter(|item| {
            matches!(
                item,
                Item::Failed {
                    retry_ms: Some(_),
                    ..
                }
            )
        })
        .count()
    }

    /// The failure the mind waits out before it asks its model again, if
    /// it does.
    fn retrying_now(&self) -> Option<Retrying> {
        let Next::Retry { at, after } = self.next() else {
            return None;
        };
        let Some(Item::Failed { error, .. }) = self.items.get(self.local(at)) else {
            return None;
        };
        Some(Retrying {
            error: error.clone(),
            retries: self.retries(),
            wait_ms: u64::try_from(after.as_millis()).unwrap_or(u64::MAX),
        })
    }

    /// Leaves out of every request from now on each image the window shows,
    /// those no step has seen included, and lets go of their data.
    fn leave_out_images(&mut self, outputs: &mut Vec<Output>) {
        if let Some(before) = after_images(&self.items, self.before) {
            self.append(Item::ImagesTrimmed { before }, outputs);
        }
    }

    /// Lets go of the data of every image the window no longer shows: those
    /// of results left out by a summary, a result trim or an image trim.
    /// The store keeps the original bytes.
    fn shed_images(&mut self) {
        let shown_from = images_shown_from(self.before, &self.items);
        for (at, item) in (self.before..).zip(self.items.iter_mut()) {
            if at >= shown_from {
                break;
            }
            item.shed_image_data();
        }
    }

    /// Stops the turn.
    ///
    /// The reply to a request the model is still answering is dropped, tool
    /// uses that had not become calls do not run, and every hand is told to
    /// cancel every call it runs. The mind is then paused: it stores what
    /// its hands return for those calls, and asks no model until it is
    /// prompted. A hand that is away is told when it next says hello. A mind
    /// with nothing to stop does nothing.
    ///
    /// Calls in the background stop too, stored as unknown and waking
    /// nothing. A mind at rest is not paused.
    pub fn interrupt(&mut self) -> Vec<Output> {
        let mut outputs = Vec::new();
        let background = self.background();
        let rests = self.asking.is_none() && matches!(self.next(), Next::Idle);
        if rests && background.is_empty() {
            return outputs;
        }
        self.give_up_asking(&mut outputs);
        self.unwatch(&mut outputs);
        // A message on its way may have arrived: its outcome is what the
        // mind it went to says.
        self.forgo_unstarted(
            "the turn was interrupted before this call started",
            &mut outputs,
        );
        // It ends now and wakes nothing; a result its hand sends later is only
        // acked.
        for call in &background {
            let why = Outcome::Unknown(STOPPED.into());
            self.returned(call.call, &call.hand, why, Some(Quiet::LetGo), &mut outputs);
        }
        // A mind at rest had no turn to stop: the returns say what was.
        if !rests {
            let item = Item::Paused {
                reason: INTERRUPTED.into(),
            };
            self.append(item, &mut outputs);
        }
        let background = background.into_iter().map(|call| (call.call, call.hand));
        let pending = self.pending().into_iter().map(|(id, hand, _)| (id, hand));
        for (id, hand) in pending.chain(background) {
            outputs.push(Output::Send {
                hand,
                message: FromMind::Cancel { id },
            });
        }
        outputs
    }

    /// The mind a message went to has it, or the child an end went to has
    /// ended, or neither could be done. `key` is the one the
    /// [`Output::Tell`] or [`Output::End`] carried. A message to a mind that
    /// has ended did not run, but an end did what it was for: a child that
    /// had ended, whoever ended it, has ended.
    pub fn told(&mut self, key: &str, result: Result<(), Untold>) -> Vec<Output> {
        let mut outputs = Vec::new();
        let Some(telling) = self.telling.take_if(|telling| telling.key == key) else {
            return outputs;
        };
        if self.outcome_of(&telling.tool_use).is_none() {
            let outcome = match result {
                Ok(()) | Err(Untold::Ended(_)) if telling.ends => {
                    Outcome::Output(json!({ "ended": telling.to }))
                }
                Ok(()) => Outcome::Output(json!({ "told": telling.to })),
                Err(ended @ Untold::Ended(_)) => Outcome::NotRun(ended.to_string()),
                Err(Untold::Failed(error)) => Outcome::Error(error),
            };
            let item = Item::Outcome {
                tool_use: telling.tool_use,
                call: None,
                outcome,
            };
            self.append(item, &mut outputs);
        }
        self.drive(&mut outputs);
        outputs
    }

    /// A mind the wait under `key` watches is at rest, and said `report`.
    /// A wait that has ended does nothing.
    pub fn rested(&mut self, key: &str, mind: &Name, report: Report) -> Vec<Output> {
        let mut outputs = Vec::new();
        let Some(watching) = self
            .watching
            .as_mut()
            .filter(|watching| watching.key == key)
        else {
            return outputs;
        };
        watching.reports.insert(mind.clone(), report);
        self.drive(&mut outputs);
        outputs
    }

    /// The `wait` under `key` has run out of time: `now` says what each
    /// mind it waits for is doing, as [`Status::report_now`] says it. What a
    /// mind said when it came to rest is kept, and one `now` leaves out is
    /// said to be working. A wait that has ended does nothing.
    pub fn timed_out(&mut self, key: &str, now: BTreeMap<Name, Report>) -> Vec<Output> {
        let mut outputs = Vec::new();
        if self
            .watching
            .as_ref()
            .is_none_or(|watching| watching.key != key)
        {
            return outputs;
        }
        self.hear_the_rest(now);
        self.drive(&mut outputs);
        outputs
    }

    /// Ends the wait in progress, if there is one, with what it has heard:
    /// each mind it has not heard from is doing what `now` says, or is
    /// working. The next drive stores what it heard.
    fn hear_the_rest(&mut self, mut now: BTreeMap<Name, Report>) {
        let unheard = self.watching();
        let Some(watching) = self.watching.as_mut() else {
            return;
        };
        for mind in unheard {
            let report = now.remove(&mind).unwrap_or(Report::Working);
            watching.reports.insert(mind, report);
        }
    }

    /// Ends the wait in progress, if there is one.
    fn unwatch(&mut self, outputs: &mut Vec<Output>) {
        if let Some(watching) = self.watching.take() {
            outputs.push(Output::Unwatch { key: watching.key });
        }
    }

    /// Lets a hand go from outside the conversation: a hand that died while
    /// it ran a call is how a turn would otherwise wait for ever. Every call
    /// it was sent and did not answer is stored as unknown, and the hand is
    /// refused from now on.
    pub fn release(&mut self, hand: &Name) -> Result<Vec<Output>, NoHand> {
        if !self.is_known(hand) {
            return Err(NoHand(hand.clone()));
        }
        let mut outputs = Vec::new();
        self.release_hand(
            hand,
            "it was released from outside the conversation",
            &mut outputs,
        );
        self.drive(&mut outputs);
        Ok(outputs)
    }

    /// Ends the mind, from outside its conversation or by its parent's `end`:
    /// its turn stops, every hand is let go, and from then on it asks its
    /// model nothing and takes no prompt. A tool use that had not started
    /// does not run, a call a hand was sent and did not answer is unknown,
    /// and a message on its way may have arrived. Once its end is stored,
    /// every child it forked or spawned is ended ([`Output::End`]), and so
    /// theirs as they end; a mind made from its history is no kin, and
    /// carries on. Its history stays, for the minds made from it. A mind that
    /// has ended does nothing.
    pub fn end(&mut self) -> Vec<Output> {
        let mut outputs = Vec::new();
        if self.ended {
            return outputs;
        }
        self.give_up_asking(&mut outputs);
        self.unwatch(&mut outputs);
        if let Some(telling) = self.telling.take()
            && self.outcome_of(&telling.tool_use).is_none()
        {
            // A child on its way to its end ends with this mind anyway.
            let outcome = if telling.ends {
                Outcome::Output(json!({ "ended": telling.to }))
            } else {
                Outcome::Unknown(format!(
                    "the mind ended before it heard whether {} had the message",
                    telling.to
                ))
            };
            let item = Item::Outcome {
                tool_use: telling.tool_use,
                call: None,
                outcome,
            };
            self.append(item, &mut outputs);
        }
        self.forgo_unstarted("the mind ended before this call started", &mut outputs);
        let hands: Vec<Name> = self
            .hands
            .iter()
            .filter(|(_, hand)| hand.released.is_none())
            .map(|(name, _)| name.clone())
            .collect();
        for hand in hands {
            self.release_hand(&hand, "the mind ended", &mut outputs);
        }
        self.append(Item::Ended, &mut outputs);
        for child in &self.kin.children {
            outputs.push(Output::End {
                mind: child.clone(),
                key: format!("{}/end/{child}", self.name),
            });
        }
        outputs
    }

    /// The first items of a mind made `from` another's history: the first
    /// `at` items of `from.mind`'s, keeping its hand `from.hand`. `tail` is
    /// that history's end as it was then, which a store's
    /// [`tail_at`](crate::Store::tail_at) gives, and `last_call` the
    /// highest id of a call `from.mind` has made by now.
    ///
    /// The new mind keeps `hand`, which says hello as it again. A clone in
    /// flight at `at` is `from.mind`'s: its outcome is unknown, on any
    /// hand, and so is that of a call in the background `at` holds without
    /// it. Every other hand stays with `from.mind`: each is let go, and a
    /// call it had not answered is unknown. Then the mind leaves
    /// `from.mind`'s kin: it has no parent and no children, forks from
    /// `settings` as one that starts from nothing, and numbers its calls
    /// above `last_call`, so that a hand restored from later than `at`
    /// reads them as new. When a switch had `from.mind` ask another model
    /// than `asks`, the model and effort the new mind is made with, a
    /// switch back to `asks` follows: the new mind asks what it was made
    /// with.
    pub fn branch(
        from: &MadeFrom,
        (start, items): (u64, Vec<Item>),
        last_call: CallId,
        settings: &Settings,
        asks: &Switch,
    ) -> Result<Vec<Item>, Unbranched> {
        let MadeFrom { mind: of, at, hand } = from;
        let length = start + index(items.len());
        if length < *at {
            return Err(Unbranched::Short {
                mind: of.clone(),
                length,
                at: *at,
            });
        }
        let mut mind = Self::whole(of.clone(), &[], start, items, settings.clone());
        if mind.ended {
            return Err(Unbranched::Ended {
                mind: of.clone(),
                at: *at,
            });
        }
        if !mind.is_known(hand) {
            return Err(Unbranched::NoHand {
                mind: of.clone(),
                hand: hand.clone(),
                at: *at,
            });
        }
        let mut outputs = Vec::new();
        // A clone in flight is the other mind's, and so is a call in the
        // background made at `at`, whose outcome had not yet ended its use.
        let unended: Vec<(CallId, String, bool)> = mind
            .round()
            .iter()
            .filter_map(|item| match item {
                Item::Call {
                    id,
                    tool_use,
                    capability,
                    background,
                    ..
                } if (capability == CLONE || *background)
                    && mind.outcome_of(tool_use).is_none() =>
                {
                    Some((*id, tool_use.clone(), *background))
                }
                _ => None,
            })
            .collect();
        for (id, tool_use, background) in unended {
            let why = if background {
                format!("{of} was starting it in the background when this mind was made from it")
            } else {
                format!(
                    "{of} was cloning a hand when this mind was made from it: the clone is {of}'s"
                )
            };
            let item = Item::Outcome {
                tool_use,
                call: Some(id),
                outcome: Outcome::Unknown(why),
            };
            mind.append(item, &mut outputs);
        }
        let others: Vec<Name> = mind
            .hands
            .iter()
            .filter(|(name, known)| *name != hand && known.released.is_none())
            .map(|(name, _)| name.clone())
            .collect();
        let why = format!("it stayed with {of} when this mind was made from it");
        for other in others {
            mind.release_hand(&other, &why, &mut outputs);
        }
        // It stays with the other mind; this one never hears how it ends.
        for call in mind.background() {
            let outcome = Outcome::Unknown(why.clone());
            mind.returned(
                call.call,
                &call.hand,
                outcome,
                Some(Quiet::LetGo),
                &mut outputs,
            );
        }
        let item = Item::Branched {
            from: of.clone(),
            at: *at,
            left: settings.max_forks,
            last_call: last_call.max(mind.last_call()),
        };
        mind.append(item, &mut outputs);
        if mind.switched.as_ref().is_some_and(|now| now != asks) {
            mind.append(Item::Switched(asks.clone()), &mut outputs);
        }
        Ok(outputs
            .into_iter()
            .filter_map(|output| match output {
                Output::Append(item) => Some(item),
                _ => None,
            })
            .collect())
    }

    /// A mind that holds `items`, from index `from`, with nothing shed. It
    /// first learns what `known` says, each item at its index: what came
    /// before `items`, as far as it tells of the hands and the kin.
    fn whole(
        name: Name,
        known: &[(u64, Item)],
        from: u64,
        items: Vec<Item>,
        settings: Settings,
    ) -> Self {
        let mut mind = Self {
            name,
            before: from,
            items,
            kin: Kin {
                forks_left: settings.max_forks,
                ..Kin::default()
            },
            ended: false,
            settings,
            hands: BTreeMap::new(),
            asking: None,
            telling: None,
            watching: None,
            switched: None,
            retrying: None,
            read: 0,
        };
        for (at, item) in known {
            note(&mut mind.hands, &mut mind.kin, &mut mind.ended, item, *at);
        }
        // What the last summary carries, then what came after it.
        let summary = mind
            .items
            .iter()
            .rposition(|item| matches!(item, Item::Summary { .. }));
        for (at, item) in (mind.before..).zip(&mind.items).skip(summary.unwrap_or(0)) {
            note(&mut mind.hands, &mut mind.kin, &mut mind.ended, item, at);
        }
        if let Some(to) = in_force(&mind.items).cloned() {
            mind.ask_with(to);
        }
        mind
    }

    /// Asks `to`'s model at its effort from the next request on.
    fn ask_with(&mut self, to: Switch) {
        self.settings.own.model = Some(to.model.clone());
        self.settings.own.effort.clone_from(&to.effort);
        self.switched = Some(to);
    }

    /// Forgets what the last summary replaced: every item before the index
    /// it names.
    fn shed(&mut self) {
        let from = self.items.iter().rev().find_map(|item| match item {
            Item::Summary { from, .. } => Some(*from),
            _ => None,
        });
        let Some(from) = from else {
            return;
        };
        let shed = self.local(from).min(self.items.len());
        self.items.drain(..shed);
        // The room the shed items took is given up with them.
        self.items.shrink_to_fit();
        self.before += index(shed);
        // What a hand could do before the items kept, but for the last of
        // it, no step the mind still holds was stored under.
        let before = self.before;
        for hand in self.hands.values_mut() {
            let old = hand.declared.iter().filter(|(at, _)| *at < before).count();
            hand.declared.drain(..old.saturating_sub(1));
        }
    }

    /// Where in the items this mind holds the item at `at` in the history
    /// is, or 0 for one that came before them.
    fn local(&self, at: u64) -> usize {
        usize::try_from(at.saturating_sub(self.before)).unwrap_or(usize::MAX)
    }

    fn append(&mut self, item: Item, outputs: &mut Vec<Output>) {
        let at = self.length();
        note(&mut self.hands, &mut self.kin, &mut self.ended, &item, at);
        if let Item::Switched(to) = &item {
            self.ask_with(to.clone());
        }
        let hides_images = matches!(
            item,
            Item::Trimmed { .. } | Item::ImagesTrimmed { .. } | Item::Summary { .. }
        );
        self.items.push(item.clone());
        outputs.push(Output::Append(item));
        if hides_images {
            self.shed_images();
        }
    }

    /// Does everything the history allows, up to the next thing to wait for.
    fn drive(&mut self, outputs: &mut Vec<Output>) {
        loop {
            match self.next() {
                Next::Skip { tool_use, why } => {
                    let item = Item::Outcome {
                        tool_use,
                        call: None,
                        outcome: Outcome::NotRun(why),
                    };
                    self.append(item, outputs);
                }
                Next::Issue {
                    tool_use,
                    hand,
                    call,
                    background,
                } => self.issue(tool_use, hand, call, background, outputs),
                Next::Cancel { tool_use, call } => self.cancel(tool_use, call, outputs),
                Next::Clone {
                    tool_use,
                    hand,
                    into,
                } => {
                    let id = self.last_call() + 1;
                    let boot = self
                        .hands
                        .get(&hand)
                        .map(|known| known.record.boot.clone())
                        .unwrap_or_default();
                    let into: Vec<Value> = match into {
                        Target::Hand(clone) => vec![json!({"mind": self.name, "hand": clone})],
                        Target::Children(count) => (0..count)
                            .map_while(|child| child_name(&self.name, &boot, id, child))
                            .map(|child| json!({"mind": child, "hand": hand}))
                            .collect(),
                    };
                    let call = Asked::new(CLONE, CLONE, json!({ "into": into }));
                    self.issue(tool_use, hand, call, false, outputs);
                }
                Next::Release { tool_use, hand } => {
                    self.release_hand(&hand, "the model released it", outputs);
                    let item = Item::Outcome {
                        tool_use,
                        call: None,
                        outcome: Outcome::Output(json!({ "released": hand })),
                    };
                    self.append(item, outputs);
                }
                Next::Reach { telling, output } => {
                    self.telling = Some(telling);
                    outputs.push(*output);
                }
                Next::Watch {
                    tool_use,
                    key,
                    minds,
                    timeout,
                } => {
                    self.watching = Some(Watching {
                        tool_use,
                        key: key.clone(),
                        reports: BTreeMap::new(),
                    });
                    outputs.push(Output::Watch {
                        key,
                        minds,
                        timeout,
                    });
                }
                Next::Waited { tool_use, reports } => {
                    self.unwatch(outputs);
                    let item = Item::Outcome {
                        tool_use,
                        call: None,
                        outcome: Outcome::Output(json!(reports)),
                    };
                    self.append(item, outputs);
                }
                Next::Ask if self.asking.is_none() && self.may_ask() => {
                    self.trim_due(outputs);
                    let (request, under, finishing) = self.request(outputs);
                    self.asking = Some(Asking {
                        seen: request.seen,
                        finishing,
                        summary: request.text_only,
                        images: request.messages.iter().flat_map(|m| &m.content).any(|part|
                            matches!(part, Content::ToolResult { images, .. } if !images.is_empty())
                        ),
                        under,
                    });
                    outputs.push(Output::Ask(request));
                    return;
                }
                Next::Retry { at, after } => return self.wait_out(at, after, outputs),
                Next::Await | Next::Away | Next::Ask | Next::Idle => return,
            }
        }
    }

    /// Has the host wait `after` before the mind asks again, after the
    /// failure at `at`: once for each failure, and again for a mind loaded
    /// mid-wait.
    fn wait_out(&mut self, at: u64, after: Duration, outputs: &mut Vec<Output>) {
        if self.retrying.is_none_or(|(told, _)| told != at) {
            self.retrying = Some((at, false));
            outputs.push(Output::Retry { at, after });
        }
    }

    /// Stores a call, then sends it. A call in the background ends its tool use
    /// in the same batch, so a host that stops between the two never holds one
    /// its tool use waits on.
    fn issue(
        &mut self,
        tool_use: String,
        hand: Name,
        Asked {
            capability,
            operation,
            input,
        }: Asked,
        background: bool,
        outputs: &mut Vec<Output>,
    ) {
        let call = Call {
            id: self.last_call() + 1,
            capability,
            operation,
            input,
        };
        let stored = Item::Call {
            id: call.id,
            hand: hand.clone(),
            tool_use: tool_use.clone(),
            capability: call.capability.clone(),
            operation: call.operation.clone(),
            input: call.input.clone(),
            background,
        };
        let id = call.id;
        self.append(stored, outputs);
        if background {
            let running = json!({ "call": id, "hand": hand, "running": RUNNING });
            let item = Item::Outcome {
                tool_use,
                call: Some(id),
                outcome: Outcome::Output(running),
            };
            self.append(item, outputs);
        }
        outputs.push(Output::Send {
            hand,
            message: FromMind::Call(call),
        });
    }

    /// Stops a call in the background for the model's `cancel`: stored as
    /// unknown, waking nothing, then its hand is told.
    fn cancel(&mut self, tool_use: String, call: Background, outputs: &mut Vec<Output>) {
        let outcome = Outcome::Unknown(CANCELLED.into());
        self.returned(call.call, &call.hand, outcome, Some(Quiet::LetGo), outputs);
        let item = Item::Outcome {
            tool_use,
            call: None,
            outcome: Outcome::Output(json!({ "cancelled": call.call })),
        };
        self.append(item, outputs);
        outputs.push(Output::Send {
            hand: call.hand,
            message: FromMind::Cancel { id: call.call },
        });
    }

    /// Stores how a call ended. A clone that the mind's own tools asked for
    /// is told to the model in their terms, and the children of a fork are
    /// made before the fork is stored.
    fn took(&mut self, id: CallId, tool_use: String, reply: Reply, outputs: &mut Vec<Output>) {
        let clone = self.round().iter().find_map(|item| match item {
            Item::Call {
                id: of,
                hand,
                capability,
                input,
                ..
            } if *of == id && capability == CLONE => Some((hand.clone(), input.clone())),
            _ => None,
        });
        let outcome = match (clone, reply) {
            (Some((hand, input)), Reply::Output(output) | Reply::Shown { output, .. }) => {
                let dirs = copied_to(&output);
                let into: Vec<(Name, Name)> = input["into"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|target| {
                        let name = |key: &str| Name::new(target[key].as_str()?).ok();
                        Some((name("mind")?, name("hand")?))
                    })
                    .collect();
                if into.iter().all(|(mind, _)| *mind == self.name) {
                    // The clone is this mind's hand from now on: tool uses
                    // for it wait until it says hello.
                    for (_, clone) in &into {
                        let item = Item::Cloned {
                            hand: clone.clone(),
                            from: hand.clone(),
                        };
                        self.append(item, outputs);
                    }
                    let told = json!({ "hand": into.first().map(|(_, clone)| clone) });
                    Outcome::Output(with(told, "dir", dirs.get(&self.name)))
                } else {
                    let children: Vec<Name> = into
                        .into_iter()
                        .map(|(mind, _)| mind)
                        .filter(|mind| self.is_own_child(mind))
                        .collect();
                    if children.is_empty() {
                        Outcome::Unknown("the clone was for minds that are not this one's".into())
                    } else {
                        self.forked(id, &tool_use, &hand, &children, &dirs, outputs);
                        return;
                    }
                }
            }
            (_, reply) => Outcome::from(reply),
        };
        let has_images = matches!(outcome, Outcome::Shown { .. });
        let item = Item::Outcome {
            tool_use,
            call: Some(id),
            outcome,
        };
        self.append(item, outputs);
        if has_images {
            self.trim_images(usize::MAX, outputs);
        }
    }

    /// A fork's clones exist: its children are made, then the fork stored.
    ///
    /// A fork's child shares the history up to the clone call, then starts
    /// with what of it is not its own. A spawn's shares none of it, and
    /// starts with what it would have learned from it, then its prompt: it
    /// numbers its calls above the clone call, as a fork's child does. A
    /// child given a model of its own is switched to it before its prompt.
    fn forked(
        &mut self,
        id: CallId,
        tool_use: &str,
        hand: &Name,
        children: &[Name],
        dirs: &BTreeMap<Name, String>,
        outputs: &mut Vec<Output>,
    ) {
        let used = self
            .last_step()
            .into_iter()
            .flat_map(|(_, content)| content)
            .find_map(|block| match block {
                Block::ToolUse {
                    id: of,
                    name,
                    input,
                } if of == tool_use => Some((name, input)),
                _ => None,
            });
        let asked = used
            .and_then(|(_, input)| crate::tools::children(input))
            .unwrap_or_default();
        // A mind tool is found by its exact name alone.
        let spawned = used.is_some_and(|(name, _)| name == MindTool::Spawn.name());
        let at = self
            .items
            .iter()
            .rposition(|item| matches!(item, Item::Call { id: of, .. } if *of == id));
        let shared = at.map_or(self.items.len(), |at| at + 1);
        let inherited = if spawned {
            0
        } else {
            self.before + index(shared)
        };
        // None of the shared ones runs on the hand cloned: it was free to
        // clone.
        let running = background(&self.items[..shared]);
        let (share, kept) = shares(self.kin.forks_left, index(children.len()));
        // The hands the child shares the history of, as they were at the
        // clone call: every one but the cloned stays with the parent.
        let others: Vec<Name> = self
            .hands
            .keys()
            .filter(|name| *name != hand && self.had(name, inherited))
            .cloned()
            .collect();
        for (child, asked) in children.iter().zip(asked) {
            let dir = dirs.get(child);
            let mut items = Vec::new();
            // What it shares refers to the fork, and to hands and calls
            // that stay with the parent.
            if !spawned {
                let told = json!({"you": child, "parent": self.name});
                items.push(Item::Outcome {
                    tool_use: tool_use.to_owned(),
                    call: Some(id),
                    outcome: Outcome::Output(with(told, "dir", dir)),
                });
                let why = format!(
                    "it stayed with {} when this mind was forked from it",
                    self.name
                );
                items.extend(others.iter().map(|other| Item::Released {
                    hand: other.clone(),
                    reason: why.clone(),
                }));
                items.extend(running.iter().map(|call| Item::Returned {
                    call: call.call,
                    hand: call.hand.clone(),
                    outcome: Outcome::Unknown(why.clone()),
                    quiet: Some(Quiet::LetGo),
                    woke: false,
                }));
            }
            items.push(Item::Parted {
                parent: self.name.clone(),
                left: share,
                last_call: spawned.then_some(id),
                child: spawned.then(|| child.clone()),
                dir: dir.filter(|_| spawned).cloned(),
            });
            let given = asked.switched();
            if spawned {
                items.extend(self.learned(shared, hand, given));
            } else {
                items.extend(given);
            }
            items.push(Item::Prompt {
                key: None,
                text: asked.prompt,
                from: Some(self.name.clone()),
            });
            outputs.push(Output::Fork(Fork {
                name: child.clone(),
                parent: self.name.clone(),
                inherited,
                items,
            }));
        }
        let told = json!({ "children": children });
        let dirs = Some(dirs).filter(|dirs| !dirs.is_empty());
        let item = Item::Outcome {
            tool_use: tool_use.to_owned(),
            call: Some(id),
            outcome: Outcome::Output(with(told, "dirs", dirs)),
        };
        self.append(item, outputs);
        let item = Item::Forked {
            children: children.to_vec(),
            left: kept,
        };
        self.append(item, outputs);
    }

    /// What a fork's child that shares the first `shared` items it holds
    /// learns from them, and a spawn's is told: the model this mind asks
    /// then, unless it was `given` one of its own, and the hand it is forked
    /// onto, which it waits for until its clone says hello.
    fn learned(&self, shared: usize, hand: &Name, given: Option<Item>) -> Vec<Item> {
        let asks = in_force(&self.items[..shared]);
        let switched = given.or_else(|| asks.cloned().map(Item::Switched));
        let attached = self.hands.get(hand).map(|known| Item::Attached {
            hand: hand.clone(),
            boot: known.record.boot.clone(),
            capabilities: declared_before(known, self.position(shared)).to_vec(),
        });
        switched.into_iter().chain(attached).collect()
    }

    /// Stores a call's outcome as unknown. A clone that may have been made
    /// is told as such: a fork's children may exist, so the model is told
    /// their names, and their share of the budget is spent.
    fn unknown(&mut self, id: CallId, tool_use: String, why: &str, outputs: &mut Vec<Output>) {
        let into = self.round().iter().find_map(|item| match item {
            Item::Call {
                id: of,
                capability,
                input,
                ..
            } if *of == id && capability == CLONE => Some(input["into"].clone()),
            _ => None,
        });
        let children: Vec<Name> = into
            .iter()
            .flat_map(|into| into.as_array().into_iter().flatten())
            .filter_map(|target| Name::new(target["mind"].as_str()?).ok())
            .filter(|mind| self.is_own_child(mind))
            .collect();
        let outcome = if children.is_empty() {
            Outcome::Unknown(why.into())
        } else {
            Outcome::Unknown(format!(
                "{why}; it may have made the child minds {}, which then work on their own",
                join(&children)
            ))
        };
        let item = Item::Outcome {
            tool_use,
            call: Some(id),
            outcome,
        };
        self.append(item, outputs);
        if !children.is_empty() {
            let (_, kept) = shares(self.kin.forks_left, index(children.len()));
            let item = Item::Forked {
                children,
                left: kept,
            };
            self.append(item, outputs);
        }
    }

    fn release_hand(&mut self, hand: &Name, reason: &str, outputs: &mut Vec<Output>) {
        let why = "the hand was released before it answered";
        for (id, of, tool_use) in self.pending() {
            if of == *hand {
                self.unknown(id, tool_use, why, outputs);
            }
        }
        // The mind let it go, so it wakes nothing.
        for call in self.background() {
            if call.hand == *hand {
                let why = Outcome::Unknown(why.into());
                self.returned(call.call, hand, why, Some(Quiet::LetGo), outputs);
            }
        }
        let item = Item::Released {
            hand: hand.clone(),
            reason: reason.into(),
        };
        self.append(item, outputs);
        outputs.push(Output::Close {
            hand: hand.clone(),
            refusal: Refusal::Released,
        });
    }

    fn next(&self) -> Next {
        // A mind that has ended does nothing more.
        if self.ended {
            return Next::Idle;
        }
        let step = self
            .items
            .iter()
            .enumerate()
            .rev()
            .find_map(|(at, item)| match item {
                Item::Step {
                    seen,
                    content,
                    stop,
                    ..
                } => Some((at, *seen, content, *stop)),
                _ => None,
            });
        if let Some((at, seen, content, stop)) = step
            && let Some(next) = self.next_in(at, seen, content, stop, &self.background())
        {
            return next;
        }

        // The round is closed. A pause or a failure after the last step holds
        // the mind until a prompt follows it, or, for a failure, until a
        // prompt the request that failed did not see: one stored while a
        // summary was written comes before the failure of that summary.
        let round_at = step.map_or(0, |(at, ..)| at);
        let mut gate = self.items[round_at..]
            .iter()
            .rposition(|item| matches!(item, Item::Paused { .. } | Item::Failed { .. }))
            .map(|gate| round_at + gate);
        // A failure that may pass holds the mind only for its wait, unless
        // the owner prompts after it: once the wait is over, the mind asks
        // again as it did before the failure. A message from the parent or
        // a child waits for it.
        if let Some(at) = gate
            && let Item::Failed {
                retry_ms: Some(wait),
                ..
            } = &self.items[at]
            && !(self.items[at..].iter())
                .any(|item| matches!(item, Item::Prompt { from: None, .. }))
        {
            let failed = self.position(at);
            if self.retrying != Some((failed, true)) {
                return Next::Retry {
                    at: failed,
                    after: Duration::from_millis(*wait),
                };
            }
            gate = None;
        }
        let unseen_from = match (gate, step) {
            (Some(gate), _) => match &self.items[gate] {
                Item::Failed { seen, .. } => self.local(*seen).clamp(round_at, gate + 1),
                _ => gate,
            },
            (None, Some((_, seen, ..))) => self.local(seen),
            (None, None) => 0,
        };
        // A return wakes the mind unless it is quiet, or a pause or a failure
        // holds it.
        let prompted = self.items.iter().skip(unseen_from).any(|item| match item {
            Item::Prompt { .. } => true,
            Item::Returned { quiet: None, .. } => gate.is_none(),
            _ => false,
        });
        let owes_results = gate.is_none()
            && step.is_some_and(|(_, _, content, _)| {
                content
                    .iter()
                    .any(|block| matches!(block, Block::ToolUse { .. }))
            });
        if prompted || owes_results {
            Next::Ask
        } else {
            Next::Idle
        }
    }

    /// What the tool uses of the step at `at` call for next, or nothing
    /// once every one of them has ended.
    ///
    /// A use that names no hand runs only where the tools the model was
    /// shown when it was asked (`seen`) would have sent it: hands that came,
    /// went or changed what they can do while it answered may not move it.
    /// No hand runs anything while it runs a call of the `background` given.
    fn next_in(
        &self,
        at: usize,
        seen: u64,
        content: &[Block],
        stop: Stop,
        background: &[Background],
    ) -> Option<Next> {
        let stored = self.position(at);
        let table = self.table_at(stored);
        let asked = self.table_at(seen);
        // Read once: a step may hold thousands of uses.
        let (ended, called) = self.uses_begun();
        // Hands an earlier tool use of this step still waits on.
        let mut busy = BTreeSet::new();
        let mut waiting = false;
        // The first of the mind's own tools that has not ended. The others
        // wait their turn.
        let mut own = None;
        // A fork or a spawn runs alone among the mind's own tools: one that
        // has not ended, or is a call.
        let fork = content.iter().find_map(|block| match block {
            Block::ToolUse { id, name, input }
                if !ended.contains(id.as_str()) || called.contains_key(id.as_str()) =>
            {
                let named = split(input).0;
                let meant = Self::meant(&table, name, named.as_ref());
                matches!(meant, Some((Does::Mind(tool), _)) if tool.makes_minds()).then_some(id)
            }
            Block::ToolUse { .. } | Block::Text { .. } | Block::Other { .. } => None,
        });
        for block in content {
            let Block::ToolUse { id, name, input } = block else {
                continue;
            };
            if ended.contains(id.as_str()) {
                continue;
            }
            // A use that became a call is the call's, whatever the tools are
            // called now: it waits for its result on its hand.
            if let Some(hand) = called.get(id.as_str()) {
                busy.insert((*hand).clone());
                waiting = true;
                continue;
            }
            let skip = |why: String| {
                Some(Next::Skip {
                    tool_use: id.clone(),
                    why,
                })
            };
            if let Some(why) = unasked(stop, input) {
                return skip(why.into());
            }
            let (named, rest) = split(input);
            let implicit = named.is_none();
            let Some((does, holders)) = Self::meant(&table, name, named.as_ref()) else {
                return skip(not_meant(&table, name));
            };
            if let Some(why) = Self::meant_else(&asked, name, named.as_ref(), does) {
                return skip(why);
            }
            match does {
                Does::Mind(_) if fork.is_some_and(|fork| fork != id) => {
                    return skip(ALONE.into());
                }
                Does::Mind(tool) => {
                    if own.is_none() {
                        own = Some((id, *tool, input));
                    }
                }
                Does::Hand {
                    capability,
                    operation,
                } => {
                    let hand = match self.hand_for(&table, named, holders, name) {
                        Ok(hand) => hand,
                        Err(why) => return skip(why),
                    };
                    if implicit && let Some(why) = Self::moved_since(&asked, name, &hand) {
                        return skip(why);
                    }
                    if let Some(why) = self.occupied(background, &hand) {
                        return skip(why);
                    }
                    if busy.contains(&hand) || !self.is_attached(&hand) {
                        busy.insert(hand);
                        waiting = true;
                        continue;
                    }
                    // A hand that came back unable to do what this use was
                    // routed to it for is not given it, and no other is.
                    if !self.can_now(&hand, capability, operation) {
                        return skip(format!(
                            "{hand} can no longer do {name}: it came back without it after this was asked. \
                             Ask again if it is still needed."
                        ));
                    }
                    return Some(Next::Issue {
                        tool_use: id.clone(),
                        hand,
                        call: Asked::new(capability, operation, rest),
                        background: false,
                    });
                }
            }
        }
        // The mind's own tools run once every hand tool of their step has
        // ended, so nothing runs on any hand while one is cloned, and one at
        // a time.
        match own {
            _ if busy.iter().any(|hand| self.is_attached(hand)) => Some(Next::Await),
            _ if waiting => Some(Next::Away),
            Some((id, tool, input)) => {
                Some(self.own(id, tool, input, at, &table, &asked, background))
            }
            None => None,
        }
    }

    /// What the mind's own tool `tool`, used as `id` with `input` in the
    /// step at `step_at`, does next. `shown` is the table the model was
    /// shown and where in the history it was, when that is still known;
    /// `background`, the calls running in the background.
    #[expect(
        clippy::too_many_arguments,
        reason = "each is what next_in has already worked out for the step"
    )]
    fn own(
        &self,
        id: &str,
        tool: MindTool,
        input: &Value,
        step_at: usize,
        table: &Table,
        shown: &Table,
        background: &[Background],
    ) -> Next {
        let skip = |why: String| Next::Skip {
            tool_use: id.to_owned(),
            why,
        };
        let (named, rest) = split(input);
        let implicit = named.is_none();
        match tool {
            MindTool::Tell => return self.tell(id, &rest, step_at),
            MindTool::Wait => return self.wait(id, &rest, step_at),
            MindTool::End => return self.end_child(id, &rest, step_at),
            MindTool::Background => {
                return self.in_background(id, named, &rest, (table, shown), background);
            }
            MindTool::Cancel => return cancel(id, &rest, background),
            MindTool::Fork | MindTool::Spawn | MindTool::CloneHand | MindTool::ReleaseHand => {}
        }
        if tool == MindTool::ReleaseHand {
            return match named {
                Some(Ok(hand)) if self.is_known(&hand) => Next::Release {
                    tool_use: id.to_owned(),
                    hand,
                },
                Some(Ok(hand)) => skip(format!(
                    "there is no hand named {hand}. {}",
                    self.hands_line()
                )),
                _ => skip(format!("say which hand to let go. {}", self.hands_line())),
            };
        }
        let cloners = table
            .find(tool.name())
            .map_or(&[][..], |(_, cloners)| cloners);
        let hand = match self.clone_source(named, cloners) {
            Ok(hand) => hand,
            Err(why) => return skip(why),
        };
        if implicit && let Some(why) = Self::moved_since(shown, tool.name(), &hand) {
            return skip(why);
        }
        let into = if tool.makes_minds() {
            // Ignored, a model put here would leave every child on its
            // parent's, and look as if it had been taken.
            let mut keys = rest.as_object().into_iter().flat_map(Map::keys);
            if let Some(key) = keys.find(|key| *key != "prompts") {
                return skip(format!(
                    "{} takes no {key} beside prompts: a child's model and effort go inside its \
                     own object in prompts, as {{\"prompt\", \"model\", \"effort\"}}",
                    tool.name()
                ));
            }
            let Some(children) = children(&rest) else {
                return skip(prompts_are(&self.settings.models));
            };
            if let Some(why) = children.iter().find_map(|child| self.refused_model(child)) {
                return skip(why);
            }
            let count = children.len();
            if let Some(left) = self.kin.forks_left
                && index(count) > left
            {
                return skip(format!(
                    "this mind may make {left} more child minds, and this asked for {count}"
                ));
            }
            Target::Children(count)
        } else {
            if self.clones() >= self.settings.max_clones {
                return skip(format!(
                    "this mind has all the clones it may: {}",
                    self.settings.max_clones
                ));
            }
            let clone = match &rest["name"] {
                Value::Null => self.clone_name(&hand),
                Value::String(name) => Name::new(name.as_str()).ok(),
                _ => None,
            };
            match clone {
                Some(clone) if !self.hands.contains_key(&clone) => Target::Hand(clone),
                Some(clone) => return skip(format!("a hand is already named {clone}")),
                None => return skip("that cannot name a hand".into()),
            }
        };
        if let Some(why) = self.occupied(background, &hand) {
            return skip(why);
        }
        if !self.is_attached(&hand) {
            return Next::Away;
        }
        // A hand that came back unable to be cloned is not sent a clone call.
        if !self.can_clone_now(&hand) {
            return skip(format!(
                "{hand} can no longer be cloned: it came back without it after this was asked. \
                 Ask again if it is still needed."
            ));
        }
        Next::Clone {
            tool_use: id.to_owned(),
            hand,
            into,
        }
    }

    /// Why `child` may not be made to ask the model it was given: the host
    /// does not offer it. An effort is in its model's words, so it is refused
    /// without one.
    fn refused_model(&self, child: &Child) -> Option<String> {
        let effort = child.effort.as_deref();
        match &child.model {
            Some(model) => offers(&self.settings.models, model, effort)
                .err()
                .map(|refused| refused.to_string()),
            None => effort.map(|effort| {
                format!(
                    "say which model works at the effort {effort}. Yours is {}.",
                    self.asks().0.unwrap_or("the host's own")
                )
            }),
        }
    }

    /// The hand a `fork`, `spawn` or `clone_hand` use clones: the one it
    /// names, or the only one of `cloners`, the hands that could be when the
    /// step was stored. It runs only on a hand the mind still has.
    fn clone_source(
        &self,
        named: Option<Result<Name, String>>,
        cloners: &[Name],
    ) -> Result<Name, String> {
        let able = self.able("be cloned", cloners);
        let hand = match named {
            Some(Ok(hand)) => hand,
            Some(Err(bad)) => {
                return Err(format!(
                    "{bad} is not the name of a hand. {}",
                    self.hands_line()
                ));
            }
            None => Self::only_cloner(cloners)
                .ok_or_else(|| format!("say which hand to clone. {able}"))?,
        };
        if !cloners.contains(&hand) {
            return Err(format!("{hand} cannot be cloned. {able}"));
        }
        if !self.is_known(&hand) {
            return Err(format!(
                "there is no hand named {hand}: it was let go after this was asked. {}",
                self.hands_line()
            ));
        }
        Ok(hand)
    }

    /// The hand a clone that names none is of: the only one that could be.
    fn only_cloner(cloners: &[Name]) -> Option<Name> {
        match cloners {
            [only] => Some(only.clone()),
            _ => None,
        }
    }

    /// What `tell`, used as `id` with `input` in the step at `step_at`,
    /// does next.
    fn tell(&self, id: &str, input: &Value, step_at: usize) -> Next {
        let skip = |why: String| Next::Skip {
            tool_use: id.to_owned(),
            why,
        };
        if self.kin.parent.is_none() && self.kin.children.is_empty() {
            return skip("this mind has no parent or children to tell".into());
        }
        let to = input["mind"].as_str().and_then(|to| Name::new(to).ok());
        let Some(to) = to.filter(|to| self.is_kin(to)) else {
            return skip(format!(
                "say which mind to tell: your parent or one of your children. {}",
                self.kin_line()
            ));
        };
        let Some(text) = input["text"]
            .as_str()
            .filter(|text| !text.trim().is_empty())
        else {
            return skip("say what to tell them".into());
        };
        // The same message is the same prompt, however often it is said.
        let key = format!("{}/{}/{id}", self.name, self.before + index(step_at));
        if self
            .telling
            .as_ref()
            .is_some_and(|telling| telling.key == key)
        {
            return Next::Await;
        }
        Next::Reach {
            telling: Telling {
                tool_use: id.to_owned(),
                to: to.clone(),
                key: key.clone(),
                ends: false,
            },
            output: Box::new(Output::Tell {
                to,
                key,
                text: text.to_owned(),
            }),
        }
    }

    /// What `end`, used as `id` with `input` in the step at `step_at`, does
    /// next. Only one of the mind's own children is ended.
    fn end_child(&self, id: &str, input: &Value, step_at: usize) -> Next {
        let mind = input["mind"].as_str().and_then(|mind| Name::new(mind).ok());
        let Some(mind) = mind.filter(|mind| self.kin.children.contains(mind)) else {
            return Next::Skip {
                tool_use: id.to_owned(),
                why: format!("a mind ends only its own children. {}", self.kin_line()),
            };
        };
        // The same end is the same, however often it is asked for.
        let key = format!("{}/{}/{id}", self.name, self.before + index(step_at));
        if self
            .telling
            .as_ref()
            .is_some_and(|telling| telling.key == key)
        {
            return Next::Await;
        }
        Next::Reach {
            telling: Telling {
                tool_use: id.to_owned(),
                to: mind.clone(),
                key: key.clone(),
                ends: true,
            },
            output: Box::new(Output::End { mind, key }),
        }
    }

    /// Routes `background` as a use of the tool it names would be: with no hand
    /// named, only where the tools `shown` would have sent it.
    fn in_background(
        &self,
        id: &str,
        named: Option<Result<Name, String>>,
        input: &Value,
        (table, shown): (&Table, &Table),
        background: &[Background],
    ) -> Next {
        let skip = |why: String| Next::Skip {
            tool_use: id.to_owned(),
            why,
        };
        let Some(tool) = input["tool"].as_str() else {
            return skip("say which hand tool to run in the background, as tool".into());
        };
        // A model may give the input as JSON in a string.
        let given = match &input["input"] {
            Value::String(text) => serde_json::from_str(text).unwrap_or(Value::Null),
            given => given.clone(),
        };
        let (inner_named, inner) = match given {
            Value::Null if !input["input"].is_string() => (None, json!({})),
            object @ Value::Object(_) if !too_deep(&object) => split(&object),
            _ => {
                return skip(format!(
                    "give input as an object of what {tool} takes, such as {{\"command\": \"ls\"}} for bash"
                ));
            }
        };
        let named = named.or(inner_named);
        let implicit = named.is_none();
        let Some((does, holders)) = Self::meant(table, tool, named.as_ref()) else {
            return skip(not_meant(table, tool));
        };
        if let Some(why) = Self::meant_else(shown, tool, named.as_ref(), does) {
            return skip(why);
        }
        let Does::Hand {
            capability,
            operation,
        } = does
        else {
            return skip(format!(
                "{tool} is not a hand tool: give tool as one of your hand tools"
            ));
        };
        let hand = match self.hand_for(table, named, holders, tool) {
            Ok(hand) => hand,
            Err(why) => return skip(why),
        };
        if implicit && let Some(why) = Self::moved_since(shown, tool, &hand) {
            return skip(why);
        }
        if let Some(why) = self.occupied(background, &hand) {
            return skip(why);
        }
        if !self.is_attached(&hand) {
            return Next::Away;
        }
        if !self.can_now(&hand, capability, operation) {
            return skip(format!(
                "{hand} can no longer do {tool}: it came back without it after this was asked. \
                 Ask again if it is still needed."
            ));
        }
        Next::Issue {
            tool_use: id.to_owned(),
            hand,
            call: Asked::new(capability, operation, inner),
            background: true,
        }
    }

    /// What `wait`, used as `id` with `input` in the step at `step_at`,
    /// does next.
    fn wait(&self, id: &str, input: &Value, step_at: usize) -> Next {
        let waited = self
            .waited_for(input)
            .and_then(|minds| Ok((minds, wait_time(input)?)));
        let (minds, timeout) = match waited {
            Ok(waited) => waited,
            Err(why) => {
                return Next::Skip {
                    tool_use: id.to_owned(),
                    why,
                };
            }
        };
        let Some(watching) = self
            .watching
            .as_ref()
            .filter(|watching| watching.tool_use == id)
        else {
            return Next::Watch {
                tool_use: id.to_owned(),
                key: format!("{}/{id}", self.before + index(step_at)),
                minds,
                // A message the step had not seen ends the wait at once.
                timeout: if self.told_since(step_at) {
                    Duration::ZERO
                } else {
                    timeout
                },
            };
        };
        let reports: Option<BTreeMap<Name, Report>> = minds
            .into_iter()
            .map(|mind| {
                let report = watching.reports.get(&mind)?.clone();
                Some((mind, report))
            })
            .collect();
        match reports {
            Some(reports) => Next::Waited {
                tool_use: id.to_owned(),
                reports,
            },
            None => Next::Await,
        }
    }

    /// Whether the parent or a child has said anything the model had not
    /// read when it was asked for the step at `step_at`.
    fn told_since(&self, step_at: usize) -> bool {
        let Some(Item::Step { seen, .. }) = self.items.get(step_at) else {
            return false;
        };
        self.items
            .iter()
            .skip(self.local(*seen))
            .any(|item| matches!(item, Item::Prompt { from: Some(_), .. }))
    }

    /// The children a `wait` with `input` is for: those it names, or all.
    fn waited_for(&self, input: &Value) -> Result<Vec<Name>, String> {
        if self.kin.children.is_empty() {
            return Err("this mind has no children to wait for".into());
        }
        let minds = match &input["minds"] {
            Value::Null => self.kin.children.clone(),
            Value::Array(minds) => {
                let mut named = Vec::new();
                for mind in minds {
                    let mind = mind.as_str().and_then(|mind| Name::new(mind).ok());
                    match mind {
                        Some(mind) if self.kin.children.contains(&mind) => {
                            if !named.contains(&mind) {
                                named.push(mind);
                            }
                        }
                        _ => {
                            return Err(format!(
                                "a mind is waited for only by its parent. {}",
                                self.kin_line()
                            ));
                        }
                    }
                }
                named
            }
            _ => return Err("minds is a list of your children's names".into()),
        };
        if minds.is_empty() {
            return Err(format!(
                "say which children to wait for. {}",
                self.kin_line()
            ));
        }
        Ok(minds)
    }

    /// Whether `mind` could be a child of this mind's: one under its root
    /// and not itself. A clone for any other is not this mind's to count.
    fn is_own_child(&self, mind: &Name) -> bool {
        *mind != self.name && mind.root() == self.name.root()
    }

    fn is_kin(&self, mind: &Name) -> bool {
        self.kin.parent.as_ref() == Some(mind) || self.kin.children.contains(mind)
    }

    /// The minds this one can talk to, as a tool use that named a wrong one
    /// is told them.
    fn kin_line(&self) -> String {
        let parent = self.kin.parent.as_ref().map_or_else(
            || "You have no parent.".to_owned(),
            |parent| format!("Your parent is {parent}."),
        );
        if self.kin.children.is_empty() {
            format!("{parent} You have no children.")
        } else {
            format!("{parent} Your children are {}.", join(&self.kin.children))
        }
    }

    /// The hand a hand tool's use runs on. A use that names none means the
    /// only hand, of those the mind had when the step was stored, that can
    /// do the tool; or, when none of them could, the only hand it had.
    fn hand_for(
        &self,
        table: &Table,
        named: Option<Result<Name, String>>,
        holders: &[Name],
        tool: &str,
    ) -> Result<Name, String> {
        let able = self.able(&format!("do {tool}"), holders);
        let hand = match (named, holders) {
            (Some(Ok(hand)), _) => hand,
            (Some(Err(bad)), _) => {
                return Err(format!("{bad} is not the name of a hand. {able}"));
            }
            (None, [only]) => only.clone(),
            (None, _) => return Err(format!("say which hand runs this. {able}")),
        };
        if !self.is_known(&hand) {
            return Err(format!("there is no hand named {hand}. {able}"));
        }
        if !holders.contains(&hand) {
            // Hands that came since may have renamed what it meant.
            let theirs = table.renamed(tool, &hand);
            let now = if theirs.is_empty() {
                String::new()
            } else {
                format!(" {hand}'s {tool} is now named {}.", theirs.join(", "))
            };
            return Err(format!("{hand} cannot do {tool}. {able}{now}"));
        }
        Ok(hand)
    }

    /// The hands that can do `what`, as a tool use that named a wrong one is
    /// told them: those of `holders`, the hands that could when the step was
    /// stored, not let go since, or every hand if none is left.
    fn able(&self, what: &str, holders: &[Name]) -> String {
        let left: Vec<Name> = holders
            .iter()
            .filter(|hand| self.is_known(hand))
            .cloned()
            .collect();
        if left.is_empty() {
            self.hands_line()
        } else {
            format!("These hands can {what}: {}.", join(&left))
        }
    }

    /// The tool a use named `name` means. A name that hands coming or going
    /// have made mean more than one tool means the one of the hand the use
    /// names.
    fn meant<'t>(
        table: &'t Table,
        name: &str,
        named: Option<&Result<Name, String>>,
    ) -> Option<(&'t Does, &'t [Name])> {
        let found = table.find_all(name);
        if let [only] = found.as_slice() {
            return Some(*only);
        }
        let Some(Ok(hand)) = named else {
            return None;
        };
        let mut theirs = found
            .into_iter()
            .filter(|(_, holders)| holders.contains(hand));
        theirs.next().filter(|_| theirs.next().is_none())
    }

    /// Where the item at `at` in this mind's items is in the history.
    fn position(&self, at: usize) -> u64 {
        self.before + index(at)
    }

    /// Whether the mind had `hand`, not released, at `at` in the history:
    /// it joined before that item and was not let go before it.
    fn had(&self, hand: &Name, at: u64) -> bool {
        self.hands.get(hand).is_some_and(|hand| {
            hand.joined < at && hand.released.is_none_or(|released| released >= at)
        })
    }

    /// The tools the mind's hands offered at `at` in the history: each hand
    /// it had then, with what that hand could do then. A tool use is routed
    /// by the table at its step, so hands that come, go or change what they
    /// can do after its step never change where it runs; and it runs only
    /// where the table the model was shown would have sent it.
    fn table_at(&self, at: u64) -> Table {
        Table::new(
            self.hands
                .iter()
                .filter(|(name, _)| self.had(name, at))
                .map(|(name, hand)| (name, declared_before(hand, at))),
            self.kin.parent.is_some(),
            !self.kin.children.is_empty(),
            &self.settings.tools,
            &self.settings.models,
        )
    }

    /// Why a use of `name` may not run as `does`: the tools the model was
    /// shown when it was asked (`asked`) gave the name another meaning. A
    /// hand the use names says only where it runs, never what.
    fn meant_else(
        asked: &Table,
        name: &str,
        named: Option<&Result<Name, String>>,
        does: &Does,
    ) -> Option<String> {
        let then = Self::meant(asked, name, named).map(|(then, _)| then);
        (then != Some(does)).then(|| {
            format!(
                "{name} meant another tool when this was asked, but the hands changed while the \
                 model answered. Ask again if it is still needed."
            )
        })
    }

    /// Why a use of `name` that names no hand may not run on `hand`: the tools
    /// the model was shown when it was asked would have sent it elsewhere, or
    /// nowhere. What it means is [`meant_else`](Self::meant_else)'s to check.
    fn moved_since(asked: &Table, name: &str, hand: &Name) -> Option<String> {
        let then = match Self::meant(asked, name, None) {
            Some((_, [only])) => Some(only),
            _ => None,
        };
        (then != Some(hand)).then(|| moved(name, then.cloned(), hand))
    }

    /// Whether `hand` can do `operation` of `capability` now.
    fn can_now(&self, hand: &Name, capability: &str, operation: &str) -> bool {
        self.hands.get(hand).is_some_and(|hand| {
            hand.record.capabilities.iter().any(|declared| {
                declared.name == capability
                    && declared
                        .operations
                        .iter()
                        .any(|declared| declared.name == operation)
            })
        })
    }

    /// Whether `hand` can be cloned now.
    fn can_clone_now(&self, hand: &Name) -> bool {
        self.hands.get(hand).is_some_and(|hand| {
            hand.record
                .capabilities
                .iter()
                .any(|declared| declared.name == CLONE)
        })
    }

    /// The hands, as a tool use that named a wrong one is told them.
    fn hands_line(&self) -> String {
        let hands: Vec<Name> = self
            .hands
            .iter()
            .filter(|(_, hand)| hand.released.is_none())
            .map(|(name, _)| name.clone())
            .collect();
        if hands.is_empty() {
            "You have no hands.".into()
        } else {
            format!("Your hands are: {}.", join(&hands))
        }
    }

    /// A name for a clone of `hand`: `<hand>-<n>`, the lowest `n` from 2 no
    /// hand has had.
    fn clone_name(&self, hand: &Name) -> Option<Name> {
        // Of one more name than there are hands, one is free.
        (2..=self.hands.len() + 2)
            .map(|n| Name::new(format!("{hand}-{n}")))
            .find(|name| {
                name.as_ref()
                    .map_or(true, |name| !self.hands.contains_key(name))
            })?
            .ok()
    }

    /// Whether the mind may ask its model: while a hand is connected, or
    /// once it has let every hand it had go. A mind that has never had a
    /// hand waits for its first, and one that has ended asks nothing.
    fn may_ask(&self) -> bool {
        !self.ended
            && (self.hands.values().any(|hand| hand.attached)
                || (!self.hands.is_empty() && self.unreleased() == 0))
    }

    fn is_known(&self, hand: &Name) -> bool {
        self.hands
            .get(hand)
            .is_some_and(|hand| hand.released.is_none())
    }

    fn is_attached(&self, hand: &Name) -> bool {
        self.hands.get(hand).is_some_and(|hand| hand.attached)
    }

    fn unreleased(&self) -> usize {
        self.hands
            .values()
            .filter(|hand| hand.released.is_none())
            .count()
    }

    /// The clones it made with `clone_hand` and has not released.
    fn clones(&self) -> usize {
        self.hands
            .values()
            .filter(|hand| hand.record.cloned && hand.released.is_none())
            .count()
    }

    fn table(&self) -> Table {
        self.table_at(self.length())
    }

    /// Record a new visual stop before building the next request and its
    /// fingerprint. The request is for a step or for a summary
    /// when the conversation has outgrown what one request may hold. The
    /// fingerprint is taken from the request as it is sent, and decides
    /// whose reasoning its messages carry.
    fn request(&mut self, outputs: &mut Vec<Output>) -> (ModelRequest, String, bool) {
        if crate::repetition::visual_loop(&self.items) {
            let text = "Repeated actions show no visible progress. Tools have stopped for this turn. \
                        Briefly report what was verified and what remains unresolved. \
                        A new prompt starts a new attempt.";
            self.append(Item::Stalled { text: text.into() }, outputs);
        }
        let mut request = self.unsaid();
        // Keep the tool definitions for providers that validate previous tool
        // uses against this request. Only the mind can dispatch a new call.
        let under = request.fingerprint();
        let max = self.settings.max_results;
        let images = self.settings.images;
        request.messages = window(&self.items, self.before, max, images, &under);
        if self.is_full(&request.messages) {
            request.messages = to_summarise(&self.items, self.before, SUMMARISE, max, &under);
            request.text_only = true;
        }
        // A summary precedes a visible answer. The stored stop survives it,
        // including across reloads and retries without images.
        let finishing = !request.text_only && crate::repetition::finishing(&self.items);
        (request, under, finishing)
    }

    /// The model the mind asks now, and how hard it works: its last switch's,
    /// or what it was made with. A model its host no longer offers gives way
    /// to the host's own, at the host's effort, and not in the history: a
    /// host that offers it again has the mind ask it again.
    fn asks(&self) -> (Option<&str>, Option<&str>) {
        let (own, models) = (&self.settings.own, &self.settings.models);
        let gone = |model: &str| models.iter().all(|offered| offered.name != model);
        match (own.model.as_deref(), models.first()) {
            (Some(model), Some(hosts)) if gone(model) => (Some(&hosts.name), None),
            (model, _) => (model, own.effort.as_deref()),
        }
    }

    /// The next request with no messages yet: what its fingerprint is
    /// taken from.
    fn unsaid(&self) -> ModelRequest {
        let (model, effort) = self.asks();
        ModelRequest {
            seen: self.length(),
            model: model.map(str::to_owned),
            effort: effort.map(str::to_owned),
            system: self.settings.own.system.clone(),
            messages: Vec::new(),
            tools: self.table().tools(),
            text_only: false,
        }
    }

    /// The fingerprint whose steps' reasoning a request sends whole: the
    /// next request's when the model the mind asks now is sent every step's
    /// reasoning, and none when it is sent the newest's alone, which a trim
    /// does not weigh.
    fn reasoned_under(&self) -> String {
        if self.settings.all_thinking.sends(self.asks().0) {
            self.unsaid().fingerprint()
        } else {
            String::new()
        }
    }

    /// Whether the request `messages` make would hold `compact_at` tokens
    /// or more, as [`counted`](Self::counted). Nothing is full that a
    /// summary has just replaced, or a trim has just cut down.
    fn is_full(&self, messages: &[Message]) -> bool {
        let Some(limit) = self.settings.compact_at else {
            return false;
        };
        self.counted(messages)
            .is_some_and(|counted| counted >= limit)
    }

    /// Leaves out of the next request what the mind's settings say it
    /// should: older results, and older images.
    fn trim_due(&mut self, outputs: &mut Vec<Output>) {
        if let Some(before) = self.due_trim() {
            self.append(Item::Trimmed { before }, outputs);
        }
        // Without images, none is shown, but their data is still held.
        let max_images = if self.settings.images {
            self.settings.max_images
        } else {
            usize::MAX
        };
        self.trim_images(max_images, outputs);
    }

    fn trim_images(&mut self, max_images: usize, outputs: &mut Vec<Output>) {
        let max_bytes = self.settings.max_image_bytes;
        if let Some(before) = image_trim(&self.items, self.before, max_images, max_bytes) {
            self.append(Item::ImagesTrimmed { before }, outputs);
        }
    }

    /// Where the mind's settings have it trim before its next request, if
    /// they do: once the request would hold their `at` tokens, or
    /// `compact_at` if that comes sooner, every result but the newest
    /// `keep` is left out, as long as that at least halves what the
    /// conversation sends. The system prompt and tools are not counted:
    /// the cache keeps them apart. A trim rewrites the cache from the first
    /// result it leaves out, which a small one does not pay back.
    fn due_trim(&self) -> Option<u64> {
        let trim = self.settings.own.trim?;
        let at = trim.at.or(self.settings.compact_at)?;
        let at = self.settings.compact_at.map_or(at, |limit| limit.min(at));
        let (max, images) = (self.settings.max_results, self.settings.images);
        let under = self.reasoned_under();
        if self.counted(&window(&self.items, self.before, max, images, &under))? < at {
            return None;
        }
        let before = self.trim_point(trim.keep)?;
        let sent = |trimmed| sent(&self.items, self.before, max, images, &under, trimmed);
        (sent(before) * 2 <= sent(trimmed(&self.items))).then_some(before)
    }

    /// Asks `to`'s model at its effort from the next request on, summaries
    /// included: a request already sent is answered as it was asked. The
    /// history records the switch, so the mind asks the same once loaded
    /// again, and so do the children a fork makes from then on. A mind
    /// that asks `to` already does nothing.
    ///
    /// # Errors
    ///
    /// A mind that has ended asks no model: [`Conflict::Ended`].
    pub fn switch(&mut self, to: Switch) -> Result<Vec<Output>, Conflict> {
        if self.ended {
            return Err(Conflict::Ended(self.name.clone()));
        }
        let own = &self.settings.own;
        if own.model.as_deref() == Some(to.model.as_str()) && own.effort == to.effort {
            return Ok(Vec::new());
        }
        let mut outputs = Vec::new();
        self.append(Item::Switched(to), &mut outputs);
        Ok(outputs)
    }

    /// Leaves out of every request from now on each result but the newest
    /// `keep`, as a trim the mind's settings call for does, however long
    /// its requests are: the `keep` of those settings, or none, when it is
    /// not given. A result the model has not been shown yet stays. Every
    /// image is left out too, those the model has not been shown included:
    /// an image a model refuses is gone with a trim. A mind that has ended,
    /// or has nothing to leave out, does nothing.
    pub fn trim(&mut self, keep: Option<u64>) -> Vec<Output> {
        let mut outputs = Vec::new();
        if self.ended {
            return outputs;
        }
        let own = self.settings.own.trim.map_or(0, |trim| trim.keep);
        let keep = keep.unwrap_or(own);
        let (max, images) = (self.settings.max_results, self.settings.images);
        let under = self.reasoned_under();
        let sent = |trimmed| sent(&self.items, self.before, max, images, &under, trimmed);
        if let Some(before) = self.trim_point(keep)
            && sent(before) < sent(trimmed(&self.items))
        {
            self.append(Item::Trimmed { before }, &mut outputs);
        }
        self.leave_out_images(&mut outputs);
        outputs
    }

    /// The index a trim that keeps the newest `keep` results whole names:
    /// that of the oldest it keeps, and never past the last step, whose
    /// results the model has not been shown. `None` with no step, or with
    /// `keep` results or fewer.
    fn trim_point(&self, keep: u64) -> Option<u64> {
        let (step, _) = self.last_step()?;
        let outcomes: Vec<usize> = (self.items.iter().enumerate())
            .filter(|(_, item)| matches!(item, Item::Outcome { .. }))
            .map(|(at, _)| at)
            .collect();
        let keep = usize::try_from(keep).unwrap_or(usize::MAX);
        let kept = match keep {
            0 => self.items.len(),
            keep => *outcomes.get(outcomes.len().checked_sub(keep)?)?,
        };
        Some(self.before + index(kept.min(step)))
    }

    /// How many tokens the request `messages` make would hold, as the mind
    /// counts them: those the last step read and wrote, and the results
    /// that have followed it, which no model has counted yet. `None` with
    /// nothing to count from: no step, or a summary or a trim since the
    /// last step was asked for, which its count no longer describes.
    ///
    /// Not every server says what a step read. The mind then counts the
    /// whole request itself, as it counts results: a token for every two
    /// bytes.
    fn counted(&self, messages: &[Message]) -> Option<u64> {
        let (step, usage, seen) =
            self.items
                .iter()
                .enumerate()
                .rev()
                .find_map(|(at, item)| match item {
                    Item::Step { usage, seen, .. } => Some((at, usage, *seen)),
                    _ => None,
                })?;
        let since = &self.items[self.local(seen).min(step)..];
        if since
            .iter()
            .any(|item| matches!(item, Item::Summary { .. } | Item::Trimmed { .. }))
        {
            return None;
        }
        // What the step read held images an image trim has left out since:
        // its count no longer describes the request, which is counted here.
        let recount = since
            .iter()
            .any(|item| matches!(item, Item::ImagesTrimmed { .. }));
        let results = |content: &Content| match content {
            Content::ToolResult { text, images, .. } => {
                text.len().saturating_add(image_bytes(images))
            }
            Content::Text(_) | Content::ToolUse { .. } | Content::Other(_) => 0,
        };
        let everything = |content: &Content| match content {
            Content::Text(text) => text.len(),
            Content::ToolResult { text, images, .. } => {
                text.len().saturating_add(image_bytes(images))
            }
            Content::ToolUse { input, .. } => input.to_string().len(),
            Content::Other(value) => value.to_string().len(),
        };
        Some(if usage.read() == 0 || recount {
            let said = messages.iter().flat_map(|message| &message.content);
            index(said.map(everything).fold(0, usize::saturating_add) / 2)
        } else {
            let last = messages.last().into_iter();
            // A newly recorded stop also consumes space in the next request.
            let note = match self.items.last() {
                Some(Item::Stalled { text }) => text.len(),
                _ => 0,
            };
            let added = (last.flat_map(|message| &message.content).map(results))
                .fold(note, usize::saturating_add);
            (usage.read() + usage.output).saturating_add(index(added / 2))
        })
    }

    /// The round in progress: the last step and everything after it. A tool
    /// use is answered within its own round, so nothing before it is read
    /// to find a call or an outcome, however long the history.
    fn round(&self) -> &[Item] {
        let from = self
            .items
            .iter()
            .rposition(|item| matches!(item, Item::Step { .. }));
        &self.items[from.unwrap_or(0)..]
    }

    /// The last step, where it is among the items, and what it said.
    fn last_step(&self) -> Option<(usize, &[Block])> {
        self.items
            .iter()
            .enumerate()
            .rev()
            .find_map(|(at, item)| match item {
                Item::Step { content, .. } => Some((at, content.as_slice())),
                _ => None,
            })
    }

    /// The tool uses of the round that have an outcome, and the hand of each
    /// that became a call.
    fn uses_begun(&self) -> (BTreeSet<&str>, BTreeMap<&str, &Name>) {
        let (mut ended, mut called) = (BTreeSet::new(), BTreeMap::new());
        for item in self.round() {
            match item {
                Item::Outcome { tool_use, .. } => {
                    ended.insert(tool_use.as_str());
                }
                Item::Call { tool_use, hand, .. } => {
                    called.insert(tool_use.as_str(), hand);
                }
                _ => {}
            }
        }
        (ended, called)
    }

    fn outcome_of(&self, tool_use: &str) -> Option<&Outcome> {
        self.round().iter().find_map(|item| match item {
            Item::Outcome {
                tool_use: of,
                outcome,
                ..
            } if of == tool_use => Some(outcome),
            _ => None,
        })
    }

    fn call_of(&self, tool_use: &str) -> Option<CallId> {
        self.round().iter().find_map(|item| match item {
            Item::Call {
                id, tool_use: of, ..
            } if of == tool_use => Some(*id),
            _ => None,
        })
    }

    fn call(&self, id: CallId) -> Option<Call> {
        let background = self.background().into_iter().find(|call| call.call == id);
        if let Some(call) = background {
            return Some(Call {
                id,
                capability: call.capability,
                operation: call.operation,
                input: call.input,
            });
        }
        self.round().iter().find_map(|item| match item {
            Item::Call {
                id: of,
                capability,
                operation,
                input,
                ..
            } if *of == id => Some(Call {
                id,
                capability: capability.clone(),
                operation: operation.clone(),
                input: input.clone(),
            }),
            _ => None,
        })
    }

    /// The calls whose tool use has no outcome yet, oldest first: never one in
    /// the background.
    fn pending(&self) -> Vec<(CallId, Name, String)> {
        self.round()
            .iter()
            .filter_map(|item| match item {
                Item::Call {
                    id,
                    hand,
                    tool_use,
                    background: false,
                    ..
                } if self.outcome_of(tool_use).is_none() => {
                    Some((*id, hand.clone(), tool_use.clone()))
                }
                _ => None,
            })
            .collect()
    }

    fn background(&self) -> Vec<Background> {
        background(&self.items)
    }

    /// Why a tool use may not run on `hand`: it runs one of `background`, or
    /// one the model cancelled this round, which it may still be stopping.
    fn occupied(&self, background: &[Background], hand: &Name) -> Option<String> {
        if let Some(call) = background.iter().find(|call| call.hand == *hand) {
            return Some(format!(
                "{hand} runs call {} ({}) in the background, and nothing else until it ends. \
                 Use another hand, or cancel it and use this one from your next step on.",
                call.call, call.operation
            ));
        }
        let cancelled = self.round().iter().find_map(|item| match item {
            Item::Returned {
                call,
                hand: of,
                outcome: Outcome::Unknown(why),
                ..
            } if of == hand && why == CANCELLED => Some(call),
            _ => None,
        })?;
        Some(format!(
            "{hand} may still be stopping call {cancelled}, which you cancelled: \
             use it from your next step on."
        ))
    }

    /// How many held returns no step has seen.
    fn held(&self) -> usize {
        let seen = self.items.iter().rev().find_map(|item| match item {
            Item::Step { seen, .. } => Some(self.local(*seen)),
            _ => None,
        });
        let held = |item: &&Item| {
            matches!(
                item,
                Item::Returned {
                    quiet: Some(Quiet::Held),
                    ..
                }
            )
        };
        self.items[seen.unwrap_or(0)..].iter().filter(held).count()
    }

    /// Stores how a call in the background ended: `quiet` when the mind let it
    /// go, or held after a visual stop or wake limit. The data of its images is not
    /// kept.
    fn returned(
        &mut self,
        call: CallId,
        hand: &Name,
        outcome: Outcome,
        quiet: Option<Quiet>,
        outputs: &mut Vec<Output>,
    ) {
        let outcome = match outcome {
            Outcome::Shown { output, media } => Outcome::Shown {
                output,
                media: media.iter().map(Image::without_data).collect(),
            },
            outcome => outcome,
        };
        let quiet = quiet.or((self.wakes_used() >= self.settings.max_wakes).then_some(Quiet::Held));
        let mut item = Item::Returned {
            call,
            hand: hand.clone(),
            outcome,
            quiet,
            woke: false,
        };
        // It wakes the mind if the mind was at rest and is not once it is
        // told: never one a pause or a failure holds.
        if quiet.is_none() && matches!(self.next(), Next::Idle) {
            self.items.push(item);
            let wakes = matches!(self.next(), Next::Ask);
            item = self.items.pop().unwrap_or_else(|| unreachable!());
            if let Item::Returned { woke, .. } = &mut item {
                *woke = wakes;
            }
        }
        self.append(item, outputs);
    }

    /// A visual stop consumes the remaining wake budget, including while
    /// the final answer is in flight. A summary carries the used budget.
    /// Only the owner or the start of a new mind renews it.
    fn wakes_used(&self) -> usize {
        let mut woke = 0;
        for item in self.items.iter().rev() {
            match item {
                Item::Prompt { from: None, .. } | Item::Parted { .. } | Item::Branched { .. } => {
                    break;
                }
                Item::Stalled { .. } => return self.settings.max_wakes,
                Item::Summary { woke: before, .. } => return woke + before,
                Item::Returned { woke: true, .. } => woke += 1,
                _ => {}
            }
        }
        woke
    }

    /// Whether a prompt from outside arrived after call `id` was made, in
    /// the round that made it: one that [steers](Mind::steer) the turn, which
    /// a call not yet started makes way for.
    fn overtaken(&self, id: CallId) -> bool {
        self.round()
            .iter()
            .skip_while(|item| !matches!(item, Item::Call { id: of, .. } if *of == id))
            .any(|item| matches!(item, Item::Prompt { from: None, .. }))
    }

    /// The last step's tool uses that have neither a call nor an outcome.
    fn unissued(&self) -> Vec<String> {
        self.last_step()
            .into_iter()
            .flat_map(|(_, content)| content)
            .filter_map(|block| match block {
                Block::ToolUse { id, .. }
                    if self.outcome_of(id).is_none() && self.call_of(id).is_none() =>
                {
                    Some(id.clone())
                }
                _ => None,
            })
            .collect()
    }

    /// The id calls are numbered above: of the last call made, or the
    /// highest a hand says it has read, or 0. Ids only grow, so the last is
    /// the highest. A summary says what it was when it was written, a mind
    /// made from another's history what the other's was then, and a spawn's
    /// child the id of the call that cloned its hand.
    fn last_call(&self) -> CallId {
        let last = self.items.iter().rev().find_map(|item| match item {
            Item::Call { id, .. }
            | Item::Parted {
                last_call: Some(id),
                ..
            } => Some(*id),
            Item::Summary { last_call, .. } | Item::Branched { last_call, .. } => Some(*last_call),
            _ => None,
        });
        last.unwrap_or(0).max(self.read)
    }
}

/// The model a switch left the mind of a history's end asking, `items`
/// being that end as a store's [`tail`](crate::Store::tail) gives it: its
/// last switch, or the one its last summary carries from before it. None
/// when no switch is in force: the mind asks what it was made with.
pub fn in_force(items: &[Item]) -> Option<&Switch> {
    let summary = items
        .iter()
        .rposition(|item| matches!(item, Item::Summary { .. }));
    items
        .iter()
        .skip(summary.unwrap_or(0))
        .rev()
        .find_map(|item| match item {
            Item::Switched(to) => Some(Some(to)),
            Item::Summary { switched, .. } => Some(switched.as_ref()),
            _ => None,
        })
        .flatten()
}

/// Notes a hello the history recorded: a new hand, or what a known one is
/// and can do from `at` on.
fn note_attached(
    hands: &mut BTreeMap<Name, Hand>,
    hand: &Name,
    boot: &str,
    capabilities: &[CapabilityDecl],
    at: u64,
) {
    let known = hands.entry(hand.clone()).or_insert_with(|| Hand {
        record: HandRecord {
            boot: String::new(),
            capabilities: Vec::new(),
            released: false,
            cloned: false,
        },
        attached: false,
        joined: at,
        released: None,
        declared: Vec::new(),
    });
    boot.clone_into(&mut known.record.boot);
    known.record.capabilities = capabilities.to_vec();
    if known
        .declared
        .last()
        .is_none_or(|(_, then)| then != capabilities)
    {
        known.declared.push((at, capabilities.to_vec()));
    }
}

/// The directory of each copy a clone made, by the mind it was made for, as
/// a hand that says so says it: `{"clones": [{"mind", "hand", "dir"}]}`.
fn copied_to(output: &Value) -> BTreeMap<Name, String> {
    let clones = output["clones"].as_array().into_iter().flatten();
    clones
        .filter_map(|clone| {
            let mind = Name::new(clone["mind"].as_str()?).ok()?;
            Some((mind, clone["dir"].as_str()?.to_owned()))
        })
        .collect()
}

/// The object `told` with `value` as its `key`, if there is one.
fn with(mut told: Value, key: &str, value: Option<impl serde::Serialize>) -> Value {
    if let Some(value) = value {
        told[key] = json!(value);
    }
    told
}

/// A reply's `content` as the history keeps it: each tool use under an id
/// no other of the reply has, as its outcome is found by that, and nothing
/// that nests too deep to be read back. An input that does is kept as the
/// JSON it was written as, in a string, which does not run. The item a use
/// was read from goes back to its API in the use's place, so one whose id
/// or arguments are not what is kept is left out.
fn kept(content: Vec<Block>) -> Vec<Block> {
    let mut ids = BTreeSet::new();
    let mut kept = Vec::with_capacity(content.len());
    for block in content {
        match block {
            Block::Other { value } if too_deep(&value) => {}
            Block::ToolUse {
                mut id,
                name,
                mut input,
            } => {
                let given = id.clone();
                let mut stale = !input.is_object();
                if input.is_null() {
                    input = json!({});
                } else if too_deep(&input) {
                    input = Value::String(input.to_string());
                }
                let mut n = 1;
                while id.is_empty() || !ids.insert(id.clone()) {
                    n += 1;
                    let given = if given.is_empty() { "use" } else { &given };
                    id = format!("{given}_{n}");
                    stale = true;
                }
                if stale {
                    // Not the reasoning before it, which has no call's id.
                    kept.pop_if(|block| {
                        matches!(block, Block::Other { value } if value.get("call_id").is_some())
                    });
                }
                kept.push(Block::ToolUse { id, name, input });
            }
            block => kept.push(block),
        }
    }
    kept
}

/// What an item at index `at` changes in what a mind knows of its hands,
/// its kin, and whether it has ended.
fn note(hands: &mut BTreeMap<Name, Hand>, kin: &mut Kin, ended: &mut bool, item: &Item, at: u64) {
    match item {
        // What a summary carries is what the mind knew when it was written.
        Item::Summary {
            hands: recorded,
            forks_left,
            parent,
            children,
            ..
        } => {
            for (name, record) in recorded {
                hands.entry(name.clone()).or_insert_with(|| Hand {
                    record: record.clone(),
                    attached: false,
                    joined: 0,
                    released: record.released.then_some(0),
                    declared: vec![(0, record.capabilities.clone())],
                });
            }
            *kin = Kin {
                parent: parent.clone(),
                children: children.clone(),
                forks_left: *forks_left,
            };
        }
        Item::Attached {
            hand,
            boot,
            capabilities,
        } => note_attached(hands, hand, boot, capabilities, at),
        Item::Cloned { hand, from } => {
            let capabilities = hands
                .get(from)
                .map(|from| from.record.capabilities.clone())
                .unwrap_or_default();
            let known = hands.entry(hand.clone()).or_insert_with(|| Hand {
                // No process of it has said hello: its first will be new.
                record: HandRecord {
                    boot: String::new(),
                    capabilities: capabilities.clone(),
                    released: false,
                    cloned: true,
                },
                attached: false,
                joined: at,
                released: None,
                declared: vec![(at, capabilities)],
            });
            // It may have said hello before its original's result was stored.
            known.record.cloned = true;
        }
        Item::Released { hand, .. } => {
            if let Some(known) = hands.get_mut(hand) {
                known.record.released = true;
                known.attached = false;
                known.released = Some(at);
            }
        }
        Item::Forked { children, left } => {
            for child in children {
                if !kin.children.contains(child) {
                    kin.children.push(child.clone());
                }
            }
            kin.forks_left = *left;
        }
        // A child's history holds its parent's: the parent's children are
        // its siblings.
        Item::Parted { parent, left, .. } => {
            // The hand it was forked onto is its own, not a clone it made.
            for known in hands.values_mut() {
                known.record.cloned = false;
            }
            *kin = Kin {
                parent: Some(parent.clone()),
                children: Vec::new(),
                forks_left: *left,
            };
        }
        // A mind made from another's history is no kin of it, and the hand
        // it keeps is its own.
        Item::Branched { left, .. } => {
            for known in hands.values_mut() {
                known.record.cloned = false;
            }
            *kin = Kin {
                parent: None,
                children: Vec::new(),
                forks_left: *left,
            };
        }
        Item::Ended => *ended = true,
        _ => {}
    }
}

/// The calls running in the background in `items`, oldest first: those
/// since the last summary and those it carries, less those that returned.
fn background<'a>(items: impl IntoIterator<Item = &'a Item>) -> Vec<Background> {
    let mut running: Vec<Background> = Vec::new();
    let mut ended = BTreeSet::new();
    for item in items {
        match item {
            // A summary carries those running where the mind starts from,
            // which come before any made since.
            Item::Summary { background, .. } => {
                let carried = background.iter().filter(|call| {
                    !ended.contains(&call.call) && running.iter().all(|kept| kept.call != call.call)
                });
                let mut carried: Vec<Background> = carried.cloned().collect();
                carried.append(&mut running);
                running = carried;
            }
            Item::Call {
                id,
                hand,
                capability,
                operation,
                input,
                background: true,
                ..
            } => running.push(Background {
                call: *id,
                hand: hand.clone(),
                capability: capability.clone(),
                operation: operation.clone(),
                input: input.clone(),
            }),
            Item::Returned { call, .. } => {
                running.retain(|running| running.call != *call);
                ended.insert(*call);
            }
            _ => {}
        }
    }
    running
}

/// What `cancel`, used as `id` with `input`, does next.
fn cancel(id: &str, input: &Value, background: &[Background]) -> Next {
    let running: Vec<String> = background
        .iter()
        .map(|call| call.call.to_string())
        .collect();
    let call = input["call"]
        .as_u64()
        .and_then(|call| background.iter().find(|running| running.call == call));
    match call {
        Some(call) => Next::Cancel {
            tool_use: id.to_owned(),
            call: call.clone(),
        },
        None if running.is_empty() => Next::Skip {
            tool_use: id.to_owned(),
            why: "no call runs in the background".into(),
        },
        None => Next::Skip {
            tool_use: id.to_owned(),
            why: format!(
                "give call as one that runs in the background: {}",
                running.join(", ")
            ),
        },
    }
}

/// What `hand` had last said it could do before index `at` in the history.
fn declared_before(hand: &Hand, at: u64) -> &[CapabilityDecl] {
    hand.declared
        .iter()
        .rev()
        .find(|(then, _)| *then < at)
        .map_or(&[][..], |(_, capabilities)| capabilities.as_slice())
}

/// Why a tool use with `input`, in a reply that stopped for `stop`, was not
/// asked for whole, so does not run.
fn unasked(stop: Stop, input: &Value) -> Option<&'static str> {
    match stop {
        Stop::ToolUse if input.is_object() => None,
        Stop::ToolUse => Some(
            "its input was not a JSON object, or nested too deep to keep. Ask again with one if \
             it is still needed.",
        ),
        Stop::MaxTokens => Some(
            "your reply reached the most tokens it may hold before this call was whole. Ask for \
             less at a time, such as a file written in parts.",
        ),
        Stop::EndTurn | Stop::Refusal | Stop::Other => {
            Some("the model stopped before it finished asking for this call")
        }
    }
}

/// Why a use of `name` that names no hand is not run: the model was shown
/// it would run on `then` (or on no one hand), and it would now run on `now`.
fn moved(name: &str, then: Option<Name>, now: &Name) -> String {
    let then = then.map_or_else(
        || "no one hand did it".to_owned(),
        |then| format!("it meant {then}"),
    );
    format!(
        "{name} names no hand: when this was asked {then}, but the hands changed while the model \
         answered and it would now run on {now}. Ask again, naming the hand."
    )
}

/// Why a use named `name` means no tool: no tool has the name, or hands
/// coming and going have made it mean several, which have names of their
/// own.
fn not_meant(table: &Table, name: &str) -> String {
    let tools: Vec<String> = table
        .named(name)
        .into_iter()
        .map(|(tool, holders)| format!("{tool} ({})", join(holders)))
        .collect();
    if tools.is_empty() {
        format!("there is no tool named {name}")
    } else {
        format!(
            "{name} now means more than one tool: {}. Ask for one of them by its name.",
            tools.join(", ")
        )
    }
}

fn join(names: &[Name]) -> String {
    let names: Vec<&str> = names.iter().map(Name::as_str).collect();
    names.join(", ")
}

/// The index from which the window of the history `items`, which starts at
/// index `from`, may show an image: below it, every image is left out by a
/// summary, a result trim or an image trim, and a mind holds none of their
/// data. A store loads a mind with the data of those from here alone.
pub fn images_shown_from(from: u64, items: &[Item]) -> u64 {
    let summary = items
        .iter()
        .rposition(|item| matches!(item, Item::Summary { .. }));
    images_trimmed(items)
        .max(trimmed(items))
        .max(from + index(summary.unwrap_or(0)))
}

fn index(len: usize) -> u64 {
    u64::try_from(len).expect("a history is shorter than u64::MAX items")
}
