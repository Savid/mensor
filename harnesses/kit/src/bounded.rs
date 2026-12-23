//! A bounded loop for an action of many steps: act, observe, judge, and stop when the action is done, a bound runs out, or
//! the environment changed in a way the caller may want to decide on. The harness supplies the environment; the kit
//! enforces the bounds and says why the action stopped.

use std::time::Instant;

use crate::reply::{Reason, Trace};

/// What a harness's environment does for the loop.
pub trait Env {
    /// What one observation holds.
    type Obs;
    /// One step the loop may take.
    type Action;

    /// Observes the environment, waiting until `until` at the latest for something new; `until` in the past asks
    /// for what is there now. Errors end the action with `Reason::Error`.
    fn observe(&mut self, trace: &mut Trace, until: Instant) -> Result<Self::Obs, String>;

    /// Takes one step.
    fn act(&mut self, action: Self::Action, trace: &mut Trace) -> Result<(), String>;

    /// Compares two observations, recording in the trace what passed that does not stop the action.
    fn judge(&mut self, before: &Self::Obs, after: &Self::Obs, trace: &mut Trace) -> Verdict;
}

/// What `Env::judge` makes of a change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Nothing that matters changed: go on.
    Same,
    /// Stop, for this reason.
    Stop(Reason, String),
}

/// The bounds of one action.
#[derive(Clone, Copy, Debug)]
pub struct Bounds {
    /// Most actions the loop takes.
    pub steps: u32,
    /// When the action stops at the latest.
    pub deadline: Instant,
}

/// How an action ended: why, and the last observation.
#[derive(Debug)]
pub struct Outcome<O> {
    /// Why the action stopped.
    pub reason: Reason,
    /// What the reason is about, for a person.
    pub detail: String,
    /// The last observation, if any was made.
    pub last: Option<O>,
}

/// The detail of an action that its deadline stopped.
pub const OUT_OF_TIME: &str = "ran out of time";

/// Runs one action. `plan` gives the next step from the latest observation, or `None` once the target is reached.
pub fn run<E: Env>(
    env: &mut E,
    trace: &mut Trace,
    bounds: Bounds,
    mut plan: impl FnMut(&E::Obs) -> Option<E::Action>,
) -> Outcome<E::Obs> {
    let fail = |detail: String| Outcome {
        reason: Reason::Error,
        detail,
        last: None,
    };
    let mut obs = match env.observe(trace, Instant::now()) {
        Ok(obs) => obs,
        Err(e) => return fail(e),
    };
    let mut steps = 0u32;
    loop {
        let stop = |reason, detail: &str, last| Outcome {
            reason,
            detail: detail.to_owned(),
            last: Some(last),
        };
        let Some(action) = plan(&obs) else {
            return stop(Reason::Done, "", obs);
        };
        if steps >= bounds.steps {
            let detail = format!("took its {} steps", bounds.steps);
            return stop(Reason::Bound, &detail, obs);
        }
        if Instant::now() >= bounds.deadline {
            return stop(Reason::Bound, OUT_OF_TIME, obs);
        }
        if let Err(e) = env.act(action, trace) {
            return Outcome {
                reason: Reason::Error,
                detail: e,
                last: Some(obs),
            };
        }
        steps += 1;
        let next = match env.observe(trace, bounds.deadline) {
            Ok(next) => next,
            Err(e) => return fail(e),
        };
        match env.judge(&obs, &next, trace) {
            Verdict::Same => obs = next,
            Verdict::Stop(reason, detail) => return stop(reason, &detail, next),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    /// A counter that steps by one; seeing 3 is a change the caller wants to hear of.
    struct Counter {
        at: u32,
        stops_at: u32,
    }

    impl Env for Counter {
        type Obs = u32;
        type Action = ();

        fn observe(&mut self, _: &mut Trace, _: Instant) -> Result<u32, String> {
            Ok(self.at)
        }

        fn act(&mut self, (): (), trace: &mut Trace) -> Result<(), String> {
            self.at += 1;
            trace.push("step", &self.at.to_string());
            Ok(())
        }

        fn judge(&mut self, _: &u32, after: &u32, _: &mut Trace) -> Verdict {
            if *after == self.stops_at {
                Verdict::Stop(Reason::Changed, format!("saw {after}"))
            } else {
                Verdict::Same
            }
        }
    }

    fn bounds(steps: u32) -> Bounds {
        Bounds {
            steps,
            deadline: Instant::now() + Duration::from_secs(5),
        }
    }

    #[test]
    fn stops_when_done_changed_or_out_of_bounds() {
        let mut trace = Trace::new();
        let mut c = Counter {
            at: 0,
            stops_at: 99,
        };
        let done = run(&mut c, &mut trace, bounds(10), |&n| (n < 2).then_some(()));
        assert_eq!((done.reason, done.last), (Reason::Done, Some(2)));
        let mut c = Counter { at: 0, stops_at: 3 };
        let changed = run(&mut c, &mut trace, bounds(10), |_| Some(()));
        assert_eq!(
            (changed.reason, changed.detail.as_str()),
            (Reason::Changed, "saw 3")
        );
        let mut c = Counter {
            at: 0,
            stops_at: 99,
        };
        let bound = run(&mut c, &mut trace, bounds(4), |_| Some(()));
        assert_eq!((bound.reason, bound.last), (Reason::Bound, Some(4)));
        let late = Bounds {
            steps: 9,
            deadline: Instant::now(),
        };
        let mut c = Counter {
            at: 0,
            stops_at: 99,
        };
        assert_eq!(
            run(&mut c, &mut trace, late, |_| Some(())).reason,
            Reason::Bound
        );
        assert_eq!(trace.events().len(), 2 + 3 + 4);
    }
}
