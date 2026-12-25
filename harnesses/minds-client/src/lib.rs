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

use harness_kit::{Args, Field, Known, Reason, Reply, Spec, caller};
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
time: to have several minds work at once, give each its prompt with `timeout_ms` 0, then `mind_wait` for each.",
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
at `timeout_ms`. Once the answer to this session's prompt was given and calls run in the mind's background, it waits for \
what one that returns has the mind say. A prompt that the mind may not have had is given again first.",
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
    /// The prompt itself, while the mind may have it or not.
    unsure: Option<String>,
    /// Where what came of the prompts before it starts, as far as the caller was not told.
    owed: Option<u64>,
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
            "mind_wait" => {
                let until = Instant::now() + wait_of(args);
                match self.settle(mind, until, chars(args)) {
                    None => self.follow(mind, None, until, chars(args)),
                    Some(reply) => reply,
                }
            }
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
        // One the mind may have or not is made sure of first: asked again, it is given once, and another goes after it.
        let mut settled = false;
        if let Some(unsure) = self.asked.get(mind).and_then(|a| a.unsure.clone()) {
            let again = unsure == text;
            if let Some(mut reply) = self.settle(mind, given_by, chars(args)) {
                if again {
                    return reply;
                }
                if reply.reason() == Reason::Error {
                    reply.stopped.detail.push_str(
                        "; that is your prompt before this one, and this one was not given",
                    );
                    return reply;
                }
            } else if again {
                let note = "; it is the one you gave before, given once: ask again to give it anew";
                return self.answered(mind, args, began, None, note);
            } else {
                settled = true;
            }
        }
        let mut reply = self.give(mind, args, began);
        // The caller was last told that the one before failed.
        if settled {
            let first = "your prompt before this one was given first, once: do not ask it again";
            if matches!(reply.reason(), Reason::Error | Reason::Refused) {
                return Reply::error(format!("{}; {first}", reply.stopped.detail));
            }
            reply.view = format!("{first}\n{}", reply.view);
        }
        reply
    }

    /// Gives a mind a prompt under a key of its own, in an ask that began at `began`, and waits for its answer.
    fn give(&mut self, mind: &str, args: &Args, began: Instant) -> Reply {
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
        let mut asked = match random() {
            Ok(hex) => Asked {
                key: format!("mh-{hex}"),
                from: before.as_ref().map_or(0, |s| s.length),
                told: None,
                unsure: None,
                owed: (self.asked.get(mind))
                    .map(|e| e.owed.unwrap_or(e.told.map_or(e.from, |told| told + 1))),
            },
            Err(why) => return Reply::error(why),
        };
        match self.api.prompt(mind, text, &asked.key, given_by) {
            Ok(()) => {}
            Err((failure, false)) => return Self::not_given(mind, &failure),
            Err((failure, true)) => {
                asked.unsure = Some(text.to_owned());
                self.asked.insert(mind.to_owned(), asked);
                return Self::may_have(mind, &failure);
            }
        }
        self.asked.insert(mind.to_owned(), asked);
        let mut note = String::new();
        if let Some(status) = &before {
            match status.state.as_str() {
                "waiting" => {
                    let _ = write!(note, "; {}", needs(mind, status));
                }
                "thinking" | "working" | "retrying" => {
                    note.push_str("; it joins the turn under way, whose answer may cover that turn's prompt too");
                }
                _ => {}
            }
        }
        self.answered(mind, args, began, before.as_ref(), &note)
    }

    /// The reply to an ask that began at `began`, once the mind has the prompt: its answer, if the caller waits for it.
    /// `before` is the mind as it was before, when known, and `note` what else to say of the prompt.
    fn answered(
        &mut self,
        mind: &str,
        args: &Args,
        began: Instant,
        before: Option<&Status>,
        note: &str,
    ) -> Reply {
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
        let known = self.asked.contains_key(mind);
        match reply.reason() {
            // The prompt was stored: never a refusal, which says that nothing was done.
            Reason::Error | Reason::Refused => Reply::error(if known {
                format!(
                    "{}; {mind} has the prompt: `mind_wait` for its answer, and do not ask again",
                    reply.stopped.detail
                )
            } else {
                format!(
                    "{}: it was given the prompt, and is gone with it",
                    reply.stopped.detail
                )
            }),
            Reason::Ended => reply,
            Reason::Done if note.is_empty() => reply,
            // Its history turned out not to hold it.
            _ if !reply.facts.contains_key("prompt") => reply,
            _ => {
                reply.view = format!("{mind} has the prompt{note}\n{}", reply.view);
                reply
            }
        }
    }

    /// The reply when the mind may have the prompt or not.
    fn may_have(mind: &str, failure: &Failure) -> Reply {
        Reply::error(format!(
            "{}; {mind} may have the prompt all the same: `mind_wait` makes sure that it has it, once, and waits for its answer",
            failure.describe()
        ))
    }

    /// Gives the mind a prompt it may have once more, before a wait for its answer: under its key the host stores it
    /// once, however late another try of it arrives. The reply, when that failed or the mind has ended.
    fn settle(&mut self, mind: &str, until: Instant, chars: usize) -> Option<Reply> {
        let asked = self.asked.get_mut(mind)?;
        while let Some(text) = &asked.unsure {
            match self.api.prompt(mind, text, &asked.key, until) {
                Ok(()) => asked.unsure = None,
                // One that ended takes none: its history tells whether it had this one.
                Err((Failure::Status(409, _), _)) => {
                    asked.unsure = None;
                    return Some(self.follow(mind, None, until, chars));
                }
                Err((failure, _)) if again(&failure, until) => {}
                Err((failure @ Failure::Status(404, _), _)) => {
                    return Some(self.broken(mind, &failure));
                }
                Err((failure, _)) => return Some(Self::may_have(mind, &failure)),
            }
        }
        None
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
                Err(failure) if again(&failure, until) => {}
                Err(failure) => return self.broken(mind, &failure),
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
            // A host that starts again has no hands at first.
            waiting = lost || status.state == "waiting";
            if let Some(reason) = turn.stop(&status, needs) {
                break reason;
            }
            let cursor = turn.cursor;
            let read = self.read_on(mind, &mut turn, &mut events, &status, until, &mut heard);
            if turn.cursor > cursor {
                lost = false;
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
                // The history is read again from where it stopped.
                Err(failure) if failure.retriable() => {
                    waiting = true;
                    // The stream itself ends at `until`.
                    lost |= left(until) > RETRY_DELAY;
                    caller::wait(RETRY_DELAY.min(left(until)));
                }
                Err(failure) => return self.broken(mind, &failure),
            }
            let time = left(until);
            if time.is_zero() {
                break Reason::Bound;
            }
            match self.api.mind(mind, until) {
                Ok(now) => {
                    (heard, lost) = (now.read, false);
                    status = now;
                }
                // The time is up. A host that had little of it to answer in is not told as away.
                Err(Failure::Late) => {
                    lost |= time >= 2 * RETRY_DELAY;
                    break Reason::Bound;
                }
                Err(failure) if failure.retriable() => {
                    lost = true;
                    waiting = true;
                }
                Err(failure) => return self.broken(mind, &failure),
            }
            let unfound = quiet
                && turn.key.is_some()
                && turn.prompt.is_none()
                && status.length <= turn.cursor;
            if !lost && status.state != "ended" && (unfound || status.length < turn.cursor) {
                // The prompt's key is kept: a later wait finds no other caller's turn in its place.
                return Reply::new(
                    Reason::Changed,
                    format!("{mind}'s host lost some of its history: `mind_read` tells whether it still has your prompt"),
                )
                .view(format!("{mind} is {}", doing(&status)))
                .facts(&json!({"mind": self.fact(&status)}));
            }
        };
        let silent = lost.then(|| heard.elapsed());
        let mut reply = self.answer(mind, &turn, &status, silent, reason, chars);
        // What nobody is told is told by the next wait.
        let Some(asked) = self.asked.get_mut(mind).filter(|_| !caller::gone()) else {
            return reply;
        };
        if let Some((at, _)) = turn.end {
            asked.told = Some(at);
        }
        if let Some(prompt) = turn.prompt
            && let Some(owed) = asked.owed.take().filter(|owed| *owed < prompt)
        {
            let _ = write!(
                reply.view,
                "\n\nbefore that prompt, its history holds more than you were given: `mind_read` from #{owed}"
            );
        }
        reply
    }

    /// The reply to a wait that cannot go on. A mind that is not there took this session's prompt with it.
    fn broken(&mut self, mind: &str, failure: &Failure) -> Reply {
        if matches!(failure, Failure::Status(404, _)) {
            self.asked.remove(mind);
        }
        Self::failed(failure)
    }

    /// Reads `turn`'s history on, from where it stopped, until the turn ends, the history is quiet for `QUIET`, or
    /// `until`: why the turn ends, if it did. A stream that fails is let go, to be opened again. `heard` is when the host
    /// last sent an item.
    fn read_on(
        &self,
        mind: &str,
        turn: &mut Turn,
        events: &mut Option<Events>,
        status: &Status,
        until: Instant,
        heard: &mut Instant,
    ) -> Result<Option<Reason>, Failure> {
        if events.is_none() {
            *events = Some(self.api.events(mind, turn.cursor, until)?);
        }
        let Some(stream) = events.as_ref() else {
            return Ok(None);
        };
        loop {
            // Nobody waits any more, or a `stop` does.
            if caller::wait(Duration::ZERO) {
                return Err(Failure::Late);
            }
            match stream.next((Instant::now() + QUIET).min(until)) {
                None => return Ok(None),
                Some(Ok(entry)) => {
                    turn.take(&entry);
                    *heard = Instant::now();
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
            Reason::Bound if caller::wait(Duration::ZERO) => {
                "the wait was cut short, as its caller has gone or a stop waits".to_owned()
            }
            Reason::Bound if silent.is_some() => {
                format!("the host stopped answering before {mind}'s turn was over")
            }
            Reason::Bound if turn.end.is_some() => format!("{mind} said nothing more in time"),
            Reason::Bound if status.length > turn.cursor => format!(
                "the host did not send all of {mind}'s history in time, and it may have answered: give `mind_wait` longer, as it reads on from the prompt each time"
            ),
            Reason::Bound if status.state == "waiting" => {
                format!("{mind}'s turn is not over: {}", needs(mind, status))
            }
            Reason::Bound => {
                format!("{mind}'s turn is not over; it goes on: `mind_wait` again for its answer")
            }
            Reason::Ended if turn.key.is_some() && turn.prompt.is_none() => {
                format!("{mind} has ended, and your prompt is not in its history")
            }
            Reason::Ended => format!("{mind} has ended"),
            Reason::Changed => turn.why(mind, status),
            _ => String::new(),
        };
        let mut view = match silent {
            None => format!("{mind} is {}", doing(status)),
            Some(silent) => format!(
                "{mind} was {} when its host was last heard, {} s ago",
                doing(status),
                silent.as_secs()
            ),
        };
        if reason == Reason::Bound {
            match (turn.prompt, turn.items) {
                (None, _) if turn.key.is_some() => {}
                (_, 0) => view.push_str("; nothing yet since its prompt"),
                (_, n) => {
                    let _ = write!(view, "; {n} items since its prompt, the last {}", turn.last);
                }
            }
        }
        view.push_str(&turn.notes(status, reason));
        if let Some(why) = turn.said.cut_off {
            let _ = write!(view, "\n{why}");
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
            Ok(status) if status.state == "ended" => {
                Reply::new(Reason::Ended, format!("{mind} has ended"))
                    .facts(&json!({"mind": self.fact(&status)}))
            }
            Ok(status) => {
                let mut view = match status.state.as_str() {
                    "idle" => format!("{mind} is idle after the interrupt"),
                    _ => format!("{mind} is interrupted, and still {}", doing(&status)),
                };
                if self.asked.get(mind).is_some_and(|a| a.unsure.is_some()) {
                    view.push_str(
                        "\nit may not have had your last prompt: `mind_wait` would give it now",
                    );
                }
                Reply::new(Reason::Done, "")
                    .view(view)
                    .facts(&json!({"mind": self.fact(&status)}))
            }
            Err((failure, unsure)) => {
                let mut reply = Self::failed(&failure);
                if unsure {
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
    /// The history's length when the wait began. Without a key, its last prompt before this starts the turn.
    before: u64,
    /// The next index to read.
    cursor: u64,
    /// Where the turn ended when the caller was last told: it waits on from there for a turn that the background or the
    /// mind's kin start.
    told: Option<u64>,
    /// Where the turn before this one ended, when this is such a turn.
    follows: Option<u64>,
    /// The prompt's index, once read.
    prompt: Option<u64>,
    /// The last prompt read from the turn's own on: a request that failed before it saw that is made again.
    prompted: Option<u64>,
    /// The last prompt, or return that wakes the mind, read from the turn's own on: a step that saw it has answered
    /// every one.
    latest: Option<u64>,
    /// Whether the mind stepped or called a hand since the wait began and the caller of `take` last looked: a hand it
    /// waits for now is news.
    went_on: bool,
    /// What the steps that saw the prompt said.
    said: Said,
    /// How many items followed the prompt, and the last of them in short.
    items: u64,
    last: String,
    /// A prompt from another caller that came into the turn, or shares it from just before.
    joined: Option<u64>,
    /// While none of the caller's turns is under way, another caller's prompt that is not answered yet.
    ahead: Option<u64>,
    /// Whether a pause or a failure holds the mind until its next prompt: no return wakes it.
    held: bool,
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
            follows: None,
            prompt: None,
            prompted: None,
            latest: None,
            went_on: false,
            said: Said::default(),
            items: 0,
            last: String::new(),
            joined: None,
            ahead: None,
            held: false,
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
            follows: self.end.as_ref().map(|(at, _)| *at),
            joined: self.ahead,
            prompt: Some(index),
            prompted: Some(index),
            latest: Some(index),
            ..Turn::new(None)
        }
    }

    /// Starts on a history of `length` items: without a key, from a little way back, to find its last prompt.
    fn begin(&mut self, length: u64) {
        self.before = length;
        if self.key.is_none() {
            self.cursor = length.saturating_sub(BACK);
        }
    }

    /// The next item of the history: where a turn rests, as the mind itself tells it, or another prompt joins it.
    fn take(&mut self, entry: &Entry) {
        self.cursor = entry.index.saturating_add(1);
        self.went_on |= entry.index >= self.before
            && matches!(entry.item, Item::Step { .. } | Item::Call { .. });
        self.held = match &entry.item {
            Item::Prompt { .. } | Item::Step { .. } => false,
            Item::Paused { .. } => true,
            // One that a prompt came after is made again.
            Item::Failed {
                seen,
                retry_ms: None,
                ..
            } => self.ahead.is_none_or(|a| a < *seen),
            _ => self.held,
        };
        // A return that woke the mind from rest starts a turn, as a prompt does.
        let woke = matches!(entry.item, Item::Returned { woke: true, .. });
        if self.key.is_none() {
            if (woke || matches!(entry.item, Item::Prompt { .. })) && entry.index < self.before {
                self.end = None;
                *self = self.at(entry.index);
                return;
            }
        } else if self.prompt.is_none() || self.end.is_some() {
            // Another caller's prompt shares the turn that comes next, unless it was answered.
            match &entry.item {
                Item::Prompt { key, .. } if self.prompt.is_none() && *key == self.key => {
                    *self = self.at(entry.index);
                    return;
                }
                Item::Prompt { from: None, .. } => self.ahead = Some(entry.index),
                Item::Step { seen, .. }
                    if entry.uses().is_empty() && self.ahead.is_some_and(|a| a < *seen) =>
                {
                    self.ahead = None;
                }
                _ => {}
            }
        }
        if let Some((at, _)) = self.end {
            // What the background or the mind's kin have it say, after an answer the caller was given, is news.
            let news = match entry.item {
                Item::Returned { quiet: None, .. } => !self.held,
                Item::Prompt { from: Some(_), .. } => true,
                _ => false,
            };
            if matches!(entry.item, Item::Ended {}) {
                self.end = Some((entry.index, End::Ended));
            } else if news && self.told.is_some_and(|told| at <= told) {
                *self = self.at(entry.index);
            }
            return;
        }
        if self.key.is_some() && self.prompt.is_none() {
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
                    self.said.push(entry);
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
            // Told before: there is more to come while items are left to read, or calls that wake it at rest run in the
            // background.
            Some((at, end))
                if self.told.is_some_and(|told| *at <= told)
                    && (!read || matches!(end, End::Rest) && !status.background.is_empty()) =>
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

    /// What else to know of the turn and the mind, a line each.
    fn notes(&self, status: &Status, reason: Reason) -> String {
        let mut view = String::new();
        if !status.background.is_empty() {
            let _ = write!(
                view,
                "\n{} call(s) run in its background, {}",
                status.background.len(),
                if (status.background.iter()).any(|b| status.hands.contains(&b.hand)) {
                    "and may wake it when they return"
                } else {
                    "on a hand that is away"
                }
            );
        }
        if status.held > 0 {
            let _ = write!(
                view,
                "\n{} return(s) from its background are held until its next prompt",
                status.held
            );
        }
        if let Some(earlier) = self.follows {
            let _ = write!(
                view,
                "\nthis is what it said since its answer at #{earlier}"
            );
        }
        if let (Reason::Done | Reason::Changed, Some((at, _))) = (reason, &self.end) {
            if self.told.is_some_and(|told| *at <= told) {
                view.push_str("\nyou were told this before, and nothing new since");
            }
            if status.state != "ended" && status.length > at + 1 {
                let _ = write!(
                    view,
                    "\nits history goes on after this: `mind_read` from #{}",
                    at + 1
                );
            }
        }
        if let Some(joined) = self.joined {
            let _ = write!(
                view,
                "\nanother prompt came into its turn at #{joined}: its words may answer that too"
            );
        }
        view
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
    /// Why the newest step is not all its model had to say, if it is not.
    cut_off: Option<&'static str>,
}

impl Said {
    fn push(&mut self, step: &Entry) {
        self.cut_off = step.cut_off();
        let text = step.said();
        if text.is_empty() {
            return;
        }
        let last = std::mem::replace(&mut self.last, text);
        self.at = step.index;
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

/// Whether to ask again after `failure`, once it has waited to: not when nobody waits for the answer any more.
fn again(failure: &Failure, until: Instant) -> bool {
    failure.retriable() && left(until) > RETRY_DELAY && !caller::wait(RETRY_DELAY)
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
