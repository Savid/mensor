//! One Codex thread, as its hooks tell of it. They decide what it does. Where they leave a turn open, though Codex's window
//! says that it waits for a prompt and goes on saying so, the turn has ended without an answer.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use harness_kit::reply::clip;
use serde::Serialize;
use serde_json::{Value, json};

use crate::WATCH;
use crate::record::Record;
use crate::server::Seen;
use crate::terminal::Terminal;

/// The most bytes of a step's input or result, where a few steps are told of.
const CUT: usize = 300;
/// The most characters of a text in the record.
const WHOLE: usize = 30_000;
/// The most of a turn's last steps that are kept beside the record.
pub(crate) const STEPS: usize = 50;

/// What a thread does, or how it came to rest, as the hooks tell it when it happens.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum State {
    /// It has yet to take its prompt.
    Starting,
    Working,
    /// Its turn is over, and it has answered.
    Idle,
    /// Its turn is over with no answer.
    Error,
    /// It was ended before its turn was over.
    Interrupted,
}

/// A tool call.
#[derive(Clone, Debug, Serialize)]
pub(crate) struct Step {
    #[serde(skip)]
    id: String,
    tool: String,
    /// `running` or `done`; `unfinished` if the turn ended first.
    state: &'static str,
    input: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    result: String,
    /// The agent under the thread that took it, if one did.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) agent: Option<String>,
}

impl std::fmt::Display for Step {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let who = (self.agent.as_ref()).map_or(String::new(), |agent| format!(" by {agent}"));
        let text = format!(
            "{} {} [{}{who}] {}",
            self.tool, self.input, self.state, self.result
        );
        // On one line.
        f.write_str(&text.split_whitespace().collect::<Vec<_>>().join(" "))
    }
}

impl State {
    fn word(self) -> &'static str {
        match self {
            State::Starting => "starting",
            State::Working => "working",
            State::Idle => "idle",
            State::Error => "error",
            State::Interrupted => "interrupted",
        }
    }
}

/// An agent under a thread, or under another agent there.
#[derive(Debug)]
pub(crate) struct Agent {
    /// Codex's id for it.
    pub(crate) id: String,
    /// What Codex calls its kind, as `default`.
    kind: String,
    /// Whether Codex's server has said the next three.
    pub(crate) met: bool,
    /// The thread or agent that started it.
    under: Option<String>,
    name: Option<String>,
    task: String,
    state: State,
    /// Since when Codex's server has said that it is at rest, and no hook.
    doubted: Option<Instant>,
}

impl Agent {
    pub(crate) fn works(&self) -> bool {
        self.state == State::Working
    }

    /// All but its answer.
    pub(crate) fn facts(&self) -> Value {
        let mut facts = json!({"agent": self.id, "type": self.kind, "state": self.state.word()});
        for (name, value) in [("under", &self.under), ("name", &self.name)] {
            if let Some(value) = value {
                facts[name] = json!(value);
            }
        }
        if !self.task.is_empty() {
            facts["task"] = json!(clip(&self.task, CUT));
        }
        facts
    }
}

#[derive(Debug)]
pub(crate) struct Thread {
    /// Codex's id for it; empty until its first hook.
    pub(crate) id: String,
    pub(crate) folder: PathBuf,
    pub(crate) model: Option<String>,
    pub(crate) effort: Option<String>,
    /// Where its Codex runs, while it does.
    pub(crate) terminal: Option<Terminal>,
    pub(crate) state: State,
    /// A message was typed that it has not taken yet.
    pub(crate) typed: bool,
    /// The caller has been given how its turn ended.
    pub(crate) told: bool,
    /// Since when its window has said other than its hooks, which have told nothing since.
    pub(crate) doubted: Option<Instant>,
    /// The answer, once its turn is over.
    pub(crate) reply: String,
    /// Why there is none.
    pub(crate) error: String,
    pub(crate) steps: VecDeque<Step>,
    /// Where the server behind its window listens.
    pub(crate) server: PathBuf,
    /// All that it and the agents under it did.
    pub(crate) record: Record,
    /// The agents under it, as they came.
    pub(crate) agents: Vec<Agent>,
    /// The last of them to end its turn, and when, until its report can wake this thread no more.
    pub(crate) reports: Option<(String, Instant)>,
    /// When its turn began, and how long that took.
    began: Instant,
    took: Option<Duration>,
}

impl Thread {
    pub(crate) fn new(
        folder: PathBuf,
        model: Option<String>,
        effort: Option<String>,
        record: Record,
    ) -> Thread {
        Thread {
            id: String::new(),
            folder,
            model,
            effort,
            terminal: None,
            server: PathBuf::new(),
            state: State::Starting,
            typed: false,
            told: false,
            doubted: None,
            reply: String::new(),
            error: String::new(),
            steps: VecDeque::new(),
            record,
            agents: Vec::new(),
            reports: None,
            began: Instant::now(),
            took: None,
        }
    }

    /// Whether its turn goes on, or a message waits for its next.
    pub(crate) fn open(&self) -> bool {
        self.typed || matches!(self.state, State::Starting | State::Working)
    }

    /// The agents under it that work.
    pub(crate) fn helpers(&self) -> impl Iterator<Item = &Agent> {
        self.agents.iter().filter(|agent| agent.works())
    }

    /// Whether its turn is over, and that of every helper, and no report of one may start another.
    pub(crate) fn settled(&self) -> bool {
        !self.open() && self.helpers().next().is_none() && self.reports.is_none()
    }

    /// Its state in a word.
    pub(crate) fn word(&self) -> &'static str {
        match self.state {
            State::Starting | State::Working => self.state.word(),
            _ if self.typed => "working",
            _ if !self.settled() => "helpers_working",
            state => state.word(),
        }
    }

    /// How long its last turn took, or has taken so far.
    pub(crate) fn elapsed(&self) -> Duration {
        self.took.unwrap_or_else(|| self.began.elapsed())
    }

    /// Takes what a hook in its window says.
    pub(crate) fn hear(&mut self, said: &Value) {
        self.doubted = None;
        let text = |name: &str| said[name].as_str().unwrap_or_default();
        // An agent's hooks have its thread's session, and its own id.
        let who = Some(text("agent_id")).filter(|id| !id.is_empty());
        let event = text("hook_event_name");
        // An agent's start is told once, but its end after each task.
        if let Some(id) = who
            && matches!(event, "SubagentStart" | "PreToolUse")
        {
            self.at_work(id, text("agent_type"));
        }
        match event {
            "UserPromptSubmit" if who.is_none() => {
                self.typed = false;
                if self.state != State::Working {
                    self.work();
                    self.reply.clear();
                    self.steps.clear();
                    self.began = Instant::now();
                }
                let prompt = whole(text("prompt"));
                self.note(
                    None,
                    json!({"kind": "turn", "state": "working", "prompt": prompt}),
                );
            }
            "PreToolUse" => {
                if who.is_none() && self.state != State::Working {
                    // It works again of its own, as after a helper's report.
                    self.work();
                    self.note(None, json!({"kind": "turn", "state": "working"}));
                }
                let input = action(&said["tool_input"]);
                self.note(
                    who,
                    json!({"kind": "step", "step": text("tool_use_id"), "tool": text("tool_name"), "state": "running", "input": whole(&input)}),
                );
                if self.steps.len() == STEPS {
                    self.steps.pop_front();
                }
                self.steps.push_back(Step {
                    id: text("tool_use_id").to_owned(),
                    tool: text("tool_name").to_owned(),
                    state: "running",
                    input: clip(&input, CUT).to_owned(),
                    result: String::new(),
                    agent: who.map(str::to_owned),
                });
            }
            "PostToolUse" => {
                let result = plain(&said["tool_response"]);
                self.note(
                    who,
                    json!({"kind": "step", "step": text("tool_use_id"), "tool": text("tool_name"), "state": "done", "result": whole(&result)}),
                );
                if let Some(step) = self.steps.iter_mut().find(|s| s.id == text("tool_use_id")) {
                    step.state = "done";
                    step.result = end(&result);
                }
            }
            "Stop" | "SubagentStop" => {
                let reply = text("last_assistant_message");
                if let Some(id) = who {
                    self.rest(id, State::Idle, reply);
                    self.reports = Some((id.to_owned(), Instant::now()));
                } else {
                    // It may have worked on after an earlier end.
                    self.took = None;
                    reply.clone_into(&mut self.reply);
                    self.over(State::Idle);
                }
            }
            _ => {}
        }
    }

    /// Adds an entry to the record: the agent `who`'s, or its own.
    fn note(&mut self, who: Option<&str>, mut entry: Value) {
        if let Some(agent) = who {
            entry["agent"] = json!(agent);
        }
        self.record.add(entry);
    }

    fn agent(&mut self, id: &str) -> Option<&mut Agent> {
        self.agents.iter_mut().find(|agent| agent.id == id)
    }

    /// The agent `id`, of that `kind`, works.
    fn at_work(&mut self, id: &str, kind: &str) {
        let new = self.agent(id).is_none();
        if new {
            self.agents.push(Agent {
                id: id.to_owned(),
                kind: kind.to_owned(),
                met: false,
                under: None,
                name: None,
                task: String::new(),
                state: State::Starting,
                doubted: None,
            });
            self.note(Some(id), json!({"kind": "agent", "type": kind}));
        }
        let Some(agent) = self.agent(id) else { return };
        agent.doubted = None;
        if !agent.works() {
            agent.state = State::Working;
            self.note(Some(id), json!({"kind": "turn", "state": "working"}));
        }
    }

    /// The turn of the agent `id` has ended so, with that answer, or that reason for none.
    pub(crate) fn rest(&mut self, id: &str, state: State, said: &str) {
        let Some(agent) = self.agent(id) else { return };
        agent.state = state;
        agent.doubted = None;
        let mut entry = json!({"kind": "turn", "state": state.word()});
        if !said.is_empty() {
            let name = if state == State::Idle {
                "reply"
            } else {
                "error"
            };
            entry[name] = json!(whole(said));
        }
        self.note(Some(id), entry);
        if state != State::Idle {
            self.unfinished(|step| step.agent.as_deref() == Some(id));
        }
    }

    /// Takes what Codex's server says of the agent `id`.
    pub(crate) fn meet(&mut self, id: &str, seen: Seen) {
        let Some(agent) = self.agent(id) else { return };
        if !agent.met {
            agent.met = true;
            (agent.under, agent.name, agent.task) = (seen.under, seen.name, seen.task);
            let mut entry = json!({"kind": "agent", "type": agent.kind, "under": agent.under, "name": agent.name});
            if !agent.task.is_empty() {
                entry["task"] = json!(whole(&agent.task));
            }
            self.note(Some(id), entry);
        }
        let Some(agent) = self.agent(id) else { return };
        match seen.over {
            Some((state, why)) if agent.works() => {
                // The hook that tells of an end may be a moment behind.
                if agent.doubted.get_or_insert_with(Instant::now).elapsed() >= WATCH {
                    self.rest(id, state, &why);
                }
            }
            _ => agent.doubted = None,
        }
    }

    /// The agent `id`, and all under it.
    pub(crate) fn family(&self, id: &str) -> Vec<String> {
        let mut family = vec![id.to_owned()];
        let mut at = 0;
        while let Some(of) = family.get(at).cloned() {
            let new = (self.agents.iter()).filter(|a| a.under.as_ref() == Some(&of));
            let new: Vec<_> = new.map(|a| a.id.clone()).collect();
            family.extend(new.into_iter().filter(|id| *id != of));
            at += 1;
        }
        family
    }

    fn work(&mut self) {
        self.state = State::Working;
        self.told = false;
        self.error.clear();
        self.took = None;
    }

    /// Its turn has ended with no answer.
    pub(crate) fn fail(&mut self, why: String) {
        self.typed = false;
        self.reply.clear();
        self.error = why;
        self.over(State::Error);
    }

    /// Its turn has ended so.
    fn over(&mut self, state: State) {
        self.state = state;
        self.told = false;
        self.took.get_or_insert(self.began.elapsed());
        let mut entry = json!({"kind": "turn", "state": state.word()});
        match state {
            State::Idle => entry["reply"] = json!(whole(&self.reply)),
            State::Error => entry["error"] = json!(whole(&self.error)),
            _ => {}
        }
        if state != State::Error {
            self.error.clear();
        }
        self.note(None, entry);
        // An agent's may go on.
        self.unfinished(|step| step.agent.is_none());
    }

    fn unfinished(&mut self, whose: impl Fn(&Step) -> bool) {
        let running = self.steps.iter_mut().filter(|s| s.state == "running");
        for step in running.filter(|step| whose(step)) {
            step.state = "unfinished";
        }
    }

    /// Its Codex has ended, and all that ran under it: whether that cut a turn short.
    pub(crate) fn ended(&mut self) -> bool {
        let cut = !self.settled();
        self.terminal = None;
        self.typed = false;
        self.doubted = None;
        self.reports = None;
        let working: Vec<_> = self.helpers().map(|agent| agent.id.clone()).collect();
        for id in working {
            self.rest(&id, State::Interrupted, "");
        }
        if cut {
            self.over(State::Interrupted);
        }
        cut
    }
}

/// What a tool is given: a command or a patch as it is, anything else as JSON. Codex encrypts what one agent writes to
/// another, which says nothing to anybody else.
fn action(input: &Value) -> String {
    if input["command"].is_string() {
        return plain(&input["command"]);
    }
    let mut input = input.clone();
    if (input["message"].as_str()).is_some_and(|text| text.starts_with("gAAAA")) {
        input["message"] = json!("(encrypted by Codex)");
    }
    plain(&input)
}

/// `text` as the record holds it.
fn whole(text: &str) -> String {
    cap(text, WHOLE).0
}

/// `text` within `max` characters: its start and its end, with how much was cut between them.
pub(crate) fn cap(text: &str, max: usize) -> (String, bool) {
    let total = text.chars().count();
    if total <= max {
        return (text.to_owned(), false);
    }
    let head = max / 4;
    let tail = max - head;
    let start: String = text.chars().take(head).collect();
    let end: String = text.chars().skip(total - tail).collect();
    (
        format!("{start}\n[… {} characters cut …]\n{end}", total - max),
        true,
    )
}

fn plain(value: &Value) -> String {
    value
        .as_str()
        .map_or_else(|| value.to_string(), str::to_owned)
}

/// The end of `text`, which says more of how a command went than its start.
fn end(text: &str) -> String {
    let mut from = text.len().saturating_sub(CUT);
    while !text.is_char_boundary(from) {
        from += 1;
    }
    let cut = if from > 0 { "… " } else { "" };
    format!("{cut}{}", &text[from..])
}
