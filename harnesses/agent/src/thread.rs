//! One thread, as its agent's hooks tell of it. They decide what it does. Where they leave a turn open, though the agent's
//! window says that it waits for a prompt and goes on saying so, the turn has ended without an answer.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use harness_kit::reply::clip;
use serde::Serialize;
use serde_json::{Value, json};

use crate::agent::{Agent, Did, Event, Heard, Start};
use crate::helpers::{Helper, Helpers};
use crate::record::Record;
use crate::terminal::Terminal;

/// The most bytes of a step's input or result, where a few steps are told of.
pub(crate) const CUT: usize = 300;
/// The most characters of a text in the record.
const WHOLE: usize = 30_000;
/// The most of a turn's last steps that are kept beside the record.
pub(crate) const STEPS: usize = 50;

/// What a thread does, or how it came to rest, as the hooks tell it when it happens.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum State {
    /// It has yet to take its prompt.
    #[default]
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
    /// The helper under the thread that took it, if one did.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) helper: Option<String>,
}

impl std::fmt::Display for Step {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let who = (self.helper.as_ref()).map_or(String::new(), |helper| format!(" by {helper}"));
        let text = format!(
            "{} {} [{}{who}] {}",
            self.tool, self.input, self.state, self.result
        );
        // On one line.
        f.write_str(&text.split_whitespace().collect::<Vec<_>>().join(" "))
    }
}

impl State {
    pub(crate) fn word(self) -> &'static str {
        match self {
            State::Starting => "starting",
            State::Working => "working",
            State::Idle => "idle",
            State::Error => "error",
            State::Interrupted => "interrupted",
        }
    }
}

#[derive(Debug)]
pub(crate) struct Thread {
    pub(crate) agent: &'static dyn Agent,
    /// The agent's id for it; empty until its first hook.
    pub(crate) id: String,
    pub(crate) folder: PathBuf,
    pub(crate) model: Option<String>,
    pub(crate) effort: Option<String>,
    /// Where its agent runs, while it does.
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
    /// Why that could not be looked at last, if it could not.
    pub(crate) unseen: Option<String>,
    /// That terminal's number, which the hooks of its agent give.
    pub(crate) number: usize,
    /// All that it and the helpers under it did.
    pub(crate) record: Record,
    pub(crate) helpers: Helpers,
    /// The last of them to end its turn, and when, until its report can wake this thread no more.
    pub(crate) reports: Option<(String, Instant)>,
    /// When its turn began, and how long that took.
    began: Instant,
    took: Option<Duration>,
}

impl Thread {
    pub(crate) fn new(
        agent: &'static dyn Agent,
        folder: PathBuf,
        model: Option<String>,
        effort: Option<String>,
        record: Record,
    ) -> Thread {
        Thread {
            agent,
            id: String::new(),
            folder,
            model,
            effort,
            terminal: None,
            unseen: None,
            number: 0,
            state: State::Starting,
            typed: false,
            told: false,
            doubted: None,
            reply: String::new(),
            error: String::new(),
            steps: VecDeque::new(),
            record,
            helpers: Helpers::default(),
            reports: None,
            began: Instant::now(),
            took: None,
        }
    }

    /// Whether its turn goes on, or a message waits for its next.
    pub(crate) fn open(&self) -> bool {
        self.typed || matches!(self.state, State::Starting | State::Working)
    }

    /// The helpers under it that work.
    pub(crate) fn working(&self) -> impl Iterator<Item = &Helper> {
        self.helpers.list.iter().filter(|helper| helper.works())
    }

    /// Whether its turn is over, and that of every helper, and no report of one may start another.
    pub(crate) fn settled(&self) -> bool {
        !self.open() && self.working().next().is_none() && self.reports.is_none()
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
    pub(crate) fn hear(&mut self, heard: Heard) {
        self.doubted = None;
        let Heard {
            session,
            helper,
            kind,
            turn,
            event,
        } = heard;
        // One that the agent's window started as a thread has a session of its own.
        let beside = Some(session).filter(|session| *session != self.id);
        let is_beside = helper.is_none() && beside.is_some();
        let who = helper.or(beside);
        let who = who.as_deref();
        let by = who.unwrap_or(&self.id).to_owned();
        let mut began = json!({"kind": "turn", "state": "working"});
        let prompted = if let Event::Prompt(prompt) = &event {
            began["prompt"] = json!(whole(prompt));
            true
        } else {
            false
        };
        // A helper's start is told once, but its end after each task.
        if let Some(id) = who {
            if !matches!(event, Event::Stepped { .. }) {
                let starts = matches!(event, Event::Starts);
                let helper = Helper::new(id, kind, turn, is_beside);
                let began_so = self.helpers.at_work(helper, starts);
                self.introduce();
                if began_so || prompted {
                    self.note(who, began);
                }
            }
        } else if prompted {
            self.typed = false;
            if self.state != State::Working {
                self.work();
                self.reply.clear();
                self.steps.clear();
                self.began = Instant::now();
            }
            self.note(None, began);
        } else if matches!(event, Event::Step { .. } | Event::Over { .. })
            && self.state != State::Working
        {
            // It works again of its own, as after a helper's report.
            self.work();
            self.note(None, began);
        }
        match event {
            Event::Prompt(_) | Event::Starts => {}
            Event::Step {
                id,
                tool,
                input,
                starts,
            } => self.step(who, &by, id, tool, &input, starts),
            Event::Stepped {
                id,
                tool,
                result,
                did,
            } => self.stepped(who, &by, &id, &tool, &result, did),
            Event::Over { reply, reports } => {
                self.helpers.over(&by);
                if let Some(id) = who {
                    self.rest(id, State::Idle, &reply);
                    if reports {
                        self.reports = Some((id.to_owned(), Instant::now()));
                    }
                } else {
                    self.reply = reply;
                    self.over(State::Idle);
                }
            }
        }
        self.introduce();
    }

    /// Takes that a step begins, `who`'s if a helper's: `by` names it or the thread.
    fn step(
        &mut self,
        who: Option<&str>,
        by: &str,
        id: String,
        tool: String,
        input: &Value,
        starts: Option<Start>,
    ) {
        if let Some(start) = starts {
            self.helpers.called(who, by, &id, start);
        }
        let input = action(input);
        self.note(
            who,
            json!({"kind": "step", "step": id, "tool": tool, "state": "running", "input": whole(&input)}),
        );
        if self.steps.len() == STEPS {
            self.steps.pop_front();
        }
        self.steps.push_back(Step {
            id,
            tool,
            state: "running",
            input: clip(&input, CUT).to_owned(),
            result: String::new(),
            helper: who.map(str::to_owned),
        });
    }

    /// Takes that a step is done, and what it `did` to a helper.
    fn stepped(
        &mut self,
        who: Option<&str>,
        by: &str,
        id: &str,
        tool: &str,
        result: &Value,
        did: Option<Did>,
    ) {
        let result = plain(result);
        self.note(
            who,
            json!({"kind": "step", "step": id, "tool": tool, "state": "done", "result": whole(&result)}),
        );
        if let Some(step) = self.steps.iter_mut().find(|s| s.id == id) {
            step.state = "done";
            step.result = end(&result);
        }
        let agent = self.agent;
        if let Some(id) = did.and_then(|did| self.helpers.answered(agent, who, by, id, did)) {
            self.rest(&id, State::Interrupted, "");
        }
    }

    /// Adds an entry to the record: the helper `who`'s, or its own.
    fn note(&mut self, who: Option<&str>, mut entry: Value) {
        if let Some(helper) = who {
            entry["helper"] = json!(helper);
        }
        self.record.add(entry);
    }

    /// Adds what was learned of the helpers.
    fn introduce(&mut self) {
        for id in std::mem::take(&mut self.helpers.learned) {
            let Some(helper) = self.helpers.get(&id) else {
                continue;
            };
            let mut entry = helper.facts();
            entry["kind"] = json!("helper");
            if let Some(task) = &helper.task {
                entry["task"] = json!(whole(task));
            }
            if let Some(entry) = entry.as_object_mut() {
                entry.remove("state");
            }
            self.record.add(entry);
        }
    }

    /// The turn of the helper `id` has ended so, with that answer if it has one.
    fn rest(&mut self, id: &str, state: State, reply: &str) {
        let Some(helper) = self.helpers.get(id) else {
            return;
        };
        helper.state = state;
        let mut entry = json!({"kind": "turn", "state": state.word()});
        if state == State::Idle {
            entry["reply"] = json!(whole(reply));
        }
        self.note(Some(id), entry);
        if state != State::Idle {
            self.unfinished(|step| step.helper.as_deref() == Some(id));
        }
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

    /// It has come to rest so, and with it its turn, if that was not over.
    fn over(&mut self, state: State) {
        let mut entry = json!({"kind": "turn", "state": state.word()});
        match state {
            State::Idle => entry["reply"] = json!(whole(&self.reply)),
            State::Error => entry["error"] = json!(whole(&self.error)),
            _ => {}
        }
        if state != State::Error {
            self.error.clear();
        }
        if self.state == State::Working {
            self.note(None, entry);
        }
        self.state = state;
        self.told = false;
        self.took.get_or_insert(self.began.elapsed());
        // A helper's may go on.
        self.unfinished(|step| step.helper.is_none());
    }

    fn unfinished(&mut self, whose: impl Fn(&Step) -> bool) {
        let running = self.steps.iter_mut().filter(|s| s.state == "running");
        for step in running.filter(|step| whose(step)) {
            step.state = "unfinished";
        }
    }

    /// Its agent has ended, and all that ran under it, `why` if not by a halt: whether that cut something short.
    pub(crate) fn ended(&mut self, why: Option<String>) -> bool {
        let (open, cut) = (self.open(), !self.settled());
        self.terminal = None;
        self.unseen = None;
        self.typed = false;
        self.doubted = None;
        self.reports = None;
        let working: Vec<_> = self.working().map(|helper| helper.id.clone()).collect();
        for id in working {
            self.rest(&id, State::Interrupted, "");
        }
        self.helpers.end();
        match why {
            _ if !cut => {}
            None => self.over(State::Interrupted),
            Some(why) if open => self.fail(why),
            Some(why) => {
                self.error = why;
                self.over(State::Error);
            }
        }
        cut
    }
}

/// What a tool is given: a command or a patch as it is, anything else as JSON.
fn action(input: &Value) -> String {
    let command = Some(&input["command"]).filter(|command| command.is_string());
    plain(command.unwrap_or(input))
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
