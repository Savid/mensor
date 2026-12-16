//! mind-harness: mensor minds behind the harness contract, over their HTTP API. It lists the minds a token reaches,
//! asks one and waits for the turn that prompt starts, reads its history and interrupts it.

#![forbid(unsafe_code)]

pub mod api;
pub mod history;

use std::collections::HashMap;
use std::fmt::Write as _;
use std::io::Read;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime};

use harness_kit::{Args, Field, Harness, Known, Reason, Reply, Sessions, Spec, Trace};
use serde_json::{Value, json};

use api::{Api, Failure, Status};
use history::{Entry, Item};

/// The host asked unless the policy names another.
pub const URL: &str = "http://127.0.0.1:7878";

/// How long `ask` and `wait` wait unless told.
const WAIT_MS: u64 = 90_000;
/// How long a list, a read or an interrupt takes at most.
const CALL: Duration = Duration::from_secs(30);
/// How many items `read` gives unless told, and the most characters of a mind's words.
const READ_ITEMS: u64 = 20;
const CHARS: u64 = 4000;
/// A history page holds at most this many items.
const PAGE: u64 = 512;
/// How many pages one look reads at most.
const PAGES: usize = 4;
/// The most characters of each of a turn's earlier words, before its last.
const EARLIER: usize = 400;

/// The harness: a host's minds, and the prompts this daemon gave them.
pub struct Minds {
    /// When this daemon began: a fact's `at` counts ms from here.
    began: Instant,
    api: Api,
    /// The mind a command acts on when it names none.
    mind: Option<String>,
    /// For each mind, the last prompt this daemon gave it.
    asked: HashMap<String, Asked>,
    /// For each mind, the turn a wait that ran out of time followed, and the last of its words that wait gave.
    shown: HashMap<String, (u64, u64)>,
}

#[derive(Clone)]
struct Asked {
    key: String,
    /// The length of its history before: the prompt is at or past this index.
    from: u64,
}

impl Harness for Minds {
    const NAME: &'static str = "mind-harness";
    const VERSION: &'static str = env!("CARGO_PKG_VERSION");
    const ABOUT: &'static str = "mensor minds, each a model with hands that works through prompts: list them, ask \
one and wait for its answer, read its history and interrupt it.";

    fn commands() -> Vec<Spec> {
        let mind = || {
            Field::line(
                "mind",
                "The mind; the policy's `default_mind` if not given.",
                1,
                64,
            )
        };
        let chars = || {
            Field::int(
                "chars",
                "The most characters of the mind's words to give; 4000 if not given.",
                200,
                50_000,
            )
        };
        let timeout = |about: &'static str| Field::int("timeout_ms", about, 0, 600_000);
        vec![
            Spec::new("minds", "List the minds the token reaches, with their state, hands and length."),
            Spec::new(
                "ask",
                "Give a mind a prompt and wait for the turn it starts to end, as `wait` does. Mid-turn, the prompt \
joins the turn.",
            )
            .field(Field::text("text", "The prompt, as you would put it to a person.", 1, 20_000).required())
            .field(mind())
            .field(timeout("How long to wait, in ms; 90000 if not given, 0 to give the prompt and not wait."))
            .field(chars())
            .operand("text"),
            Spec::new(
                "wait",
                "Wait for a mind's turn to end, and give what it said: the turn of the last prompt this daemon gave \
it, or else of the last prompt in its history. It ends when the mind rests, pauses, fails, needs a hand or ends, or \
at `timeout_ms`.",
            )
            .field(mind())
            .field(timeout("How long to wait, in ms; 90000 if not given."))
            .field(chars()),
            Spec::new(
                "read",
                "Read a mind's history, one line an item: from `from`, or its newest; as many whole items as `chars` \
holds.",
            )
            .field(mind())
            .field(Field::int("from", "The first index to read; the newest items if not given.", 0, u64::MAX))
            .field(Field::int("limit", "The most items; 20 if not given.", 1, 512))
            .field(chars()),
            Spec::new("interrupt", "Stop a mind's turn. It keeps its history and hands, and waits for a prompt.")
                .field(mind()),
        ]
    }

    fn policy_spec() -> Spec {
        Spec::new(
            "policy",
            "Which host, and the mind a command acts on when it names none.",
        )
        .field(Field::line(
            "url",
            "The host, such as https://minds.example.com; http://127.0.0.1:7878 if not given.",
            8,
            200,
        ))
        .field(Field::line(
            "default_mind",
            "The mind a command acts on when it names none.",
            1,
            64,
        ))
    }

    // Every session acts on the same host and its minds.
    fn sessions(_: &Args) -> Sessions {
        Sessions::Shared
    }

    fn open(_: &Path, policy: &Args) -> Result<Minds, String> {
        Minds::connect(
            policy,
            std::env::var("MIND_TOKEN").ok().filter(|t| !t.is_empty()),
        )
    }

    fn handle(&mut self, command: &str, args: &Args) -> Reply {
        if command == "minds" {
            return self.list();
        }
        let mind = match self.mind(args) {
            Ok(mind) => mind,
            Err(why) => return Reply::refused(why),
        };
        match command {
            "ask" => self.ask(&mind, args),
            "wait" => {
                let turn = Turn::new(self.asked.get(&mind).cloned());
                self.follow(&mind, turn, None, args)
            }
            "read" => self.read(&mind, args),
            "interrupt" => self.interrupt(&mind),
            other => Reply::refused(format!("no command {other:?}")),
        }
    }

    fn stop(&mut self) -> Reply {
        Reply::new(Reason::Done, "stopped; the minds carry on")
    }
}

impl Minds {
    /// The harness for `policy`, asking with `token`.
    pub fn connect(policy: &Args, token: Option<String>) -> Result<Minds, String> {
        let mind = policy.text("default_mind").map(str::to_owned);
        if let Some(bad) = mind.as_deref().filter(|m| !named(m)) {
            return Err(format!("the policy's mind {bad:?} is not a mind's name"));
        }
        Ok(Minds {
            began: Instant::now(),
            api: Api::new(policy.text("url").unwrap_or(URL), token)?,
            mind,
            asked: HashMap::new(),
            shown: HashMap::new(),
        })
    }

    /// The same harness running another `curl`, for tests that look at how it is run.
    #[doc(hidden)]
    #[must_use]
    pub fn with_curl(mut self, curl: &str) -> Minds {
        self.api = self.api.with_curl(curl);
        self
    }

    /// The mind a request names, or the policy's.
    fn mind(&self, args: &Args) -> Result<String, String> {
        let Some(mind) = args.text("mind").or(self.mind.as_deref()) else {
            let names = match self.api.minds(Instant::now() + CALL) {
                Ok(minds) if minds.is_empty() => "the host has no mind running".to_owned(),
                Ok(minds) => {
                    let names: Vec<&str> = minds.iter().map(|m| m.name.as_str()).collect();
                    format!("the host has {}", names.join(", "))
                }
                Err(failure) => failure.describe(),
            };
            return Err(format!("name the mind: {names}"));
        };
        if !named(mind) {
            return Err(format!("{mind:?} is not a mind's name"));
        }
        Ok(mind.to_owned())
    }

    /// Ms since this daemon began.
    fn clock(&self) -> u64 {
        u64::try_from(self.began.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    /// A mind's status as a fact.
    fn fact(&self, status: &Status) -> Value {
        let state = Known::Seen {
            value: &status.state,
            at: self.clock(),
        };
        json!({"name": status.name, "state": state, "hands": status.hands, "waiting": status.waiting,
            "length": status.length})
    }

    fn failed(failure: &Failure) -> Reply {
        match failure {
            Failure::Status(401 | 403 | 404 | 409, _) => Reply::refused(failure.describe()),
            Failure::Late => Reply::new(Reason::Bound, failure.describe()),
            _ => Reply::error(failure.describe()),
        }
    }

    fn list(&self) -> Reply {
        let minds = match self.api.minds(Instant::now() + CALL) {
            Ok(minds) => minds,
            Err(failure) => return Self::failed(&failure),
        };
        let lines: Vec<String> = minds
            .iter()
            .map(|m| {
                let state = match m.state.as_str() {
                    "waiting" if m.waiting.is_empty() => "waiting for a first hand".to_owned(),
                    "waiting" => format!("waiting for {}", m.waiting.join(", ")),
                    state => state.to_owned(),
                };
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

    fn ask(&mut self, mind: &str, args: &Args) -> Reply {
        let until = Instant::now() + CALL;
        let text = args.text("text").unwrap_or_default();
        // A host that makes a mind on its first prompt knows none before it: its history starts at 0.
        let before = match self.api.mind(mind, until) {
            Ok(status) => Some(status),
            Err(Failure::Status(404, _)) => None,
            Err(failure) => return Self::failed(&failure),
        };
        let asked = Asked {
            key: format!("mh-{}", random()),
            from: before.as_ref().map_or(0, |s| s.length),
        };
        let stored = match self.api.prompt(mind, text, &asked.key, until) {
            Ok(stored) => stored,
            Err(failure) => return Self::failed(&failure),
        };
        self.asked.insert(mind.to_owned(), asked.clone());
        let mut note = String::new();
        if let Some(status) = &before {
            match status.state.as_str() {
                "waiting" => {
                    let _ = write!(note, "; {}", needs(mind, status));
                }
                "thinking" | "working" => note.push_str("; it joins the turn under way"),
                _ => {}
            }
        }
        let extra = json!({"key": asked.key, "stored": stored});
        if args.int("timeout_ms") == Some(0) {
            let mut facts = extra;
            facts["mind"] = before.as_ref().map_or(Value::Null, |s| self.fact(s));
            return Reply::new(Reason::Done, "")
                .view(format!(
                    "{mind} has the prompt{note}; `wait` for its answer"
                ))
                .facts(&facts);
        }
        let mut reply = self.follow(
            mind,
            Turn::new(Some(asked)),
            before.map(|s| s.state == "waiting"),
            args,
        );
        if !note.is_empty() {
            reply.view = format!("{mind} has the prompt{note}\n{}", reply.view);
        }
        reply.facts.insert("key".to_owned(), extra["key"].clone());
        reply
            .facts
            .insert("stored".to_owned(), extra["stored"].clone());
        reply
    }

    /// Follows `turn` until it ends, the mind needs something or ends, or the time runs out. `was_waiting` says
    /// whether the mind waited for a hand before, when known: one that did is waited on, as the hand may come.
    fn follow(
        &mut self,
        mind: &str,
        mut turn: Turn,
        was_waiting: Option<bool>,
        args: &Args,
    ) -> Reply {
        let began = Instant::now();
        let until = began + Duration::from_millis(args.int("timeout_ms").unwrap_or(WAIT_MS));
        let chars = chars(args);
        let mut waiting = was_waiting;
        let mut trace = Trace::new();
        let mut looks = 0u32;
        let mut last: Option<Status> = None;
        loop {
            looks += 1;
            let status = match (self.look(mind, &mut turn, until), last) {
                (Ok(status), _) => status,
                // Out of time mid-look: what the look before saw.
                (Err(Failure::Late), Some(status)) => {
                    return self
                        .answer(mind, &turn, &status, Reason::Bound, chars)
                        .trace(trace);
                }
                (Err(failure), _) => return Self::failed(&failure),
            };
            let now_waiting = status.state == "waiting";
            let already = *waiting.get_or_insert(now_waiting);
            if !now_waiting {
                waiting = Some(false);
            }
            let reason = turn.stop(&status, now_waiting && !already);
            let late = Instant::now() + pause(began) >= until;
            if reason.is_some() || late {
                trace.push(
                    "looked",
                    &format!("{looks} times in {} ms", began.elapsed().as_millis()),
                );
                return self
                    .answer(mind, &turn, &status, reason.unwrap_or(Reason::Bound), chars)
                    .trace(trace);
            }
            std::thread::sleep(pause(began).min(until.saturating_duration_since(Instant::now())));
            last = Some(status);
        }
    }

    /// The mind's status, and its history read on from where the turn has read to.
    fn look(&self, mind: &str, turn: &mut Turn, until: Instant) -> Result<Status, Failure> {
        let status = self.api.mind(mind, until)?;
        let mut cursor = *turn
            .cursor
            .get_or_insert(status.length.saturating_sub(PAGE));
        for _ in 0..PAGES {
            if turn.end.is_some() {
                break;
            }
            let (entries, next) = self.api.history(mind, cursor, until)?;
            if entries.is_empty() {
                break;
            }
            turn.read(entries);
            if next <= cursor {
                break;
            }
            cursor = next;
            turn.cursor = Some(next);
        }
        Ok(status)
    }

    fn answer(
        &mut self,
        mind: &str,
        turn: &Turn,
        status: &Status,
        reason: Reason,
        chars: usize,
    ) -> Reply {
        let detail = match reason {
            Reason::Bound => format!("{mind}'s turn was not over in time"),
            Reason::Ended => format!("{mind} has ended"),
            Reason::Changed => turn.why(mind, status),
            _ => String::new(),
        };
        let mut view = format!("{mind} is {}", status.state);
        let mut said: Vec<&(u64, String)> = turn.said.iter().collect();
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
            let prompt = turn.prompt.unwrap_or(0);
            if let Some(&(p, shown)) = self.shown.get(mind)
                && p == prompt
            {
                said.retain(|(at, _)| *at > shown);
            }
            if let Some((at, _)) = turn.said.last() {
                self.shown.insert(mind.to_owned(), (prompt, *at));
            }
        }
        if let Some(joined) = turn.joined {
            let _ = write!(
                view,
                "\nanother prompt came into its turn at #{joined}: `read` from #{joined} for what followed"
            );
        }
        let (words, truncated) = words(&said, chars);
        if truncated && let Some((first, _)) = said.first() {
            let _ = write!(
                view,
                "\nits words are cut: `read` from #{first} for all of them"
            );
        }
        if !words.is_empty() {
            view.push_str(&spoken(mind, &words));
        }
        let facts = json!({
            "mind": self.fact(status),
            "prompt": turn.prompt,
            "items": turn.items,
            "said_chars": turn.said.iter().map(|(_, s)| s.chars().count()).sum::<usize>(),
            "truncated": truncated,
        });
        Reply::new(reason, detail).view(view).facts(&facts)
    }

    fn read(&self, mind: &str, args: &Args) -> Reply {
        let until = Instant::now() + CALL;
        let status = match self.api.mind(mind, until) {
            Ok(status) => status,
            Err(failure) => return Self::failed(&failure),
        };
        let limit = usize::try_from(args.int("limit").unwrap_or(READ_ITEMS)).unwrap_or(usize::MAX);
        let newest = args.int("from").is_none();
        let from = args
            .int("from")
            .unwrap_or_else(|| status.length.saturating_sub(limit as u64));
        let mut entries = match self.api.history(mind, from, until) {
            Ok((entries, _)) => entries,
            Err(failure) => return Self::failed(&failure),
        };
        entries.truncate(limit);
        let lines: Vec<String> = entries.iter().map(Entry::line).collect();
        let budget = chars(args);
        // The newest items, or the first from `from`, as many whole as the budget holds, and at least one, cut.
        let kept = if newest {
            fits(lines.iter().rev(), budget)
        } else {
            fits(lines.iter(), budget)
        };
        let shown = if newest {
            &lines[lines.len() - kept..]
        } else {
            &lines[..kept]
        };
        let (text, truncated) = cut(&shown.join("\n"), budget);
        let first = entries
            .get(if newest { lines.len() - kept } else { 0 })
            .map_or(from, |e| e.index);
        let next = first.saturating_add(kept as u64);
        let mut view = format!("{mind} is {}, {} items", status.state, status.length);
        if text.is_empty() {
            let _ = write!(view, "; nothing from #{from}");
        } else {
            view.push_str(&spoken(mind, &text));
        }
        Reply::new(Reason::Done, "")
            .view(view)
            .facts(&json!({"mind": self.fact(&status), "from": first, "next": next, "truncated": truncated}))
    }

    fn interrupt(&self, mind: &str) -> Reply {
        let until = Instant::now() + CALL;
        let status = match self.api.mind(mind, until) {
            Ok(status) if status.state == "idle" => {
                return Reply::new(Reason::Done, "")
                    .view(format!("{mind} had no turn to stop: it is idle"))
                    .facts(&json!({"mind": self.fact(&status)}));
            }
            Ok(_) => self.api.interrupt(mind, until),
            Err(failure) => Err(failure),
        };
        match status {
            Ok(status) => Reply::new(Reason::Done, "")
                .view(format!("{mind} was interrupted: it is {}", status.state))
                .facts(&json!({"mind": self.fact(&status)})),
            Err(failure) => Self::failed(&failure),
        }
    }
}

/// The turn a prompt started, from what of the history has been read.
struct Turn {
    /// The prompt's key; without one, the turn of the last prompt in the history when the wait began.
    key: Option<String>,
    /// The next index to read; without one, a page back from the history's end.
    cursor: Option<u64>,
    /// Whether the history has been read yet.
    begun: bool,
    /// The prompt's index, once read.
    prompt: Option<u64>,
    /// The prompts, and the returns that start a turn as a prompt does, from the turn's own on.
    prompts: Vec<u64>,
    /// The steps that said something, with what, before another prompt came into the turn.
    said: Vec<(u64, String)>,
    /// How many items followed the prompt, and the last of them in short.
    items: u64,
    last: String,
    /// The first other prompt that came into the turn before it ended.
    joined: Option<u64>,
    end: Option<End>,
}

enum End {
    Rest,
    Paused(String),
    Failed(String),
    Ended,
}

impl Turn {
    fn new(asked: Option<Asked>) -> Turn {
        Turn {
            cursor: asked.as_ref().map(|a| a.from),
            key: asked.map(|a| a.key),
            begun: false,
            prompt: None,
            prompts: Vec::new(),
            said: Vec::new(),
            items: 0,
            last: String::new(),
            joined: None,
            end: None,
        }
    }

    fn read(&mut self, entries: Vec<Entry>) {
        let first = !std::mem::replace(&mut self.begun, true);
        if first && self.key.is_none() {
            // Following the last prompt: the first page read is the history's last, and the turn starts at its last
            // prompt, or, with none in it, at its start.
            let all = entries;
            let start = all
                .iter()
                .rposition(|e| matches!(e.item, Item::Prompt { .. } | Item::Returned {}));
            let mut all = all.into_iter();
            if let Some(start) = start {
                let prompt = all.nth(start).map(|e| e.index);
                self.prompt = prompt;
                self.prompts.extend(prompt);
            }
            for entry in all {
                self.take(&entry);
            }
            return;
        }
        for entry in entries {
            if self.prompt.is_none() {
                if let Item::Prompt { key: Some(key), .. } = &entry.item
                    && self.key.as_deref() == Some(key.as_str())
                {
                    self.prompt = Some(entry.index);
                    self.prompts.push(entry.index);
                }
                continue;
            }
            self.take(&entry);
        }
    }

    /// One item after the prompt: where a turn rests, as the mind itself tells it, or another prompt joins it.
    fn take(&mut self, entry: &Entry) {
        if self.end.is_some() {
            return;
        }
        let past = |seen: Option<u64>| match (seen, self.prompt) {
            (Some(seen), Some(prompt)) => seen > prompt,
            _ => true,
        };
        match &entry.item {
            Item::Prompt { .. } | Item::Returned {} => {
                self.prompts.push(entry.index);
                self.joined.get_or_insert(entry.index);
            }
            Item::Step { seen, .. } => {
                let said = entry.said();
                if self.joined.is_none() && !said.is_empty() {
                    self.said.push((entry.index, said));
                }
                let answered = !self
                    .prompts
                    .iter()
                    .any(|p| (*seen..entry.index).contains(p));
                if entry.uses().is_empty() && answered {
                    self.end = Some(End::Rest);
                }
            }
            Item::Paused { reason, seen } if past(*seen) => {
                self.end = Some(End::Paused(reason.clone()));
            }
            Item::Failed { error, seen } if past(*seen) => {
                self.end = Some(End::Failed(error.clone()));
            }
            Item::Ended {} => self.end = Some(End::Ended),
            _ => {}
        }
        self.items += 1;
        self.last = format!("#{} {}", entry.index, entry.short());
    }

    /// Why the wait ends now, if it does. `needs` says the mind came to wait for a hand during the wait.
    fn stop(&self, status: &Status, needs: bool) -> Option<Reason> {
        match &self.end {
            Some(End::Ended) => return Some(Reason::Ended),
            Some(End::Rest) => return Some(Reason::Done),
            Some(End::Paused(_) | End::Failed(_)) => return Some(Reason::Changed),
            None => {}
        }
        match status.state.as_str() {
            "ended" => Some(Reason::Ended),
            _ if needs => Some(Reason::Changed),
            // Following no prompt of its own, nothing under way and the history read to its end is the end. A prompt
            // of its own ends only where the history says its turn did: an idle state may come before the mind
            // takes it up.
            "idle" if self.key.is_none() && self.cursor >= Some(status.length) => {
                Some(Reason::Done)
            }
            _ => None,
        }
    }

    /// What the mind needs, said for the caller.
    fn why(&self, mind: &str, status: &Status) -> String {
        match &self.end {
            Some(End::Failed(error)) => {
                format!(
                    "{mind} could not ask its model: {}",
                    history::line_of(error, 300)
                )
            }
            Some(End::Paused(reason)) => {
                format!("{mind} paused: {}", history::line_of(reason, 300))
            }
            _ => needs(mind, status),
        }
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

/// How many of `lines`, at least one, fit whole in `budget` characters.
fn fits<'a>(lines: impl Iterator<Item = &'a String>, budget: usize) -> usize {
    let mut used = 0;
    lines
        .take_while(|line| {
            let first = used == 0;
            used += line.chars().count() + 1;
            first || used <= budget
        })
        .count()
}

/// A turn's words for the caller: its last whole, up to `max`, and as much of each before it as is left, each cut
/// to `EARLIER`; and whether any was cut or left out.
fn words(said: &[&(u64, String)], max: usize) -> (String, bool) {
    let Some(((_, last), earlier)) = said.split_last() else {
        return (String::new(), false);
    };
    let (last, mut cut_any) = cut(last, max);
    let mut left = max.saturating_sub(last.chars().count());
    let mut parts = vec![last];
    for (_, text) in earlier.iter().rev() {
        if left < 50 {
            cut_any = true;
            break;
        }
        let (part, was_cut) = cut(text, left.min(EARLIER));
        left = left.saturating_sub(part.chars().count() + 2);
        cut_any |= was_cut;
        parts.push(part);
    }
    parts.reverse();
    (parts.join("\n\n"), cut_any)
}

/// How long a wait sleeps between looks: often at first, then less.
fn pause(began: Instant) -> Duration {
    if began.elapsed() < Duration::from_secs(10) {
        Duration::from_millis(250)
    } else {
        Duration::from_secs(1)
    }
}

/// Whether `name` is a mind's name: ASCII letters, digits, `-`, `_` and `.`, starting with a letter or digit, and at
/// most 64 bytes, so it is safe in a URL's path as it is.
fn named(name: &str) -> bool {
    name.len() <= 64
        && name
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphanumeric())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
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

/// A mind's words, under its name.
fn spoken(mind: &str, text: &str) -> String {
    format!("\n\n{mind}:\n{text}")
}

/// 16 hex digits no one can guess, from the system's random source.
fn random() -> String {
    let mut bytes = [0u8; 8];
    if std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .is_err()
    {
        let state = std::collections::hash_map::RandomState::new();
        bytes = std::hash::BuildHasher::hash_one(&state, SystemTime::now()).to_le_bytes();
    }
    bytes.iter().fold(String::new(), |mut hex, b| {
        let _ = write!(hex, "{b:02x}");
        hex
    })
}
