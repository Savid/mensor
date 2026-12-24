//! A mensor host's minds over its HTTP API, as the harnesses that drive them ask: list them, give one a prompt under a
//! key of its own and wait for the turn it starts to end, read its history and interrupt it. mind-harness asks the
//! minds of a host it is pointed at, mensor-harness those of the host it runs.

#![forbid(unsafe_code)]

pub mod api;
pub mod history;

use std::collections::{HashMap, VecDeque};
use std::fmt::Write as _;
use std::io::Read;
use std::time::{Duration, Instant};

use harness_kit::{Args, Field, Known, Reason, Reply, Spec};
use serde_json::{Value, json};

use api::{Api, Events, Failure, RETRY_DELAY, Retrying, Status};
use history::{Entry, Item, line_of};

/// How long `mind_ask` and `mind_wait` wait unless told, and at least.
const WAIT_MS: u64 = 90_000;
const LEAST_WAIT_MS: u64 = 1000;
/// How long a list, a read or an interrupt takes at most, and giving a prompt, whatever the time to wait.
pub const CALL: Duration = Duration::from_secs(30);
/// How many items `mind_read` gives unless told, and the most characters it or a turn's words give.
const READ_ITEMS: u64 = 20;
const CHARS: u64 = 4000;
/// How far back from its history's end a wait without a prompt of its own looks for the last prompt.
const BACK: u64 = 512;
/// The most characters of each of a turn's words before its last, and how many of those are kept.
const EARLIER: usize = 400;
const EARLIER_KEPT: usize = 1000;
/// How long a wait's history may be quiet before it reads the mind's state, as a hand that leaves is in no item; and how
/// long that takes at most once the turn is over.
const QUIET: Duration = Duration::from_secs(2);

/// The commands that ask a host's minds: `minds`, which `minds` describes, `mind_ask`, `mind_wait`, `mind_read` and
/// `mind_interrupt`, each naming its mind with the field `mind` makes.
pub fn commands(minds: &'static str, mind: impl Fn() -> Field) -> Vec<Spec> {
    let chars = || {
        Field::int(
            "chars",
            "The most characters to give; 4000 if not given.",
            200,
            50_000,
        )
    };
    let timeout = |about: &'static str, min| Field::int("timeout_ms", about, min, 600_000);
    vec![
        Spec::new("minds", minds),
        Spec::new(
            "mind_ask",
            "Give a mind a prompt and wait for the turn it starts to end, as `mind_wait` does. Given mid-turn, \
the prompt joins the turn under way, whose answer may then cover the prompt before it too. Calls run one at a \
time: to have several minds work at once, give each its prompt with `timeout_ms` 0, then `mind_wait` for each. A call cut \
short keeps this session busy until its `timeout_ms`.",
        )
        .field(Field::text("text", "The prompt, as you would put it to a person.", 1, 20_000).required())
        .field(mind())
        .field(timeout(
            "How long to wait, in ms, at least 1000; 90000 if not given, 0 to give the prompt and not wait.",
            0,
        ))
        .field(chars())
        .operand("text"),
        Spec::new(
            "mind_wait",
            "Wait for a mind's turn to end, and give what it said: the turn of the last prompt this session gave \
it, or else of the last prompt in its history. It ends when the mind rests, pauses, fails, needs a hand or ends, or \
at `timeout_ms`. Once that turn's answer was given and calls run in the mind's background, it waits for what one that \
returns wakes the mind to say. A call cut short keeps this session busy until its `timeout_ms`.",
        )
        .field(mind())
        .field(timeout("How long to wait, in ms; 90000 if not given.", LEAST_WAIT_MS))
        .field(chars()),
        Spec::new(
            "mind_read",
            "Read a mind's history, an item a line, its further lines indented: from `from`, or its newest; as \
many whole items as `chars` holds, or the first cut. Read on from the `next` it gives.",
        )
        .field(mind())
        .field(Field::int("from", "The first index to read; the newest items if not given.", 0, u64::MAX))
        .field(Field::int("limit", "The most items; 20 if not given.", 1, 512))
        .field(chars()),
        Spec::new(
            "mind_interrupt",
            "Stop a mind's turn. It keeps its history and hands, and waits for a prompt.",
        )
        .field(mind()),
    ]
}

/// A host's minds, and the prompts this session gave them.
pub struct Client {
    /// When this daemon began: a fact's `at` counts ms from here.
    began: Instant,
    api: Api,
    /// For each mind, the last prompt this session gave it.
    asked: HashMap<String, Asked>,
}

#[derive(Clone)]
struct Asked {
    key: String,
    /// The length of its history before: the prompt is at or past this index.
    from: u64,
    /// Where the turn ended, once the caller was told.
    told: Option<u64>,
}

impl Client {
    /// Asks the minds through `api`.
    pub fn new(api: Api) -> Client {
        Client {
            began: Instant::now(),
            api,
            asked: HashMap::new(),
        }
    }

    /// The API it asks through.
    pub fn api(&self) -> &Api {
        &self.api
    }

    /// The same client running another `curl`, for tests that look at how it is run.
    #[doc(hidden)]
    #[must_use]
    pub fn with_curl(mut self, curl: &str) -> Client {
        self.api = self.api.with_curl(curl);
        self
    }

    /// Answers one of the commands that act on a mind, `mind` already checked with [`named`].
    pub fn handle(&mut self, command: &str, mind: &str, args: &Args) -> Reply {
        match command {
            "mind_ask" => self.ask(mind, args),
            "mind_wait" => self.follow(mind, None, Instant::now() + wait_of(args), chars(args)),
            "mind_read" => self.read(mind, args),
            "mind_interrupt" => self.interrupt(mind),
            other => Reply::refused(format!("no command {other:?}")),
        }
    }

    /// A mind's status as a fact, seen when the host said it.
    pub fn fact(&self, status: &Status) -> Value {
        let at = status.read.saturating_duration_since(self.began);
        let state = Known::Seen {
            value: &status.state,
            at: u64::try_from(at.as_millis()).unwrap_or(u64::MAX),
        };
        json!({"name": status.name, "state": state, "hands": status.hands, "waiting": status.waiting,
            "length": status.length})
    }

    /// The reply to a request that failed: refused when the host refused it, bound when it was late.
    pub fn failed(failure: &Failure) -> Reply {
        match failure {
            Failure::NoToken | Failure::Status(401 | 403 | 404 | 409, _) => {
                Reply::refused(failure.describe())
            }
            Failure::Late => Reply::new(Reason::Bound, failure.describe()),
            _ => Reply::error(failure.describe()),
        }
    }

    /// The `minds` command: every mind the token reaches, with state, hands and length.
    pub fn list(&self) -> Reply {
        let minds = match self.api.minds(Instant::now() + CALL) {
            Ok(minds) => minds,
            Err(failure) => return Self::failed(&failure),
        };
        let lines: Vec<String> = minds
            .iter()
            .map(|m| {
                let state = doing(m);
                format!(
                    "{}: {state}, {} hand(s), {} items",
                    m.name,
                    m.hands.len(),
                    m.length
                )
            })
            .collect();
        let facts: Vec<Value> = minds.iter().map(|m| self.fact(m)).collect();
        Reply::new(Reason::Done, "")
            .view(if lines.is_empty() {
                "the host has no mind running".to_owned()
            } else {
                lines.join("\n")
            })
            .facts(&json!({"minds": facts}))
    }

    /// The reply to an ask that failed with the mind given nothing, which a refusal says by itself.
    fn not_given(mind: &str, failure: &Failure) -> Reply {
        let mut reply = Self::failed(failure);
        if reply.reason() != Reason::Refused {
            let _ = write!(reply.stopped.detail, "; {mind} was not given the prompt");
        }
        reply
    }

    fn ask(&mut self, mind: &str, args: &Args) -> Reply {
        let began = Instant::now();
        let given_by = began + CALL;
        let text = args.text("text").unwrap_or_default();
        // A host that makes a mind on its first prompt knows none before it: its history starts at 0.
        let before = match self.api.mind(mind, given_by) {
            Ok(status) => Some(status),
            Err(Failure::Status(404, _)) => None,
            Err(failure) => return Self::not_given(mind, &failure),
        };
        if let Some(status) = before.as_ref().filter(|s| s.state == "ended") {
            return Reply::new(Reason::Ended, format!("{mind} has ended"))
                .view(format!("{mind} has ended: it takes no prompt"))
                .facts(&json!({"mind": self.fact(status)}));
        }
        let key = match random() {
            Ok(hex) => format!("mh-{hex}"),
            Err(why) => return Reply::error(why),
        };
        let sent = self.api.prompt(mind, text, &key, given_by);
        if let Err((failure, false)) = &sent {
            return Self::not_given(mind, failure);
        }
        // One that may be stored is remembered as one that is: a wait finds it by its key, or that it is not there.
        let asked = Asked {
            key,
            from: before.as_ref().map_or(0, |s| s.length),
            told: None,
        };
        let earlier = self.asked.insert(mind.to_owned(), asked);
        if let Err((failure, _)) = sent {
            return Reply::error(format!(
                "{}; {mind} may have the prompt all the same: `mind_wait` tells, before you ask again",
                failure.describe()
            ));
        }
        let mut note = String::new();
        if let Some(status) = &before {
            match status.state.as_str() {
                "waiting" => {
                    let _ = write!(note, "; {}", needs(mind, status));
                }
                "thinking" | "working" | "retrying" => {
                    note.push_str("; it joins the turn under way, whose answer may cover that turn's prompt too");
                }
                _ => {
                    if let Some(earlier) = earlier.filter(|e| e.told.is_none()) {
                        let _ = write!(
                            note,
                            "; what came of your prompt before it was not waited for: `mind_read` from #{}",
                            earlier.from
                        );
                    }
                }
            }
        }
        if args.int("timeout_ms") == Some(0) {
            return Reply::new(Reason::Done, "").view(format!(
                "{mind} has the prompt{note}; `mind_wait` for its answer"
            ));
        }
        // One deadline for the whole of it, but for a second to wait in when giving the prompt took that long.
        let until =
            (began + wait_of(args)).max(Instant::now() + Duration::from_millis(LEAST_WAIT_MS));
        let was_waiting = before.map(|s| s.state == "waiting");
        let mut reply = self.follow(mind, was_waiting, until, chars(args));
        match reply.reason() {
            // The prompt is stored: never a refusal, which says that nothing was done.
            Reason::Error | Reason::Refused => {
                return Reply::error(format!(
                    "{}; {mind} has the prompt: `mind_wait` for its answer, and do not ask again",
                    reply.stopped.detail
                ));
            }
            // Unless its history turned out not to hold it.
            Reason::Bound | Reason::Changed if !self.asked.contains_key(mind) => {}
            Reason::Done | Reason::Ended if note.is_empty() => {}
            _ => reply.view = format!("{mind} has the prompt{note}\n{}", reply.view),
        }
        reply
    }

    /// Follows the turn of this session's last prompt, or of the last in the mind's history, as it is stored: until the
    /// turn ends, the mind needs something or ends, or `until`. The mind's state is read first, and again once the
    /// history has been quiet a while or the turn ends in it. `was_waiting` says whether the mind waited for a hand
    /// before, when known: one that did is waited on, as the hand may come.
    fn follow(
        &mut self,
        mind: &str,
        was_waiting: Option<bool>,
        until: Instant,
        chars: usize,
    ) -> Reply {
        let mut status = loop {
            match self.api.mind(mind, until) {
                Ok(status) => break status,
                // The host may be back in a moment.
                Err(failure) if failure.retriable() && left(until) > RETRY_DELAY => {
                    std::thread::sleep(RETRY_DELAY);
                }
                Err(failure) => return Self::failed(&failure),
            }
        };
        let mut turn = Turn::new(self.asked.get(mind));
        turn.begin(status.length);
        let mut waiting = was_waiting.unwrap_or(status.state == "waiting");
        let mut events = None;
        // When the host last said something, and whether it has failed to since.
        let (mut heard, mut lost) = (status.read, false);
        let reason = loop {
            let needs = status.state == "waiting" && !waiting;
            waiting = status.state == "waiting";
            if let Some(reason) = turn.stop(&status, needs) {
                break reason;
            }
            let cursor = turn.cursor;
            let read = self.read_on(mind, &mut turn, &mut events, &status, until);
            if turn.cursor > cursor {
                (heard, lost) = (Instant::now(), false);
            }
            if std::mem::take(&mut turn.went_on) {
                waiting = false;
            }
            let quiet = matches!(read, Ok(None));
            match read {
                // The state read before the items that ended the turn may be past. What was read is the answer, whether
                // or not the host says more.
                Ok(Some(reason)) => {
                    match self.api.mind(mind, Instant::now() + QUIET) {
                        Ok(now) => status = now,
                        Err(_) => lost = true,
                    }
                    break reason;
                }
                Ok(None) => {}
                Err(Failure::Late) => break Reason::Bound,
                // The history is read again from where it stopped. A host that starts again has no hands at first.
                Err(failure) if failure.retriable() => {
                    waiting = true;
                    // The stream itself ends at `until`.
                    lost |= left(until) > RETRY_DELAY;
                    std::thread::sleep(RETRY_DELAY.min(left(until)));
                }
                Err(failure) => return Self::failed(&failure),
            }
            if left(until).is_zero() {
                break Reason::Bound;
            }
            match self.api.mind(mind, until) {
                Ok(now) => {
                    (heard, lost) = (now.read, false);
                    status = now;
                }
                Err(failure) if failure == Failure::Late || failure.retriable() => {
                    lost = true;
                    waiting = true;
                }
                Err(failure) => return Self::failed(&failure),
            }
            if quiet && !lost {
                if status.length > turn.cursor {
                    // The stream went silent with items to come: it is opened again.
                    events = None;
                } else if turn.key.is_some() && turn.prompt.is_none() && status.state != "ended" {
                    self.asked.remove(mind);
                    return Reply::new(
                        Reason::Changed,
                        format!("{mind} does not have the prompt: it was never stored, or the host lost it"),
                    )
                    .view(format!("{mind} is {}", doing(&status)))
                    .facts(&json!({"mind": self.fact(&status)}));
                }
            }
        };
        if let (Some(asked), Some((at, _))) = (self.asked.get_mut(mind), &turn.end) {
            asked.told = Some(*at);
        }
        let silent = lost.then(|| heard.elapsed());
        self.answer(mind, &turn, &status, silent, reason, chars)
    }

    /// Reads `turn`'s history on, from where it stopped, until the turn ends, the history is quiet for `QUIET`, or
    /// `until`: why the turn ends, if it did. A stream that fails is let go, to be opened again.
    fn read_on(
        &self,
        mind: &str,
        turn: &mut Turn,
        events: &mut Option<Events>,
        status: &Status,
        until: Instant,
    ) -> Result<Option<Reason>, Failure> {
        if events.is_none() {
            *events = Some(self.api.events(mind, turn.cursor, until)?);
        }
        let Some(stream) = events.as_ref() else {
            return Ok(None);
        };
        loop {
            match stream.next((Instant::now() + QUIET).min(until)) {
                None => return Ok(None),
                Some(Ok(entry)) => {
                    turn.take(&entry);
                    if let Some(reason) = turn.stop(status, false) {
                        return Ok(Some(reason));
                    }
                }
                Some(Err(failure)) => {
                    *events = None;
                    return Err(failure);
                }
            }
        }
    }

    /// What became of the turn. `silent` is how long the host has not answered, if it stopped.
    fn answer(
        &self,
        mind: &str,
        turn: &Turn,
        status: &Status,
        silent: Option<Duration>,
        reason: Reason,
        chars: usize,
    ) -> Reply {
        let detail = match reason {
            Reason::Bound if silent.is_some() => {
                format!("the host stopped answering before {mind}'s turn was over")
            }
            Reason::Bound if turn.end.is_some() => format!("{mind} said nothing more in time"),
            Reason::Bound if status.state == "waiting" => {
                format!("{mind}'s turn is not over: {}", needs(mind, status))
            }
            Reason::Bound => {
                format!("{mind}'s turn is not over; it goes on: `mind_wait` again for its answer")
            }
            Reason::Ended => format!("{mind} has ended"),
            Reason::Changed => turn.why(mind, status),
            _ => String::new(),
        };
        let mut view = match silent {
            None => format!("{mind} is {}", doing(status)),
            Some(silent) => format!(
                "the host has not answered for {} s; before that, {mind} was {}",
                silent.as_secs(),
                doing(status)
            ),
        };
        if reason == Reason::Bound {
            match (turn.prompt, turn.items) {
                (None, _) if turn.key.is_some() => {
                    view.push_str("; its prompt is not in its history yet");
                }
                (_, 0) => view.push_str("; nothing yet since its prompt"),
                (_, n) => {
                    let _ = write!(view, "; {n} items since its prompt, the last {}", turn.last);
                }
            }
        }
        if !status.background.is_empty() {
            let _ = write!(
                view,
                "\n{} call(s) run in its background, and may wake it when they return",
                status.background.len()
            );
        }
        if let Some(joined) = turn.joined {
            let _ = write!(
                view,
                "\nanother prompt came into its turn at #{joined}: its words may answer that too"
            );
        }
        let (words, whole) = turn.said.words(chars);
        if !whole {
            let _ = write!(
                view,
                "\nits last words are cut: `mind_read` from #{}, with more `chars`, for more of them",
                turn.said.at
            );
        }
        if !words.is_empty() {
            let _ = write!(view, "\n\n{mind}:\n{words}");
        } else if reason == Reason::Done {
            view.push_str(match turn.prompt {
                Some(_) => "\nit said nothing",
                // One further back than was looked for is not known.
                None if status.length <= BACK => "\nit was given no prompt",
                None => "",
            });
        }
        Reply::new(reason, detail)
            .view(view)
            .facts(&json!({"mind": self.fact(status), "prompt": turn.prompt}))
    }

    fn read(&self, mind: &str, args: &Args) -> Reply {
        let until = Instant::now() + CALL;
        let status = match self.api.mind(mind, until) {
            Ok(status) => status,
            Err(failure) => return Self::failed(&failure),
        };
        let limit = args.int("limit").unwrap_or(READ_ITEMS);
        let newest = args.int("from").is_none();
        let from = args
            .int("from")
            .unwrap_or_else(|| status.length.saturating_sub(limit));
        let to = from.saturating_add(limit).min(status.length);
        let budget = chars(args);
        // The newest items, or the first from `from`, as many whole as the budget holds, and at least one.
        let mut shown: VecDeque<(u64, String)> = VecDeque::new();
        let mut used = 0;
        if from < to {
            let events = match self.api.events(mind, from, until) {
                Ok(events) => events,
                Err(failure) => return Self::failed(&failure),
            };
            loop {
                let entry = match events.next(until) {
                    Some(Ok(entry)) => entry,
                    Some(Err(failure)) => return Self::failed(&failure),
                    None => return Self::failed(&Failure::Late),
                };
                let line = entry.line();
                let length = line.chars().count() + usize::from(!shown.is_empty());
                if !newest && !shown.is_empty() && used + length > budget {
                    break;
                }
                used += length;
                shown.push_back((entry.index, line));
                while newest && used > budget && shown.len() > 1 {
                    if let Some((_, first)) = shown.pop_front() {
                        used -= first.chars().count() + 1;
                    }
                }
                if entry.index.saturating_add(1) >= to {
                    break;
                }
            }
        }
        let lines: Vec<&str> = shown.iter().map(|(_, line)| line.as_str()).collect();
        let (text, truncated) = cut(&lines.join("\n"), budget);
        let first = shown.front().map_or(from, |(index, _)| *index);
        let next = shown
            .back()
            .map_or(from, |(index, _)| index.saturating_add(1));
        let mut view = format!("{mind} is {}, {} items", doing(&status), status.length);
        if text.is_empty() {
            let _ = write!(view, "; nothing from #{from}");
        } else {
            let _ = write!(view, "\n\n{text}");
        }
        Reply::new(Reason::Done, "")
            .view(view)
            .facts(&json!({"mind": self.fact(&status), "from": first, "next": next, "truncated": truncated}))
    }

    fn interrupt(&self, mind: &str) -> Reply {
        match self.api.interrupt(mind, Instant::now() + CALL) {
            Ok(status) => Reply::new(Reason::Done, "")
                .view(match status.state.as_str() {
                    "idle" | "ended" => format!("{mind} is {} after the interrupt", status.state),
                    _ => format!("{mind} is interrupted, and still {}", doing(&status)),
                })
                .facts(&json!({"mind": self.fact(&status)})),
            Err(failure) => {
                let mut reply = Self::failed(&failure);
                if reply.reason() != Reason::Refused {
                    let _ = write!(
                        reply.stopped.detail,
                        "; {mind} may be interrupted all the same: `mind_read` tells"
                    );
                }
                reply
            }
        }
    }
}

/// The mind's state: what it waits for, and why when it asks its model again.
fn doing(status: &Status) -> String {
    match &status.retrying {
        Some(Retrying {
            error,
            retries,
            wait_ms,
        }) => format!(
            "{}: its model failed {retries} time(s) in a row, and is asked again {} s after the last: {}",
            status.state,
            wait_ms.div_ceil(1000),
            line_of(error, 300)
        ),
        None if status.state == "waiting" && status.waiting.is_empty() => {
            "waiting for a first hand".to_owned()
        }
        None if status.state == "waiting" => format!("waiting for {}", status.waiting.join(", ")),
        None => status.state.clone(),
    }
}

/// The turn a prompt started, from what of the history has been read.
struct Turn {
    /// The prompt's key; without one, the turn of the last prompt in the history when the wait began.
    key: Option<String>,
    /// Without a key, the history's length when the wait began: its last prompt before this starts the turn.
    before: u64,
    /// The next index to read.
    cursor: u64,
    /// Where the turn ended when the caller was last told: it waits on from there for a turn the background wakes.
    told: Option<u64>,
    /// The prompt's index, once read.
    prompt: Option<u64>,
    /// The last prompt read from the turn's own on: a request that failed before it saw that is made again.
    prompted: Option<u64>,
    /// The last prompt, or return that wakes the mind, read from the turn's own on: a step that saw it has answered
    /// every one.
    latest: Option<u64>,
    /// Whether the mind stepped or called a hand since the caller of `take` last looked: it waits for none.
    went_on: bool,
    /// What the steps that saw the prompt said.
    said: Said,
    /// How many items followed the prompt, and the last of them in short.
    items: u64,
    last: String,
    /// A prompt from another caller that came into the turn, or shares it from just before.
    joined: Option<u64>,
    /// Where it ended, and how.
    end: Option<(u64, End)>,
}

enum End {
    Rest,
    Paused(String),
    Failed(String),
    Ended,
}

impl Turn {
    fn new(asked: Option<&Asked>) -> Turn {
        Turn {
            key: asked.map(|a| a.key.clone()),
            before: 0,
            cursor: asked.map_or(0, |a| a.from),
            told: asked.and_then(|a| a.told),
            prompt: None,
            prompted: None,
            latest: None,
            went_on: false,
            said: Said::default(),
            items: 0,
            last: String::new(),
            joined: None,
            end: None,
        }
    }

    /// The same wait on a turn that starts at `index`.
    fn at(&mut self, index: u64) -> Turn {
        Turn {
            key: self.key.take(),
            before: self.before,
            cursor: self.cursor,
            told: self.told,
            prompt: Some(index),
            prompted: Some(index),
            latest: Some(index),
            ..Turn::new(None)
        }
    }

    /// Starts on a history of `length` items: without a key, from a little way back, to find its last prompt.
    fn begin(&mut self, length: u64) {
        if self.key.is_none() {
            self.before = length;
            self.cursor = length.saturating_sub(BACK);
        }
    }

    /// The next item of the history: where a turn rests, as the mind itself tells it, or another prompt joins it.
    fn take(&mut self, entry: &Entry) {
        self.cursor = entry.index.saturating_add(1);
        self.went_on |= matches!(entry.item, Item::Step { .. } | Item::Call { .. });
        // A return that woke the mind from rest starts a turn, as a prompt does.
        let woke = matches!(entry.item, Item::Returned { woke: true, .. });
        match &self.key {
            None if (woke || matches!(entry.item, Item::Prompt { .. }))
                && entry.index < self.before =>
            {
                *self = self.at(entry.index);
                return;
            }
            Some(key) if self.prompt.is_none() => {
                match &entry.item {
                    Item::Prompt { key: Some(k), .. } if k == key => {
                        self.prompt = Some(entry.index);
                        self.prompted = Some(entry.index);
                        self.latest = Some(entry.index);
                    }
                    // Another caller's, given since the mind was looked at, shares the turn unless it was answered.
                    Item::Prompt { from: None, .. } => self.joined = Some(entry.index),
                    Item::Step { seen, .. }
                        if entry.uses().is_empty() && self.joined.is_some_and(|j| j < *seen) =>
                    {
                        self.joined = None;
                    }
                    _ => {}
                }
                return;
            }
            _ => {}
        }
        if let Some((at, _)) = self.end {
            if matches!(entry.item, Item::Ended {}) {
                self.end = Some((entry.index, End::Ended));
            } else if woke && self.told.is_some_and(|told| at <= told) {
                *self = self.at(entry.index);
            }
            return;
        }
        let saw_prompt = |seen: u64| self.prompt.is_none_or(|p| seen > p);
        match &entry.item {
            Item::Prompt { from, .. } => {
                self.latest = Some(entry.index);
                self.prompted = Some(entry.index);
                // A message from the mind's parent or child steers nothing: only another caller's prompt joins.
                if from.is_none() {
                    self.joined.get_or_insert(entry.index);
                }
            }
            // A return that is not quiet has the mind asked again, as a prompt does.
            Item::Returned { quiet: None, .. } => self.latest = Some(entry.index),
            Item::Step { seen, .. } => {
                if saw_prompt(*seen) {
                    self.said.push(entry.index, entry.said());
                }
                let answered = self.latest.is_none_or(|p| p < *seen);
                if entry.uses().is_empty() && answered {
                    self.end = Some((entry.index, End::Rest));
                }
            }
            Item::Paused { reason } => {
                self.end = Some((entry.index, End::Paused(reason.clone())));
            }
            // A failure the mind waits out asks again by itself, and so does one that a prompt came after: the turn goes on.
            Item::Failed {
                error,
                seen,
                retry_ms: None,
            } if self.prompted.is_none_or(|p| p < *seen) => {
                self.end = Some((entry.index, End::Failed(error.clone())));
            }
            Item::Ended {} => self.end = Some((entry.index, End::Ended)),
            _ => {}
        }
        self.items += 1;
        self.last = format!("#{} {}", entry.index, entry.short());
    }

    /// Why the wait ends now, if it does. `needs` says the mind came to wait for a hand during the wait.
    fn stop(&self, status: &Status, needs: bool) -> Option<Reason> {
        // Without a key, the turn is not known until the history is read to where the wait began.
        if self.key.is_none() && self.cursor < self.before {
            return None;
        }
        let read = self.cursor >= status.length;
        if matches!(self.end, Some((_, End::Ended))) || (status.state == "ended" && read) {
            return Some(Reason::Ended);
        }
        match &self.end {
            // Told before: there is more to come while calls run in the background, or items are left to read.
            Some((at, End::Rest))
                if self.told.is_some_and(|told| *at <= told)
                    && !(read && status.background.is_empty()) =>
            {
                return None;
            }
            Some((_, End::Rest)) if self.joined.is_none() => return Some(Reason::Done),
            Some(_) => return Some(Reason::Changed),
            None => {}
        }
        match status.state.as_str() {
            _ if needs => Some(Reason::Changed),
            // Following no prompt, nothing under way and the history read to its end is the end. A prompt's turn ends
            // only where the history says it did: an idle state may come before the mind takes it up.
            "idle" if self.prompt.is_none() && self.key.is_none() && read => Some(Reason::Done),
            _ => None,
        }
    }

    /// Why the turn changed, said for the caller.
    fn why(&self, mind: &str, status: &Status) -> String {
        match (&self.end, self.joined) {
            (Some((_, End::Failed(error))), _) => {
                format!(
                    "{mind} could not ask its model: {}",
                    history::line_of(error, 300)
                )
            }
            (Some((_, End::Paused(reason))), _) => {
                format!("{mind} paused: {}", history::line_of(reason, 300))
            }
            (Some((_, End::Rest)), Some(joined)) => format!(
                "{mind} answered, and another prompt came into its turn at #{joined}: the answer may cover both"
            ),
            _ => needs(mind, status),
        }
    }
}

/// What a turn's steps said: the last whole, and the start of each before it, the newest `EARLIER_KEPT` of them.
#[derive(Default)]
struct Said {
    /// The last, and the index of its step.
    last: String,
    at: u64,
    /// The start of each, and how many characters it had.
    earlier: VecDeque<(String, usize)>,
    /// Whether some earlier were left out.
    dropped: bool,
}

impl Said {
    fn push(&mut self, index: u64, text: String) {
        if text.is_empty() {
            return;
        }
        let last = std::mem::replace(&mut self.last, text);
        self.at = index;
        if last.is_empty() {
            return;
        }
        if self.earlier.len() == EARLIER_KEPT {
            self.earlier.pop_front();
            self.dropped = true;
        }
        self.earlier
            .push_back((last.chars().take(EARLIER).collect(), last.chars().count()));
    }

    /// The words for the caller: the last whole, up to `max`, and as much of each before it as is left; and whether
    /// the last is whole.
    fn words(&self, max: usize) -> (String, bool) {
        let (last, cut) = cut(&self.last, max);
        let mut left = max.saturating_sub(last.chars().count());
        let mut parts = vec![last];
        let mut out = self.dropped;
        for (start, length) in self.earlier.iter().rev() {
            if left < 50 {
                out = true;
                break;
            }
            let keep = left.min(EARLIER);
            let part = if *length <= keep {
                start.clone()
            } else {
                let kept: String = start.chars().take(keep).collect();
                format!("{kept}… [{} more]", length - keep)
            };
            left = left.saturating_sub(part.chars().count() + 2);
            parts.push(part);
        }
        if out {
            parts.push("[earlier words left out]".to_owned());
        }
        parts.reverse();
        (parts.join("\n\n"), !cut)
    }
}

/// What a mind that waits for a hand waits for.
fn needs(mind: &str, status: &Status) -> String {
    if status.waiting.is_empty() {
        format!("{mind} has no hand; it goes on when one attaches")
    } else {
        format!(
            "{mind} waits for its hand {}; it goes on when that attaches",
            status.waiting.join(", ")
        )
    }
}

/// `name` if it is a mind's name as mensor's are: 1 to 64 ASCII letters, digits, `-`, `_` or `.`, the first a letter
/// or digit. Nothing else goes into a request's path.
pub fn named(name: &str) -> Result<String, String> {
    let allowed = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.');
    if name.len() <= 64
        && name
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphanumeric())
        && name.bytes().all(allowed)
    {
        Ok(name.to_owned())
    } else {
        Err(format!(
            "{name:?} is not a mind's name: ASCII letters, digits, `-`, `_` and `.`, from a letter or digit"
        ))
    }
}

/// How long a wait may take.
fn wait_of(args: &Args) -> Duration {
    Duration::from_millis(args.int("timeout_ms").unwrap_or(WAIT_MS).max(LEAST_WAIT_MS))
}

/// The time left until `until`.
fn left(until: Instant) -> Duration {
    until.saturating_duration_since(Instant::now())
}

fn chars(args: &Args) -> usize {
    usize::try_from(args.int("chars").unwrap_or(CHARS)).unwrap_or(usize::MAX)
}

/// `text` cut to `max` characters, and whether it was.
fn cut(text: &str, max: usize) -> (String, bool) {
    if text.chars().count() <= max {
        (text.to_owned(), false)
    } else {
        (history::clip(text, max), true)
    }
}

/// 16 hex digits no one can guess, from the system's random source.
fn random() -> Result<String, String> {
    let mut bytes = [0u8; 8];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .map_err(|e| format!("cannot read /dev/urandom for a prompt's key: {e}"))?;
    Ok(bytes.iter().fold(String::new(), |mut hex, b| {
        let _ = write!(hex, "{b:02x}");
        hex
    }))
}
