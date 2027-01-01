//! What a thread does, and how its turn on the last message stands by what Amp reports and by its messages.

use std::fmt;

use serde::de::IntoDeserializer;
use serde::{Deserialize, Serialize};

use crate::api::{Meta, Turn};
use crate::ledger::Entry;
use crate::look::Helper;
use crate::messages::{End, Tail};
use crate::{LOST_MS, SKEW_MS};

/// What a thread does, as Amp reports it or as the harness makes out from more than that.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// Its agent has yet to report.
    #[default]
    Starting,
    /// Its turn runs.
    Working,
    /// Its turn is over, with an answer once settled.
    Idle,
    /// It waits for a person to approve a tool call.
    AwaitingApproval,
    /// Its agent failed.
    Error,
    /// It has not reported since its last message, or its messages trail its report.
    Pending,
    /// Its turn is over, and a follow-up has not arrived.
    Undelivered,
    /// Its turn was cut short.
    Interrupted,
    /// Its turn ended without a whole answer.
    Incomplete,
    /// It was archived before its turn ended.
    Archived,
    /// Its own turn is over while threads it started work: their reports wake it.
    HelpersWorking,
    /// Amp no longer has it, or cannot give it: it counts as settled, and against no cap.
    Gone,
    /// One that Amp reports and the harness does not know.
    #[serde(untagged)]
    Other(String),
}

impl State {
    /// Whether the report of a thread under it starts another turn of it.
    pub(crate) fn over(&self) -> bool {
        matches!(
            self,
            State::Idle | State::Interrupted | State::Incomplete | State::Error
        )
    }
}

impl From<&str> for State {
    fn from(name: &str) -> State {
        let known: Result<_, serde::de::value::Error> =
            State::deserialize(name.into_deserializer());
        known.unwrap_or_else(|_| State::Other(name.to_owned()))
    }
}

impl fmt::Display for State {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        self.serialize(f)
    }
}

/// How the turn of a thread on its last message stands.
#[derive(Debug, Default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each is a separate fact about one turn, not a state"
)]
pub(crate) struct Stand {
    pub state: State,
    /// The turn is over.
    pub settled: bool,
    /// It is, with a follow-up still missing.
    pub lost: bool,
    /// It stopped for something other than a whole answer.
    pub changed: bool,
    /// It waits for an approval, or failed before its last message was delivered, and no wait has told of it yet.
    pub news: bool,
}

impl Stand {
    /// A turn that goes on.
    pub(crate) fn open(state: State) -> Stand {
        Stand {
            state,
            ..Stand::default()
        }
    }

    fn over(state: State) -> Stand {
        Stand {
            settled: true,
            changed: state != State::Idle,
            ..Stand::open(state)
        }
    }
}

/// How the turn of `entry` stands at `now`, by what Amp says of its thread and by the messages since the last one sent.
pub(crate) fn settle(entry: &Entry, meta: &Meta, tail: &Tail, now: u64) -> Stand {
    let said = meta.state.clone().unwrap_or_default();
    let reported = meta.state_at.unwrap_or(0);
    // Only compare against this machine's clock when Amp gave no message time.
    let fresh = meta.state_at.is_some_and(|at| {
        tail.latest.map_or_else(
            || at.saturating_add(SKEW_MS) >= entry.sent,
            |latest| at >= latest,
        )
    });
    let long = now >= reported.max(entry.sent).saturating_add(LOST_MS);
    // Expiry drops the missing IDs. Keep its outcome on a reread of the same report.
    // A new send clears settled, even if Amp still shows the previous report.
    let expired = entry.settled && entry.state == State::Undelivered && reported == entry.told;
    let asks = said == State::AwaitingApproval;
    let stand = if !fresh || said == State::Working {
        Stand::open(State::Pending)
    } else if expired || !tail.missing.is_empty() || asks {
        let lost = !asks && (expired || meta.archived || long);
        let news = reported > entry.told;
        Stand {
            state: if said == State::Idle {
                State::Undelivered
            } else {
                said
            },
            settled: lost,
            lost,
            changed: news || lost,
            news,
        }
    } else if said == State::Error {
        Stand::over(said)
    } else if let Some(state) = ended(entry, tail, reported) {
        Stand::over(state)
    } else if said == State::Idle && long {
        Stand::over(State::Incomplete)
    } else {
        Stand::open(said)
    };
    if !meta.archived || stand.settled {
        return stand;
    }
    // Archiving stops the agent, whatever state Amp goes on reporting.
    let answered = tail.end == End::Answered && tail.missing.is_empty();
    Stand {
        news: stand.news,
        ..Stand::over(if answered {
            State::Idle
        } else {
            State::Archived
        })
    }
}

/// How a settled thread stands given the threads under it, and when one of them asked for an approval not yet told of. It
/// does not settle while they work, or once one has woken it: `own` is the turn it runs by the live list, which the
/// metadata trails. `unsure` is whether more may be under it.
pub(crate) fn hold(
    mut stand: Stand,
    own: Option<&Turn>,
    helpers: &[Helper],
    unsure: bool,
    told: u64,
) -> (Stand, Option<u64>) {
    if !stand.state.over() {
        return (stand, None);
    }
    if own.is_none() && helpers.is_empty() {
        stand.changed |= unsure;
        return (stand, None);
    }
    let asks = helpers
        .iter()
        .filter(|h| h.state == State::AwaitingApproval);
    let asked = asks.map(|h| h.at).max();
    let asked = asked.filter(|at| own.is_none() && *at > told);
    let held = Stand {
        news: asked.is_some(),
        changed: asked.is_some(),
        ..Stand::open(own.map_or(State::HelpersWorking, |own| own.state.clone()))
    };
    (held, asked)
}

/// How a turn ended that Amp reports over. An interrupt can end a delivered turn before the agent has said anything.
fn ended(entry: &Entry, tail: &Tail, reported: u64) -> Option<State> {
    match tail.end {
        End::Answered => Some(State::Idle),
        End::Interrupted => Some(State::Interrupted),
        End::Incomplete => Some(State::Incomplete),
        End::Pending => (entry.halted)
            .is_some_and(|before| reported > before)
            .then_some(State::Interrupted),
    }
}

#[cfg(test)]
mod tests {
    use super::State;

    #[test]
    fn a_state_keeps_its_name_though_the_harness_does_not_know_it() {
        for (name, state) in [
            ("awaiting_approval", State::AwaitingApproval),
            ("napping", State::Other("napping".into())),
        ] {
            assert_eq!(State::from(name), state);
            assert_eq!(state.to_string(), name);
            let json = serde_json::to_string(&state).unwrap();
            assert_eq!(json, format!("{name:?}"));
            assert_eq!(serde_json::from_str::<State>(&json).unwrap(), state);
        }
    }
}
