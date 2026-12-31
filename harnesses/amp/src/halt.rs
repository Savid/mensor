//! Stopping threads and all that they started: look at what works, interrupt it, and look again until nothing has worked
//! for a while. A helper is interrupted before the thread that started it, which its report would wake.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use harness_kit::caller;

use crate::api::{Api, Failure};
use crate::tree::Tree;

/// The most interrupts one halt sends one thread, each for work seen after the last. One stopped before those it started
/// is woken once by each report still on its way. Past five something else starts its turns, such as a person, which a
/// halt names and does not fight.
const MOST: u32 = 5;
/// How a halt looks at what works.
pub(crate) const PACE: Pace = Pace {
    pause: Duration::from_secs(2),
    quiet: Duration::from_secs(10),
    interrupt: Duration::from_secs(5),
};

/// How a halt looks: every `pause`, until nothing has worked for `quiet`.
#[derive(Clone, Copy)]
pub(crate) struct Pace {
    pub pause: Duration,
    /// Time for a thread just started, or woken by a report, to show as working. Amp gives ten seconds as the most its
    /// thread list trails an agent, and says that the live list, which is read here, does not.
    pub quiet: Duration,
    /// How long one interrupt may take, so that one with no answer does not keep the others running.
    pub interrupt: Duration,
}

/// What came of a halt.
#[derive(Default)]
pub(crate) struct Halt {
    /// How often each thread was interrupted, and when Amp said it worked, as of the last time.
    pub interrupted: BTreeMap<String, (u32, u64)>,
    /// The threads that worked at the last look, and what came of interrupting them.
    pub working: BTreeMap<String, String>,
    /// Working threads that may be among them, and why that cannot be told.
    pub unresolved: BTreeMap<String, String>,
    /// Why the last look saw nothing.
    pub blind: Option<Failure>,
    /// A look has shown what works.
    seen: bool,
    /// Nothing worked for the time it takes to tell.
    pub idle: bool,
}

impl Halt {
    /// Halts `targets` and all under them by `until`, or until its caller has gone.
    pub(crate) fn run(
        api: &Api,
        tree: &mut Tree,
        targets: &BTreeSet<String>,
        pace: Pace,
        until: Instant,
    ) -> Halt {
        let mut halt = Halt::default();
        let mut quiet = Instant::now();
        loop {
            halt.look(api, tree, targets, pace, until);
            if !halt.working.is_empty() || !halt.unresolved.is_empty() || halt.blind.is_some() {
                quiet = Instant::now();
            } else if quiet.elapsed() >= pace.quiet {
                halt.idle = true;
                return halt;
            }
            // Without the right to look, another look shows nothing.
            let hopeless = halt.blind.as_ref().is_some_and(|f| !passing(f));
            let left = until.saturating_duration_since(Instant::now());
            if hopeless || left.is_zero() || caller::wait(pace.pause.min(left)) {
                return halt;
            }
        }
    }

    /// Interrupts what works now, the furthest down first.
    fn look(
        &mut self,
        api: &Api,
        tree: &mut Tree,
        targets: &BTreeSet<String>,
        pace: Pace,
        until: Instant,
    ) {
        let mut found = Vec::new();
        match api.live(until) {
            Ok(live) => {
                self.seen = true;
                self.blind = None;
                self.working.clear();
                self.unresolved.clear();
                for (id, turn) in live {
                    match tree.up(api, &id, |at| targets.contains(at), until) {
                        Ok(Some((_, depth))) => found.push((depth, id, turn.at)),
                        Ok(None) => {}
                        Err(failure) => {
                            self.unresolved.insert(id, failure.describe());
                        }
                    }
                }
            }
            // An interrupt of a thread that does not work does nothing, so those named are still stopped, once. What an
            // earlier look saw stands.
            Err(failure) => {
                if !self.seen {
                    let named = (targets.iter()).filter(|id| !self.interrupted.contains_key(*id));
                    found.extend(named.map(|id| (0, id.clone(), 0)));
                }
                self.blind = Some(failure);
            }
        }
        found.sort_by(|a, b| b.cmp(a));
        for (_, id, at) in found {
            let (times, _) = self.interrupted.get(&id).copied().unwrap_or_default();
            let why = if times >= MOST {
                format!("it still works after {times} interrupts")
            } else {
                match api.interrupt(&id, until.min(Instant::now() + pace.interrupt)) {
                    Err(failure) if failure.answered() => {
                        format!("not interrupted: {}", failure.describe())
                    }
                    outcome => {
                        self.interrupted.insert(id.clone(), (times + 1, at));
                        outcome.map_or_else(
                            |f| format!("perhaps interrupted: {}", f.describe()),
                            |()| "interrupted, and not seen idle since".to_owned(),
                        )
                    }
                }
            };
            self.working.insert(id, why);
        }
    }
}

/// Whether the next look may see what this one did not.
fn passing(failure: &Failure) -> bool {
    failure.retriable() || *failure == Failure::Late
}
