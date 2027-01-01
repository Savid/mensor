//! The helpers under a thread: the agents that its Codex starts, and that those start. Codex's hooks give a helper's id as it
//! starts, and apart from that who asked for one, by what name. They are put together only where no other helper can be meant.

use std::collections::BTreeSet;

use harness_kit::reply::clip;
use serde_json::{Value, json};

use crate::thread::{CUT, State};

/// A helper under a thread, or under another helper there.
#[derive(Debug, Default)]
pub(crate) struct Helper {
    /// Codex's id for it.
    pub(crate) id: String,
    /// What Codex calls its kind, as `default`.
    kind: String,
    /// The thread or helper that started it, if that is sure, as are the next two.
    under: Option<String>,
    name: Option<String>,
    pub(crate) task: Option<String>,
    /// The call that started it, or all that may have.
    call: String,
    maybe: Vec<String>,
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
        self.name.clone_from(&call.name);
        self.task.clone_from(&call.task);
    }
}

/// A call that starts a helper, until it is known which.
#[derive(Clone, Debug)]
struct Call {
    id: String,
    /// The thread or helper whose call it is.
    by: String,
    name: Option<String>,
    task: Option<String>,
    /// The helper's id, if Codex's answer has it.
    helper: Option<String>,
    answered: bool,
}

impl Call {
    fn new(by: &str, id: &str, input: &Value) -> Call {
        let task = input["message"].as_str().filter(|text| !encrypted(text));
        Call {
            id: id.to_owned(),
            by: by.to_owned(),
            name: None,
            task: task.map(str::to_owned),
            helper: None,
            answered: false,
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct Helpers {
    /// As they came.
    pub(crate) list: Vec<Helper>,
    calls: Vec<Call>,
    /// The helpers that more is known of than before.
    pub(crate) learned: BTreeSet<String>,
}

impl Helpers {
    pub(crate) fn get(&mut self, id: &str) -> Option<&mut Helper> {
        self.list.iter_mut().find(|helper| helper.id == id)
    }

    /// The helper `id`, of that `kind`, is at work in `turn`, as the hook `event` says: whether it was at rest.
    pub(crate) fn at_work(&mut self, id: &str, kind: &str, turn: &str, event: &str) -> bool {
        if self.get(id).is_none() {
            let mut helper = Helper {
                id: id.to_owned(),
                kind: kind.to_owned(),
                ..Helper::default()
            };
            let its = |call: &Call| call.helper.as_deref() == Some(id);
            if let Some(at) = self.calls.iter().position(its) {
                helper.of(&self.calls.remove(at));
            } else if event == "SubagentStart" {
                let open = self.calls.iter().filter(|call| call.helper.is_none());
                helper.maybe = open.map(|call| call.id.clone()).collect();
            }
            self.list.push(helper);
            self.learned.insert(id.to_owned());
            self.assign();
        }
        let Some(helper) = self.get(id) else {
            return false;
        };
        // A step's hook may come after the turn was interrupted.
        let late =
            event == "PreToolUse" && helper.state == State::Interrupted && helper.turn == turn;
        if helper.works() || late {
            return false;
        }
        helper.state = State::Working;
        turn.clone_into(&mut helper.turn);
        true
    }

    /// Gives the helpers their calls. As many helpers as there are calls that may have started them have all of those, so no
    /// other helper has one.
    fn assign(&mut self) {
        loop {
            for helper in &mut self.list {
                let mut by = (self.calls.iter())
                    .filter(|c| helper.maybe.contains(&c.id))
                    .map(|c| &c.by);
                if helper.under.is_none()
                    && let Some(first) = by.next()
                    && by.all(|by| by == first)
                {
                    helper.under = Some(first.clone());
                    self.learned.insert(helper.id.clone());
                }
            }
            let unsure = || self.list.iter().filter(|helper| !helper.maybe.is_empty());
            let within = |calls: &[String]| {
                unsure()
                    .filter(|a| a.maybe.iter().all(|c| calls.contains(c)))
                    .count()
            };
            let Some(calls) = unsure()
                .map(|a| a.maybe.clone())
                .find(|calls| within(calls) >= calls.len())
            else {
                return;
            };
            for helper in &mut self.list {
                if let [only] = &calls[..]
                    && helper.maybe == calls
                    && let Some(call) = self.calls.iter().find(|call| call.id == *only)
                {
                    helper.of(call);
                    self.learned.insert(helper.id.clone());
                }
                if helper.maybe.iter().all(|call| calls.contains(call)) {
                    helper.maybe.clear();
                }
            }
            self.forget(|call| calls.contains(&call.id));
        }
    }

    /// Those calls start no helper any more.
    fn forget(&mut self, which: impl Fn(&Call) -> bool) {
        self.calls.retain(|call| !which(call));
        for helper in &mut self.list {
            helper
                .maybe
                .retain(|id| self.calls.iter().any(|call| call.id == *id));
        }
    }

    /// `by` calls `tool` with that `input`.
    pub(crate) fn called(&mut self, by: &str, id: &str, tool: &str, input: &Value) {
        if is(tool, "spawn_agent") {
            // Codex runs the calls that its model makes itself one after the other, so one before this has failed. Those
            // that a script of its model makes, whose ids begin otherwise, may run beside them.
            let own = |id: &str| id.starts_with("call_");
            self.forget(|call| call.by == by && !call.answered && own(&call.id) && own(id));
            self.calls.push(Call::new(by, id, input));
            self.assign();
        }
    }

    /// That call was answered, which one that failed is not. The helper at work that it interrupted, if it did that.
    pub(crate) fn answered(
        &mut self,
        by: &str,
        id: &str,
        tool: &str,
        input: &Value,
        answer: &Value,
    ) -> Option<String> {
        let text = |from: &Value, name: &str| from[name].as_str().map(str::to_owned);
        if is(tool, "interrupt_agent") || is(tool, "close_agent") {
            return self.named(by, input["target"].as_str()?);
        }
        let mut call = if tool == THREAD {
            let mut call = Call::new(by, id, input);
            (call.name, call.task) = (text(input, "title"), text(input, "prompt"));
            call
        } else if is(tool, "spawn_agent") {
            Call::new(by, id, input)
        } else {
            return None;
        };
        let answer = inner(answer);
        call.answered = true;
        call.helper = text(&answer, "agent_id").or(text(&answer, "threadId"));
        call.name = text(&answer, "task_name")
            .or(text(&answer, "nickname"))
            .or(call.name);
        let its =
            |helper: &&mut Helper| helper.call == id || call.helper.as_ref() == Some(&helper.id);
        if let Some(helper) = self.list.iter_mut().find(its) {
            helper.of(&call);
            helper.maybe.clear();
            self.learned.insert(helper.id.clone());
            self.forget(|call| call.id == id);
        } else if let Some(open) = self.calls.iter_mut().find(|call| call.id == id) {
            *open = call;
        } else if call.helper.is_some() {
            self.calls.push(call);
        }
        self.assign();
        None
    }

    /// The turn of `by` is over, and with it its calls: one without an answer failed.
    pub(crate) fn over(&mut self, by: &str) {
        self.forget(|call| call.by == by && !call.answered);
        self.assign();
    }

    /// No call will start a helper any more: their Codex has ended.
    pub(crate) fn end(&mut self) {
        self.forget(|_| true);
    }

    /// The helper at work that `by` names `target`, if that can be no other.
    fn named(&self, by: &str, target: &str) -> Option<String> {
        let caller = self.list.iter().find(|helper| helper.id == by);
        let path = caller.map_or(Some("/root"), |helper| helper.name.as_deref());
        let path = path.map(|path| format!("{path}/{target}"));
        let is = |helper: &&Helper| {
            helper.works()
                && (helper.id == target
                    || helper
                        .name
                        .as_ref()
                        .is_some_and(|name| *name == target || Some(name) == path.as_ref()))
        };
        let mut all = self.list.iter().filter(is);
        all.next()
            .filter(|_| all.next().is_none())
            .map(|helper| helper.id.clone())
    }
}

/// The tool of Codex's window that starts a thread beside this one, in the same Codex.
const THREAD: &str = "mcp__codex_tui__create_thread";

/// Whether `tool` is Codex's own of that `name`, which comes after that of its group.
fn is(tool: &str, name: &str) -> bool {
    tool.ends_with(name) && !tool.starts_with("mcp__")
}

/// Whether `text` is what a helper wrote to another, which Codex encrypts.
pub(crate) fn encrypted(text: &str) -> bool {
    text.starts_with("gAAAA")
}

/// What a tool answered: JSON in a text, which an MCP server's answer holds.
fn inner(answer: &Value) -> Value {
    let text = answer["content"][0]["text"].as_str().or(answer.as_str());
    text.map_or_else(
        || answer.clone(),
        |text| serde_json::from_str(text).unwrap_or_default(),
    )
}
