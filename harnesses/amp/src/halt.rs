//! Stopping threads and all that they started: look at what works, interrupt it, and look again until nothing has worked
//! for a while. A helper is interrupted before the thread that started it, which its report would wake. What cannot be
//! told, or has yet to start, keeps a halt from saying that all are idle.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use harness_kit::caller;

use crate::SKEW_MS;
use crate::api::{Api, Failure, LIVE, Turn};
use crate::state::State;
use crate::tree::{Tree, Unsure, Whose};

/// How the harness looks at what works.
pub(crate) const PACE: Pace = Pace {
    pause: Duration::from_secs(2),
    quiet: Duration::from_secs(10),
    ask: Duration::from_secs(3),
    interrupt: Duration::from_secs(5),
};

/// How a halt looks: every `pause`, until nothing has worked for `quiet`.
#[derive(Clone, Copy)]
pub(crate) struct Pace {
    pub pause: Duration,
    /// Time for a thread just started, or woken by a report, to show as working. Amp gives ten seconds as the most its
    /// thread list trails an agent, and says that the live list, which is read here, does not.
    pub quiet: Duration,
    /// How long a halt may wait for the first live list before it interrupts unseen, and each look for whose the threads
    /// are before it goes by what it knows.
    pub ask: Duration,
    /// How long one interrupt may take, so that one with no answer does not keep the others running.
    pub interrupt: Duration,
}

/// What came of a halt.
#[derive(Default)]
pub(crate) struct Halt {
    /// The threads sent an interrupt, and when Amp said each worked, as of the last one: 0 if it did not say.
    pub interrupted: BTreeMap<String, u64>,
    /// The threads that worked at the last look, or are about to, and what came of interrupting them.
    pub working: BTreeMap<String, String>,
    /// What may be among them and at work, and why that cannot be told.
    pub unresolved: Unsure,
    /// Why the last look saw nothing.
    pub blind: Option<Failure>,
    /// A look has shown what works.
    seen: bool,
    /// Threads whose agent has not been seen to take up its last message, and when that was sent.
    due: BTreeMap<String, u64>,
    /// Nothing worked for the time it takes to tell.
    pub idle: bool,
    /// The threads archived after it, if that was asked for.
    pub archived: Option<Vec<String>>,
    /// Those that were not, and why.
    pub kept: BTreeMap<String, String>,
}

impl Halt {
    /// Halts `targets` and all under them by `until`, or until its caller has gone. Those `due` were sent a message
    /// then that no report has followed yet.
    pub(crate) fn run(
        api: &Api,
        tree: &mut Tree,
        targets: &BTreeSet<String>,
        due: BTreeMap<String, u64>,
        pace: &Pace,
        until: Instant,
    ) -> Halt {
        let mut halt = Halt {
            due,
            ..Halt::default()
        };
        let mut quiet = Instant::now();
        loop {
            halt.look(api, tree, targets, pace, until);
            if !halt.working.is_empty() || !halt.unresolved.is_empty() || halt.blind.is_some() {
                quiet = Instant::now();
            } else if quiet.elapsed() >= pace.quiet {
                halt.idle = true;
                return halt;
            }
            // Without the right to look, another look shows nothing, and one cut short would tell less than this one.
            let hopeless = halt.blind.as_ref().is_some_and(|f| !passing(f));
            let left = until.saturating_duration_since(Instant::now());
            if hopeless || left < pace.pause * 2 || caller::wait(pace.pause) {
                return halt;
            }
        }
    }

    /// Archives `targets` and all under them, the furthest down first: those `known`, each with whether Amp no longer had
    /// it, those interrupted, and those that the account's list shows from `since` on.
    pub(crate) fn archive(
        &mut self,
        api: &Api,
        tree: &mut Tree,
        targets: &BTreeSet<String>,
        mut known: BTreeMap<String, bool>,
        since: u64,
        until: Instant,
    ) {
        let (mut ids, cut) = tree.list(api, since, until);
        if let Some(why) = cut {
            self.unresolved.insert("a thread not found".to_owned(), why);
        }
        for id in targets.iter().chain(self.interrupted.keys()) {
            known.entry(id.clone()).or_default();
        }
        for (id, lost) in known
            .iter()
            .filter(|(id, _)| !ids.contains(*id))
            .collect::<Vec<_>>()
        {
            match api.metadata(id, until) {
                Ok(meta) if meta.archived => {}
                Ok(meta) => {
                    ids.insert(id.clone());
                    tree.note(meta);
                }
                Err(Failure::Status(404, _)) if *lost => {}
                Err(failure) => {
                    self.kept.insert(id.clone(), failure.describe());
                }
            }
        }
        tree.learn(api, ids.iter(), until);
        let mut found = Vec::new();
        for id in ids {
            match tree.whose(&id, |at| targets.contains(at)) {
                Whose::Ours(_, depth) => found.push((depth, id)),
                // The thread between may be deleted since.
                _ if known.contains_key(&id) => found.push((1, id)),
                Whose::Others => {}
                Whose::Unsure(why) => {
                    self.unresolved.insert(id, why);
                }
            }
        }
        found.sort_by(|a, b| b.cmp(a));
        let archived = self.archived.insert(Vec::new());
        for (_, id) in found {
            match api.archive(&id, until) {
                Ok(()) => archived.push(id),
                Err(failure) => {
                    self.kept.insert(id, failure.describe());
                }
            }
        }
    }

    /// Interrupts what works now, the furthest down first.
    fn look(
        &mut self,
        api: &Api,
        tree: &mut Tree,
        targets: &BTreeSet<String>,
        pace: &Pace,
        until: Instant,
    ) {
        let mut found = Vec::new();
        // Asked once, as it looks again anyway. The first time it must leave time to interrupt those named unseen. After
        // that a slow answer keeps nothing running, and is better than none: each look without one starts `quiet` anew.
        let now = Instant::now();
        let most = if self.seen || self.blind.is_some() {
            LIVE
        } else {
            pace.ask.min(until.saturating_duration_since(now) / 2)
        };
        match api.live(until.min(now + most), 0) {
            Ok(live) => {
                let (live, unsure) = tree.complete(live, api, pace, until);
                self.seen = true;
                self.blind = None;
                self.working.clear();
                self.unresolved = unsure;
                for (id, turn) in live.iter().filter(|(_, turn)| turn.works()) {
                    match tree.whose(id, |at| targets.contains(at)) {
                        Whose::Ours(..) if turn.state == State::Starting => {
                            self.working.insert(id.clone(), "it is starting".to_owned());
                        }
                        Whose::Ours(_, depth) => found.push((depth, id.clone(), turn.at)),
                        Whose::Others => {}
                        Whose::Unsure(why) => {
                            self.unresolved.insert(id.clone(), why);
                        }
                    }
                }
                self.interrupt(api, found, pace, until);
                self.expect(api, &live, pace, until);
            }
            // An interrupt of a thread that does not work does nothing, so those named are still stopped, once. What an
            // earlier look saw stands.
            Err(failure) => {
                if !self.seen {
                    let named = (targets.iter()).filter(|id| !self.interrupted.contains_key(*id));
                    found.extend(named.map(|id| (0, id.clone(), 0)));
                }
                self.blind = Some(failure);
                self.interrupt(api, found, pace, until);
            }
        }
    }

    /// Interrupts each of `found`: how far down it is, its id, and when Amp said it works.
    fn interrupt(
        &mut self,
        api: &Api,
        mut found: Vec<(usize, String, u64)>,
        pace: &Pace,
        until: Instant,
    ) {
        found.sort_by(|a, b| b.cmp(a));
        for (_, id, at) in found {
            let sent = api.interrupt(&id, until.min(Instant::now() + pace.interrupt));
            let why = match &sent {
                Ok(()) => "interrupted, and not seen idle since".to_owned(),
                Err((failure, true)) => format!("perhaps interrupted: {}", failure.describe()),
                Err((failure, false)) => format!("not interrupted: {}", failure.describe()),
            };
            if !matches!(sent, Err((_, false))) {
                self.interrupted.insert(id.clone(), at);
            }
            self.working.insert(id, why);
        }
    }

    /// Counts as working each thread that has yet to take up its last message, and forgets those that have.
    fn expect(&mut self, api: &Api, live: &BTreeMap<String, Turn>, pace: &Pace, until: Instant) {
        for (id, sent) in std::mem::take(&mut self.due) {
            let took = |at: u64| at.saturating_add(SKEW_MS) >= sent;
            let shown = live.get(&id);
            // One sent blind, at 0, may have come before the turn.
            let stopped = self.interrupted.get(&id).is_some_and(|at| *at > 0);
            if stopped || shown.is_some_and(|t| t.works() || took(t.at)) {
                continue;
            }
            match api.glance(&id, until.min(Instant::now() + pace.ask)) {
                Ok(meta) if meta.archived || meta.state_at.is_some_and(took) => continue,
                Err(failure) if crate::gone(&failure) => continue,
                _ => {
                    let why = "it has not been seen to take up its last message yet";
                    self.working.insert(id.clone(), why.to_owned());
                }
            }
            self.due.insert(id, sent);
        }
    }
}

/// Whether the next look may see what this one did not.
pub(crate) fn passing(failure: &Failure) -> bool {
    failure.retriable() || *failure == Failure::Late
}
