//! The helpers under a thread: those that its agent starts, and that those start. The hooks give a helper's id as it starts,
//! and apart from that who asked for one, by what name. They are put together only where no other helper can be meant.

use std::collections::BTreeSet;

use harness_kit::reply::clip;
use serde_json::{Value, json};

use crate::agent::{Agent, Did, Start};
use crate::thread::{CUT, State};

/// A helper under a thread, or under another helper there.
#[derive(Debug, Default)]
pub(crate) struct Helper {
    /// The agent's id for it.
    pub(crate) id: String,
    /// What the agent calls its kind, as `default`.
    kind: String,
    /// The thread or helper that started it, if that is sure, as are the next two.
    under: Option<String>,
    name: Option<String>,
    pub(crate) task: Option<String>,
    /// It is surely in the thread's own session.
    own: bool,
    /// It was started as a thread beside this one, with a session of its own.
    beside: bool,
    /// The call that started it.
    call: String,
    /// No hook tells of its end, as none told of its start.
    pub(crate) silent: bool,
    pub(crate) state: State,
    /// Its last turn's id.
    turn: String,
}

impl Helper {
    /// The helper `id`, of that `kind`, in `turn`; `beside` if it has a session of its own.
    pub(crate) fn new(id: &str, kind: String, turn: String, beside: bool) -> Helper {
        Helper {
            id: id.to_owned(),
            kind,
            turn,
            beside,
            ..Helper::default()
        }
    }

    pub(crate) fn works(&self) -> bool {
        self.state == State::Working
    }

    /// Whether it is surely the one named `id` that started it.
    pub(crate) fn under(&self, id: &str) -> bool {
        self.under.as_deref() == Some(id)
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
        self.own = call.own && !self.beside;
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
    /// That one is the thread, or surely in its session.
    own: bool,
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

    /// The helper `new` names is at work, as a hook says, that of its start if it `starts`: whether it was at rest. If it is
    /// not known yet, it is `new`.
    pub(crate) fn at_work(&mut self, new: Helper, starts: bool) -> bool {
        let (id, turn) = (new.id.clone(), new.turn.clone());
        let id = id.as_str();
        if self.get(id).is_none() {
            let mut helper = new;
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
        helper.silent &= !starts;
        // Another hook of a turn may come after that was interrupted.
        let late = helper.state == State::Interrupted && helper.turn == turn;
        if helper.works() || late {
            return false;
        }
        helper.state = State::Working;
        helper.turn = turn;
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

    /// `by` makes the call `id`, which may `start` one. `who` is `by` if that is a helper.
    pub(crate) fn called(&mut self, who: Option<&str>, by: &str, id: &str, start: Start) {
        self.calls.push(Call {
            id: id.to_owned(),
            by: by.to_owned(),
            own: self.own(who),
            start,
            answered: false,
        });
    }

    /// Whether the helper `who`, or else the thread, is surely in the thread's own session.
    fn own(&self, who: Option<&str>) -> bool {
        let own = |id| (self.list.iter()).any(|helper| helper.id == id && helper.own);
        who.is_none_or(own)
    }

    /// That call was answered, which one that failed is not, and `did` this. The helper at work that it interrupted, if it
    /// did that.
    pub(crate) fn answered(
        &mut self,
        agent: &dyn Agent,
        who: Option<&str>,
        by: &str,
        id: &str,
        did: Did,
    ) -> Option<String> {
        let start = match did {
            Did::Interrupted(target) => return self.named(agent, who, &target),
            Did::Started(start) => start,
        };
        let call = Call {
            id: id.to_owned(),
            by: by.to_owned(),
            own: self.own(who),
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

    /// The helper at work that `who`, or the thread, names `target`, if that can be no other. A thread beside this one has
    /// names of its own, which may be the same: once there is one, a name counts only where the session is sure, so one of
    /// this thread's own whose starter is not known holds it too.
    fn named(&self, agent: &dyn Agent, who: Option<&str>, target: &str) -> Option<String> {
        let caller = match who {
            Some(id) => Some(self.list.iter().find(|helper| helper.id == id)?),
            None => None,
        };
        let alone = !self.list.iter().any(|helper| helper.beside);
        let own = |helper: &Helper| alone || helper.own;
        let counts = caller.is_none_or(own);
        // What `target` is short for, which one without a name does not tell.
        let whole = match caller.map(|caller| caller.name.as_deref()) {
            Some(None) => None,
            name => Some(agent.helper_name(name.flatten(), target)),
        };
        let is = |helper: &&Helper| {
            let name = helper.name.as_ref();
            let so = name.is_some_and(|name| name == target || Some(name) == whole.as_ref());
            helper.id == target || counts && own(helper) && so
        };
        // One that has ended may have had the same name.
        let mut all = self.list.iter().filter(is);
        let one = all.next().filter(|_| all.next().is_none())?;
        // One that names itself ends its turn by itself, which a hook tells.
        (one.works() && Some(one.id.as_str()) != who).then(|| one.id.clone())
    }
}
