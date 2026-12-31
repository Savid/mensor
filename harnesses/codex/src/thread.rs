//! One Codex thread, as its hooks tell of it. They decide what it does. Where they leave a turn open, though Codex's window
//! says that it waits for a prompt and goes on saying so, the turn has ended without an answer.

use std::collections::{BTreeSet, VecDeque};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use harness_kit::reply::clip;
use serde::Serialize;
use serde_json::Value;

use crate::terminal::Terminal;

/// The most bytes of a step's input or result.
const CUT: usize = 300;
/// The most steps of a turn that are kept.
pub(crate) const STEPS: usize = 50;
/// How many files are told of: the last ones.
const FILES: usize = 5;

/// What a thread does, or how it came to rest.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum State {
    /// It has yet to take its prompt.
    Starting,
    Working,
    /// Its turn is over, and it has answered.
    Idle,
    /// Its turn is over with no answer.
    Failed,
    /// It was ended before its turn was over.
    Halted,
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
    /// A helper's.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    helper: bool,
}

impl std::fmt::Display for Step {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let who = if self.helper { " by a helper" } else { "" };
        let text = format!(
            "{} {} [{}{who}] {}",
            self.tool, self.input, self.state, self.result
        );
        // On one line.
        f.write_str(&text.split_whitespace().collect::<Vec<_>>().join(" "))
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
    pub(crate) files: VecDeque<String>,
    /// The agents it started that still work.
    pub(crate) helpers: BTreeSet<String>,
    /// When its turn began, and how long that took.
    began: Instant,
    took: Option<Duration>,
}

impl Thread {
    pub(crate) fn new(folder: PathBuf, model: Option<String>, effort: Option<String>) -> Thread {
        Thread {
            id: String::new(),
            folder,
            model,
            effort,
            terminal: None,
            state: State::Starting,
            typed: false,
            told: false,
            doubted: None,
            reply: String::new(),
            error: String::new(),
            steps: VecDeque::new(),
            files: VecDeque::new(),
            helpers: BTreeSet::new(),
            began: Instant::now(),
            took: None,
        }
    }

    /// Whether its turn goes on, or a message waits for its next.
    pub(crate) fn open(&self) -> bool {
        self.typed || matches!(self.state, State::Starting | State::Working)
    }

    /// Whether its turn is over, and that of every helper.
    pub(crate) fn settled(&self) -> bool {
        !self.open() && self.helpers.is_empty()
    }

    /// Its state in a word.
    pub(crate) fn word(&self) -> &'static str {
        match self.state {
            State::Starting => "starting",
            State::Working => "working",
            _ if self.typed => "working",
            _ if !self.helpers.is_empty() => "helpers_working",
            State::Idle => "idle",
            State::Failed => "failed",
            State::Halted => "halted",
        }
    }

    /// How long its last turn took, or has taken so far.
    pub(crate) fn elapsed(&self) -> Duration {
        self.took.unwrap_or_else(|| self.began.elapsed())
    }

    /// Takes what a hook of its says.
    pub(crate) fn hear(&mut self, said: &Value) {
        self.doubted = None;
        let text = |name: &str| said[name].as_str().unwrap_or_default();
        let helper = text("agent_id");
        match text("hook_event_name") {
            "UserPromptSubmit" if helper.is_empty() => {
                self.typed = false;
                if self.state != State::Working {
                    self.work();
                    self.reply.clear();
                    self.steps.clear();
                    self.files.clear();
                    self.began = Instant::now();
                }
            }
            "PreToolUse" => {
                if helper.is_empty() && self.state != State::Working {
                    // It works again of its own, as after a helper's report.
                    self.work();
                }
                if self.steps.len() == STEPS {
                    self.steps.pop_front();
                }
                self.steps.push_back(Step {
                    id: text("tool_use_id").to_owned(),
                    tool: text("tool_name").to_owned(),
                    state: "running",
                    input: clip(&action(&said["tool_input"]), CUT).to_owned(),
                    result: String::new(),
                    helper: !helper.is_empty(),
                });
            }
            "PostToolUse" => {
                if let Some(step) = self.steps.iter_mut().find(|s| s.id == text("tool_use_id")) {
                    step.state = "done";
                    step.result = end(&plain(&said["tool_response"]));
                }
                if text("tool_name") == "apply_patch" {
                    self.patched(&action(&said["tool_input"]));
                }
            }
            "Stop" => {
                text("last_assistant_message").clone_into(&mut self.reply);
                self.over(State::Idle);
            }
            "SubagentStart" => {
                self.helpers.insert(helper.to_owned());
            }
            "SubagentStop" => {
                self.helpers.remove(helper);
            }
            _ => {}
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
        self.over(State::Failed);
        self.error = why;
    }

    /// Its turn has ended so.
    fn over(&mut self, state: State) {
        self.state = state;
        self.told = false;
        self.error.clear();
        self.took.get_or_insert(self.began.elapsed());
        let running = self.steps.iter_mut().filter(|s| s.state == "running");
        for step in running.filter(|s| !s.helper || state != State::Idle) {
            step.state = "unfinished";
        }
    }

    /// Its Codex has ended, and all that ran under it: whether that cut a turn short.
    pub(crate) fn ended(&mut self) -> bool {
        let cut = !self.settled();
        self.terminal = None;
        self.typed = false;
        self.doubted = None;
        self.helpers.clear();
        if cut {
            self.over(State::Halted);
        }
        cut
    }

    /// The files that a patch names.
    fn patched(&mut self, patch: &str) {
        let named = patch.lines().filter_map(|line| {
            ["*** Add File: ", "*** Update File: ", "*** Move to: "]
                .iter()
                .find_map(|mark| line.strip_prefix(mark))
        });
        for file in named {
            let file = clip(file, CUT);
            self.files.retain(|f| f != file);
            self.files.push_back(file.to_owned());
        }
        while self.files.len() > FILES {
            self.files.pop_front();
        }
    }
}

/// What a tool is given: a command or a patch as it is, anything else as JSON.
fn action(input: &Value) -> String {
    plain(
        input
            .get("command")
            .filter(|c| c.is_string())
            .unwrap_or(input),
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
