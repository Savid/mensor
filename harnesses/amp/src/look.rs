//! Looking at a thread, and waiting until one settles: its state and answer, held open while threads under it work.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::time::{Duration, Instant};

use harness_kit::{Args, Reason, Reply, Trace, caller};
use serde::Serialize;
use serde_json::json;

use crate::api::{self, Api, Failure};
use crate::ledger::Entry;
use crate::state::{self, Stand, State};
use crate::story::Story;
use crate::tree::{Live, Tree, Unsure, Whose};
use crate::{Amp, FAILURES, WAIT_MS, chars, failed, gone, line, listed, messages, shown, time};

/// One look at a thread.
#[derive(Default)]
pub(crate) struct Look {
    /// How its turn on the last message sent stands.
    pub stand: Stand,
    /// When the state looked at was reported: 0 if none has been.
    reported: u64,
    /// Who sent the last prompt, if this session did not.
    pub prompter: Option<String>,
    pub story: Story,
    pub archived: bool,
    /// Text from the latest turn.
    pub reply: String,
    /// The reply's whole length, before it was cut.
    pub chars: usize,
    pub truncated: bool,
    pub tool: String,
    /// What stopped its agent, in Amp's words.
    pub error: String,
    /// The threads under it that work, or have just ended a turn, whose report may be on its way.
    pub helpers: Vec<Helper>,
    /// Those that may be.
    pub unresolved: Unsure,
}

impl Look {
    /// Takes what `tail` says of the latest turn, so many characters of the reply.
    pub(crate) fn tell(&mut self, tail: &mut messages::Tail, chars: usize) {
        self.prompter = tail.prompter.take();
        self.story = std::mem::take(&mut tail.story);
        self.chars = tail.reply.chars().count();
        (self.reply, self.truncated) = harness_kit::reply::cap(&tail.reply, chars);
        self.tool = std::mem::take(&mut tail.tool);
    }
}

/// A thread under one of this session's.
#[derive(Clone, Debug, Serialize)]
pub(crate) struct Helper {
    pub thread: String,
    pub state: State,
    pub url: String,
    #[serde(skip)]
    at: u64,
}

/// `failure` of a request about something else than the thread looked at, of which it says nothing.
fn aside(failure: Failure) -> Failure {
    if gone(&failure) {
        Failure::Unreached(failure.describe())
    } else {
        failure
    }
}

impl Amp {
    /// Looks at one thread: its state now, and its answer once settled.
    pub(crate) fn look(
        &mut self,
        at: usize,
        chars: usize,
        live: &mut Option<Live>,
        until: Instant,
    ) -> Result<Look, Failure> {
        let entry = &mut self.ledger.threads[at];
        let meta = self.api.metadata(&entry.thread, until)?;
        let reported = meta.state_at.unwrap_or(0);
        let mut look = Look {
            reported,
            archived: meta.archived,
            ..Look::default()
        };
        let said = meta.state.clone().unwrap_or_default();
        if meta.archived || matches!(said, State::Idle | State::Error | State::AwaitingApproval) {
            // Archiving stops the agent, and Amp may go on reporting the state it had: its messages say how far it got.
            let last = if meta.archived { u64::MAX } else { reported };
            let mut tail = match messages::tail(&self.api, entry, last, until) {
                Err(Failure::HistoryLimit) => {
                    self.dirty |= entry.settled;
                    entry.settled = false;
                    return Err(Failure::HistoryLimit);
                }
                other => other?,
            };
            look.stand = state::settle(entry, &meta, &tail, time::now());
            let erred = look.stand.state == State::Error && look.stand.changed;
            if look.stand.settled {
                if live.is_none() {
                    let now = self.tree.live(&self.api, &self.pace, until);
                    *live = Some(now.map_err(aside)?);
                }
                let (live, unsure) = live.get_or_insert_default();
                (look.helpers, look.unresolved) =
                    under(&self.api, &self.tree, &entry.thread, live, unsure);
                let own = live.get(&entry.thread).filter(|turn| turn.works());
                if look.stand.state.over() {
                    look.stand.changed |= !look.unresolved.is_empty();
                    hold(&mut look, own, entry.told);
                }
            }
            if look.stand.lost && !meta.archived {
                tail.missing.clear();
            }
            let held = look.stand.state == State::HelpersWorking;
            if erred && (held || look.stand.state == State::Error) {
                // Why it failed is worth no failure of the look.
                look.error = (self.api.error(&entry.thread, tail.event, until)).unwrap_or_default();
                if look.error.is_empty() && held {
                    // Its state does not say that it failed.
                    "Amp does not say why".clone_into(&mut look.error);
                }
            }
            look.tell(&mut tail, chars);
            self.dirty |= entry.follow(tail.missing, tail.after, tail.cursor);
        } else {
            look.stand = Stand::open(said);
        }
        let Stand { state, settled, .. } = &look.stand;
        if *settled {
            self.dirty |= entry.told != reported;
            if !entry.settled || entry.told != reported {
                entry.ended = if *state == State::Archived {
                    time::now()
                } else {
                    reported
                };
            }
            entry.told = reported;
        }
        self.dirty |= entry.state != *state || entry.settled != *settled;
        entry.state = state.clone();
        entry.settled = *settled;
        entry.seen = time::now();
        Ok(look)
    }

    /// The threads to wait for: those named, or all, that have not settled or work again.
    fn wait_targets(&mut self, args: &Args, until: Instant) -> Result<Vec<usize>, Failure> {
        let (mut unread, mut unsure) = (None, Unsure::new());
        if self.ledger.threads.iter().any(|e| e.settled) {
            match self.refresh(until) {
                Ok((_, may)) => unsure = may,
                Err(failure) => unread = Some(failure),
            }
        }
        // A settled one may work again, if Amp could not say.
        let none = |why: &str| {
            let mut why = why.to_owned();
            for (id, reason) in &unsure {
                let _ = write!(why, "; {id} works, and may be under one: {reason}");
            }
            Err(unread.unwrap_or(Failure::Refused(why)))
        };
        let mut targets = Vec::new();
        if args.has("threads") {
            let named = args.texts("threads");
            for thread in &named {
                self.mine(thread, until)?;
            }
            // One taken in can move the others, or a settled one out.
            for at in named.iter().filter_map(|t| self.ledger.by_thread(t)) {
                if !self.ledger.threads[at].settled && !targets.contains(&at) {
                    targets.push(at);
                }
            }
            if targets.is_empty() {
                return none(
                    "the ledger shows every named thread settled. thread_read refreshes its state",
                );
            }
        } else {
            targets.extend(
                (0..self.ledger.threads.len()).filter(|&at| !self.ledger.threads[at].settled),
            );
            if targets.is_empty() {
                return none("the ledger has no unsettled threads. thread_read refreshes a thread");
            }
        }
        Ok(targets)
    }

    /// Whether the thread at `at` has settled but for others that may work under it, of which another look may tell.
    fn undecided(&mut self, at: usize, look: &Look) -> bool {
        let entry = &mut self.ledger.threads[at];
        let undecided = !look.unresolved.is_empty() && entry.state.over();
        entry.settled &= !undecided;
        undecided
    }

    // Only a wait delivers a notice. A halt may have seen it first.
    fn mark_told(&mut self, stops: &[(usize, Look)]) {
        for (at, look) in stops.iter().filter(|(_, look)| look.stand.news) {
            self.ledger.threads[*at].told = look.reported;
            self.dirty = true;
        }
    }

    pub(crate) fn wait(&mut self, args: &Args) -> Reply {
        let mut trace = Trace::new();
        let began = Instant::now();
        let since = time::now();
        let until = began + Duration::from_millis(args.int("timeout_ms").unwrap_or(WAIT_MS));
        let chars = chars(args);
        let targets = match self.wait_targets(args, until) {
            Ok(targets) => targets,
            Err(failure) => return Amp::failed(&failure),
        };
        let (mut prompters, mut errors) = (BTreeMap::new(), BTreeMap::new());
        let mut failures = 0;
        let mut round = 0u32;
        loop {
            let mut stops = Vec::new();
            let mut failed = None;
            let mut late = false;
            let mut limited = None;
            let mut fatal = None;
            let mut live = None;
            for &at in targets.iter().take_while(|_| !caller::wait(Duration::ZERO)) {
                match self.look(at, chars, &mut live, until) {
                    Ok(mut look) => {
                        look.story.keep(0);
                        if let Some(prompter) = &look.prompter {
                            prompters.insert(at, prompter.clone());
                        }
                        errors.insert(at, look.error.clone());
                        if failures == 0 && self.undecided(at, &look) {
                            failed = Some(Failure::Unreached(listed(&look.unresolved)));
                        } else if look.stand.settled || look.stand.changed {
                            stops.push((at, look));
                        }
                    }
                    Err(Failure::HistoryLimit) => {
                        let id = &self.ledger.threads[at].thread;
                        let why = format!("{id}: {}", Failure::HistoryLimit.describe());
                        trace.push("history limit", id);
                        limited = Some(Reply::new(Reason::Bound, why));
                    }
                    Err(Failure::Late) => {
                        late = true;
                        break;
                    }
                    // Reported once, as settled: from here it is skipped, and counts against no cap.
                    Err(failure) if gone(&failure) => {
                        self.lose(at);
                        let thread = &self.ledger.threads[at].thread;
                        trace.push("gone", &format!("{thread}: {}", failure.describe()));
                        let mut look = Look::default();
                        (look.stand.settled, look.stand.changed) = (true, true);
                        stops.push((at, look));
                    }
                    // A rate limit clears within the minute.
                    Err(failure)
                        if matches!(failure, Failure::Status(429, _))
                            || failure.retriable() && failures < FAILURES =>
                    {
                        failed = Some(failure);
                    }
                    Err(failure) => {
                        let thread = &self.ledger.threads[at].thread;
                        trace.push("failed", &format!("{thread}: {}", failure.describe()));
                        let mut reply = Amp::failed(&failure);
                        reply.stopped.detail = format!("{thread}: {}", reply.stopped.detail);
                        fatal = Some(reply);
                    }
                }
            }
            self.mark_told(&stops);
            // The answer matters more: a daemon started again tells it again.
            if let Err(why) = self.save_if_changed() {
                trace.push("unsaved", &why);
            }
            round += 1;
            if !stops.is_empty() {
                let after = began.elapsed().as_millis();
                trace.push("settled", &format!("after {after} ms, {round} looks"));
                return self.answer(&targets, &stops, &prompters, &errors, since, trace);
            }
            if let Some(reply) = fatal.or(limited) {
                return reply.trace(trace);
            }
            let left = until.saturating_duration_since(Instant::now());
            if late || left.is_zero() {
                return self.answer(&targets, &[], &prompters, &errors, since, trace);
            }
            // Amp reports a thread's state up to about ten seconds late: look often at first, then less; and back
            // off while it cannot be reached.
            let pause = if let Some(failure) = failed {
                trace.push("unreached", &failure.describe());
                failures += u32::from(!matches!(failure, Failure::Status(429, _)));
                Duration::from_secs(1 << failures.max(1))
            } else {
                failures = 0;
                if began.elapsed() < Duration::from_secs(20) {
                    Duration::from_secs(2)
                } else {
                    Duration::from_secs(5)
                }
            };
            if caller::wait(pause.min(left)) {
                return self.answer(&targets, &[], &prompters, &errors, since, trace);
            }
        }
    }

    fn answer(
        &self,
        targets: &[usize],
        stops: &[(usize, Look)],
        prompters: &BTreeMap<usize, String>,
        errors: &BTreeMap<usize, String>,
        since: u64,
        trace: Trace,
    ) -> Reply {
        let mut status = Vec::new();
        let mut seen = Vec::new();
        let mut answers = Vec::new();
        for &at in targets {
            let entry = &self.ledger.threads[at];
            let mut fact = self.seen(at, since);
            let stop = stops.iter().find(|(a, _)| *a == at).map(|(_, look)| look);
            let how = match stop {
                Some(_) => "is",
                None if entry.seen >= since => "is still",
                None => "was last seen",
            };
            status.push(line(entry, fact.elapsed_s, how));
            fact.prompted_by = prompters.get(&at).map(String::as_str);
            if let Some(look) = stop {
                fact = fact.with(look);
                answers.push((entry.thread.as_str(), look));
            } else if let Some(error) = errors.get(&at).filter(|e| !e.is_empty()) {
                fact.error = error;
                status.push(failed(&entry.thread, error));
            }
            seen.push(fact);
        }
        let (reason, detail) = if stops.is_empty() {
            let why = if caller::wait(Duration::ZERO) {
                "the wait was cut short, as its caller has gone or a stop waits; no thread has settled"
            } else {
                "no thread settled in time"
            };
            (Reason::Bound, why)
        } else if let Some((at, look)) = stops.iter().find(|(_, look)| look.stand.changed) {
            (Reason::Changed, change(&self.ledger.threads[*at], look))
        } else {
            (Reason::Done, "")
        };
        Reply::new(reason, detail)
            .view(shown(&status, &answers))
            .facts(&json!({"threads": seen}))
            .trace(trace)
    }
}

/// Why a thread's reply is `changed`, from its state.
pub(crate) fn change(entry: &Entry, look: &Look) -> &'static str {
    match entry.state {
        State::Idle => {
            "its own turn is over, but whether a thread that works is under it cannot be told, so more may come"
        }
        State::Undelivered if entry.settled => {
            "a follow-up never arrived, showing the last visible turn"
        }
        State::Undelivered => "a follow-up is still missing, showing the last visible turn",
        State::Interrupted => "the turn was interrupted",
        State::Incomplete => "the turn ended without a complete answer",
        State::Archived => "a thread was archived before its turn ended",
        State::AwaitingApproval => "a thread waits for approval",
        State::HelpersWorking => "a thread under this one waits for approval",
        State::Gone => "a thread is gone, or too long to read",
        _ if look.stand.lost => "a thread failed, and a follow-up never arrived",
        _ => "a thread failed; Amp may retry it on its own, and thread_read shows whether it did",
    }
}

/// Keeps a thread from settling whose own turn is over while threads under it work, or which one has woken: `own` is the
/// turn it runs by the live list, which the metadata trails.
fn hold(look: &mut Look, own: Option<&api::Turn>, told: u64) {
    if own.is_none() && look.helpers.is_empty() {
        return;
    }
    let asks = (look.helpers.iter()).filter(|h| h.state == State::AwaitingApproval);
    let asked = asks
        .map(|h| h.at)
        .max()
        .filter(|at| own.is_none() && *at > told);
    look.reported = asked.unwrap_or(look.reported);
    look.stand = Stand {
        news: asked.is_some(),
        changed: asked.is_some(),
        ..Stand::open(own.map_or(State::HelpersWorking, |own| own.state.clone()))
    };
}

/// The threads of `live` under `root`, without itself, and those that may be.
fn under(
    api: &Api,
    tree: &Tree,
    root: &str,
    live: &BTreeMap<String, api::Turn>,
    unsure: &Unsure,
) -> (Vec<Helper>, Unsure) {
    let (mut helpers, mut unsure) = (Vec::new(), unsure.clone());
    for (id, turn) in live.iter().filter(|(id, _)| *id != root) {
        match tree.whose(id, |at| at == root) {
            Whose::Ours(..) => helpers.push(Helper {
                thread: id.clone(),
                state: turn.state.clone(),
                url: format!("{}/threads/{id}", api.origin()),
                at: turn.at,
            }),
            Whose::Others => {}
            Whose::Unsure(why) => {
                unsure.insert(id.clone(), why);
            }
        }
    }
    (helpers, unsure)
}
