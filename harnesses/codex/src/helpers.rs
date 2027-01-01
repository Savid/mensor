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
    /// The helpers that one of `calls` started, without a sign of which.
    unsure: BTreeSet<String>,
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
            let open = |call: &Call| call.helper.is_none();
            let its = |call: &Call| call.helper.as_deref() == Some(id);
            let mut may: Vec<_> = self.calls.iter().filter(|call| its(call)).collect();
            if may.is_empty() && event == "SubagentStart" {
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
        let open = self.calls.iter().filter(|call| call.helper.is_none());
        if open.count() <= self.unsure.len() {
            self.calls.retain(|call| call.helper.is_some());
            self.unsure.clear();
        }
    }

    /// `by` calls `tool` with that `input`.
    pub(crate) fn called(&mut self, by: &str, id: &str, tool: &str, input: &Value) {
        if is(tool, "spawn_agent") {
            self.calls.push(Call::new(by, id, input));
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
        let ends = ["interrupt_agent", "stop_agent", "close_agent"];
        if ends.iter().any(|name| is(tool, name)) {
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
            self.unsure.remove(&helper.id);
            self.learned.insert(helper.id.clone());
            self.calls.retain(|call| call.id != id);
        } else if let Some(open) = self.calls.iter_mut().find(|call| call.id == id) {
            *open = call;
        } else if call.helper.is_some() {
            self.calls.push(call);
        }
        self.settle();
        None
    }

    /// The turn of `by` is over, and with it the calls of its model: one without an answer failed. Those that a script of
    /// its model makes, whose ids begin otherwise, may still start a helper.
    pub(crate) fn over(&mut self, by: &str) {
        (self.calls).retain(|call| call.by != by || call.answered || !call.id.starts_with("call_"));
        self.settle();
    }

    /// No call will start a helper any more: their Codex has ended.
    pub(crate) fn end(&mut self) {
        self.calls.clear();
        self.unsure.clear();
    }

    /// The helper at work that `by` names `target`, if that can be no other.
    fn named(&self, by: &str, target: &str) -> Option<String> {
        let caller = self.list.iter().find(|helper| helper.id == by);
        // One that was started as a thread, which has no kind, is at the root of names of its own.
        let caller = caller.filter(|helper| !helper.kind.is_empty());
        let path = caller.map_or(Some("/root"), |helper| helper.name.as_deref());
        let path = path.map(|path| format!("{path}/{target}"));
        let is = |helper: &&Helper| {
            let name = helper.name.as_ref();
            helper.id == target || name.is_some_and(|n| n == target || Some(n) == path.as_ref())
        };
        // One beside this thread may have the same name, whichever is at work.
        let mut all = self.list.iter().filter(is);
        let one = all.next().filter(|_| all.next().is_none())?;
        // One that names itself ends its turn by itself, which a hook tells.
        (one.works() && one.id != by).then(|| one.id.clone())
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
