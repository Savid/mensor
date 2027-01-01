//! The helpers under a thread: those that its agent starts, and that those start. The hooks give a helper's id as it starts,
//! and apart from that who asked for one, by what name. They are put together only where no other helper can be meant.

use std::collections::BTreeSet;

use harness_kit::reply::clip;
use serde_json::{Value, json};

use crate::agent::{Did, Start};
use crate::thread::{CUT, State};

/// A helper under a thread, or under another helper there.
#[derive(Debug, Default)]
pub(crate) struct Helper {
    /// The agent's id for it.
    pub(crate) id: String,
    /// What the agent calls its kind, as `default`. One with a session of its own has none.
    kind: String,
    /// The thread or helper that started it, if that is sure, as are the next two.
    under: Option<String>,
    name: Option<String>,
    pub(crate) task: Option<String>,
    /// The call that started it.
    call: String,
    pub(crate) state: State,
    /// Its last turn's id.
    turn: String,
}

impl Helper {
    pub(crate) fn works(&self) -> bool {
        self.state == State::Working
    }

    pub(crate) fn facts(&self) -> Value {
        let mut facts = json!({"helper": self.id, "state": self.state.word()});
        let kind = Some(&self.kind).filter(|kind| !kind.is_empty());
        for (name, value) in [
            ("type", kind),
            ("under", self.under.as_ref()),
            ("name", self.name.as_ref()),
        ] {
            if let Some(value) = value {
                facts[name] = json!(value);
            }
        }
        if let Some(task) = &self.task {
            facts["task"] = json!(clip(task, CUT));
        }
        facts
    }

    fn of(&mut self, call: &Call) {
        self.call.clone_from(&call.id);
        self.under = Some(call.by.clone());
        self.name.clone_from(&call.start.name);
        self.task.clone_from(&call.start.task);
    }
}

/// A call that starts a helper, until it is known which.
#[derive(Clone, Debug)]
struct Call {
    id: String,
    /// The thread or helper whose call it is.
    by: String,
    start: Start,
    answered: bool,
}

#[derive(Debug, Default)]
pub(crate) struct Helpers {
    /// As they came.
    pub(crate) list: Vec<Helper>,
    calls: Vec<Call>,
    /// The helpers that one of `calls` started, without a sign of which.
    unsure: BTreeSet<String>,
    /// The helpers that more is known of than before.
    pub(crate) learned: BTreeSet<String>,
}

impl Helpers {
    pub(crate) fn get(&mut self, id: &str) -> Option<&mut Helper> {
        self.list.iter_mut().find(|helper| helper.id == id)
    }

    /// The helper `id`, of that `kind`, is at work in `turn`, as a hook says, that of its start if it
    /// `starts`: whether it was at rest.
    pub(crate) fn at_work(&mut self, id: &str, kind: &str, turn: &str, starts: bool) -> bool {
        if self.get(id).is_none() {
            let mut helper = Helper {
                id: id.to_owned(),
                kind: kind.to_owned(),
                ..Helper::default()
            };
            let open = |call: &Call| call.start.helper.is_none();
            let its = |call: &Call| call.start.helper.as_deref() == Some(id);
            let mut may: Vec<_> = self.calls.iter().filter(|call| its(call)).collect();
            if may.is_empty() && starts {
                may = self.calls.iter().filter(|call| open(call)).collect();
            }
            if let [call] = may[..] {
                helper.of(call);
                self.calls.retain(|call| call.id != helper.call);
            } else if let Some(first) = may.first() {
                let same = may.iter().all(|call| call.by == first.by);
                helper.under = same.then(|| first.by.clone());
                self.unsure.insert(id.to_owned());
            }
            self.list.push(helper);
            self.learned.insert(id.to_owned());
            self.settle();
        }
        let Some(helper) = self.get(id) else {
            return false;
        };
        // Another hook of a turn may come after that was interrupted.
        let late = helper.state == State::Interrupted && helper.turn == turn;
        if helper.works() || late {
            return false;
        }
        helper.state = State::Working;
        turn.clone_into(&mut helper.turn);
        true
    }

    /// Once as many helpers came of the open calls as there are, none of those starts another.
    fn settle(&mut self) {
        let open = (self.calls.iter()).filter(|call| call.start.helper.is_none());
        if open.count() <= self.unsure.len() {
            self.calls.retain(|call| call.start.helper.is_some());
            self.unsure.clear();
        }
    }

    /// `by` makes the call `id`, which may `start` one.
    pub(crate) fn called(&mut self, by: &str, id: &str, start: Start) {
        self.calls.push(Call {
            id: id.to_owned(),
            by: by.to_owned(),
            start,
            answered: false,
        });
    }

    /// That call was answered, which one that failed is not, and `did` this. The helper at work that it interrupted, if it
    /// did that.
    pub(crate) fn answered(&mut self, by: &str, id: &str, did: Did) -> Option<String> {
        let start = match did {
            Did::Interrupted { target, root } => return self.named(by, &target, root),
            Did::Started(start) => start,
        };
        let call = Call {
            id: id.to_owned(),
            by: by.to_owned(),
            start,
            answered: true,
        };
        let its = |helper: &&mut Helper| {
            helper.call == id || call.start.helper.as_ref() == Some(&helper.id)
        };
        if let Some(helper) = self.list.iter_mut().find(its) {
            helper.of(&call);
            self.unsure.remove(&helper.id);
            self.learned.insert(helper.id.clone());
            self.calls.retain(|call| call.id != id);
        } else if let Some(open) = self.calls.iter_mut().find(|call| call.id == id) {
            *open = call;
        } else if call.start.helper.is_some() {
            self.calls.push(call);
        }
        self.settle();
        None
    }

    /// The turn of `by` is over, and with it the calls of its model: one without an answer failed, unless it
    /// outlasts the turn.
    pub(crate) fn over(&mut self, by: &str) {
        (self.calls).retain(|call| call.by != by || call.answered || call.start.outlasts);
        self.settle();
    }

    /// No call will start a helper any more: their agent has ended.
    pub(crate) fn end(&mut self) {
        self.calls.clear();
        self.unsure.clear();
    }

    /// The helper at work that `by` names `target`, if that can be no other.
    fn named(&self, by: &str, target: &str, root: &str) -> Option<String> {
        let caller = self.list.iter().find(|helper| helper.id == by);
        let caller = caller.filter(|helper| !helper.kind.is_empty());
        let path = caller.map_or(Some(root), |helper| helper.name.as_deref());
        let path = path.map(|path| format!("{path}/{target}"));
        // Another session has names of its own, and may have the same.
        let session = self.session(by);
        let is = |helper: &&Helper| {
            let name = helper.name.as_ref();
            let so = name.is_some_and(|n| n == target || Some(n) == path.as_ref());
            helper.id == target || so && session.is_some() && self.session(&helper.id) == session
        };
        // One that has ended may have had the same name.
        let mut all = self.list.iter().filter(is);
        let one = all.next().filter(|_| all.next().is_none())?;
        // One that names itself ends its turn by itself, which a hook tells.
        (one.works() && one.id != by).then(|| one.id.clone())
    }

    /// The thread in whose session `id` is: this one or one beside it, which has no kind. Nothing if that is not sure.
    fn session<'a>(&'a self, mut id: &'a str) -> Option<&'a str> {
        // No further than there are helpers, whatever the hooks said.
        for _ in 0..=self.list.len() {
            match self.list.iter().find(|helper| helper.id == id) {
                Some(helper) if !helper.kind.is_empty() => id = helper.under.as_deref()?,
                _ => return Some(id),
            }
        }
        None
    }
}
