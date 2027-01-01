//! What an agent is to the rest of the harness: a program that works in a terminal, and whose own hooks tell what it does.
//! Whatever holds for one such program only is in its adapter.

use std::collections::BTreeMap;
use std::fmt::Debug;
use std::sync::LazyLock;
use std::time::Duration;

use serde::Serialize;
use serde_json::{Value, json};

use crate::codex::Codex;
use crate::questions::{Answer, Kind, Question};
use crate::terminal::Screen;
use crate::thread::Thread;

/// Every agent.
pub(crate) const AGENTS: [&dyn Agent; 1] = [&Codex];
/// The name of each in a request.
pub(crate) static NAMES: LazyLock<Vec<&str>> =
    LazyLock::new(|| AGENTS.iter().map(|agent| agent.about().name).collect());

/// The agent of that name.
pub(crate) fn named(name: &str) -> Option<&'static dyn Agent> {
    AGENTS.into_iter().find(|agent| agent.about().name == name)
}

/// An adapter: how one program is started, read, typed to and heard.
pub(crate) trait Agent: Debug + Sync {
    fn about(&self) -> &'static About;

    /// The command line that begins `thread`, or goes on with it if it has an id. At its hooks it runs `hook`, a line for
    /// the shell, which is held for up to `held` if it asks something.
    fn launch(&self, thread: &Thread, hook: &str, held: Duration) -> Vec<String>;

    /// What its window shows. Once a message is `typed` and not entered, that stands there too, whatever it looks like.
    fn screen(&self, screen: &Screen, typed: bool) -> Shown;

    /// What to paste so that Enter sends `text` as a message, or why it cannot be sent.
    fn entry(&self, text: &str) -> Result<String, String>;

    /// What stands in the row of its window where a message is typed. There is always something, unless that row is not there.
    fn row<'a>(&self, screen: &'a Screen) -> &'a str;

    /// What its window says of why its last turn ended without an answer.
    fn error(&self, _screen: &Screen) -> Option<String> {
        None
    }

    /// What a hook said; nothing if that does not matter.
    fn hear(&self, said: Value) -> Option<Heard>;

    /// What the hook that `said` a question prints, to hand over the answer, or why there is none. Without an answer nothing
    /// is approved.
    fn deliver(&self, said: &Value, answer: &Answer) -> String;

    /// The whole name of the helper that the one named `caller`, or else the thread, calls `target` for short.
    fn helper_name(&self, caller: Option<&str>, target: &str) -> String;
}

#[derive(Debug)]
pub(crate) struct About {
    /// Its name in a request and in facts, and in a sentence.
    pub(crate) name: &'static str,
    pub(crate) title: &'static str,
    /// The version from which on it can be followed.
    pub(crate) oldest: [u32; 3],
    /// The command line that says its version, and the one that fails, and says why, unless a login is stored.
    pub(crate) version: &'static [&'static str],
    pub(crate) login: &'static [&'static str],
    /// The key that empties the row for messages, which does nothing else, and how often it takes at most.
    pub(crate) clear: (&'static str, usize),
    /// What can be chosen for a thread.
    pub(crate) options: &'static [Setting],
    /// The kinds of question that it asks by a hook, so that they can be answered.
    pub(crate) asks: &'static [Kind],
}

/// Something that can be chosen for a thread, which is the user's own default if not given.
#[derive(Debug)]
pub(crate) struct Setting {
    pub(crate) name: &'static str,
    pub(crate) about: &'static str,
    /// What it may be; any one line if empty.
    pub(crate) values: &'static [&'static str],
}

impl About {
    pub(crate) fn needs(&self) -> String {
        let [major, minor, patch] = self.oldest;
        format!("{} {major}.{minor}.{patch} or later", self.title)
    }

    pub(crate) fn facts(&self) -> Value {
        let options = self.options.iter().map(|option| {
            let mut facts = json!({"name": option.name, "about": option.about});
            if !option.values.is_empty() {
                facts["values"] = json!(option.values);
            }
            facts
        });
        json!({
            "agent": self.name,
            "title": self.title,
            "needs": self.needs(),
            "options": options.collect::<Vec<_>>(),
            "asks": self.asks,
        })
    }

    /// The options that `given` chooses, each as `NAME=VALUE`, or why one cannot be.
    pub(crate) fn options(&self, given: &[&str]) -> Result<Options, String> {
        let mut options = Options::new();
        for one in given {
            let (name, value) = one.split_once('=').unwrap_or((one, ""));
            let Some(option) = self.options.iter().find(|option| option.name == name) else {
                let names: Vec<_> = self.options.iter().map(|option| option.name).collect();
                return Err(format!(
                    "{one:?} is no option of {}: it has {}, each given as NAME=VALUE",
                    self.title,
                    names.join(", ")
                ));
            };
            let any = option.values.is_empty() && !value.is_empty();
            if !any && !option.values.contains(&value) {
                let values = option.values.join(", ");
                return Err(format!("{name} cannot be {value:?}: {values}"));
            }
            options.insert(option.name, value.to_owned());
        }
        Ok(options)
    }
}

/// What was chosen for a thread, by name.
pub(crate) type Options = BTreeMap<&'static str, String>;

/// What an agent's window shows.
#[derive(Debug)]
pub(crate) enum Shown {
    /// It waits for a message.
    Ready,
    /// It works, or starts.
    Busy,
    /// It asks its user something.
    Asks,
    /// It asks something as it starts that it can go on without.
    Skips(Skip),
}

impl Shown {
    pub(crate) fn asks(&self) -> bool {
        matches!(self, Shown::Asks | Shown::Skips(_))
    }
}

/// How an agent goes on without an answer, with nothing saved.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Skip {
    pub(crate) keys: &'static str,
    /// What the reply to the start says of it: the name of a fact, and a sentence.
    pub(crate) fact: &'static str,
    pub(crate) why: &'static str,
}

/// What a hook said.
#[derive(Debug)]
pub(crate) struct Heard {
    /// The agent's id for the session it is of. One other than the thread's is that of a thread started beside it.
    pub(crate) session: String,
    /// The helper it is of, if it is of one in that session.
    pub(crate) helper: Option<String>,
    /// What the agent calls that helper's kind.
    pub(crate) kind: String,
    /// The turn's id.
    pub(crate) turn: String,
    pub(crate) event: Event,
}

#[derive(Debug)]
pub(crate) enum Event {
    /// It was given this, which begins a turn or comes into the running one.
    Prompt(String),
    /// The helper starts.
    Starts,
    /// A tool call begins.
    Step(Call),
    /// A tool call was answered.
    Stepped {
        id: String,
        tool: String,
        result: Value,
        did: Option<Did>,
    },
    /// It asks this, and its hook waits for the answer.
    Asks(Vec<Question>),
    /// The turn is over, with this answer, which for a helper is a report to whoever started it if it `reports`.
    Over { reply: String, reports: bool },
}

#[derive(Debug)]
pub(crate) struct Call {
    pub(crate) id: String,
    pub(crate) does: Does,
    /// What it does that to, if that is known: a command, a helper, a server and its tool.
    pub(crate) subject: String,
    /// The names of the files that it changes.
    pub(crate) files: Vec<String>,
    /// The agent's own name for it.
    pub(crate) tool: String,
    pub(crate) input: Value,
    /// The helper that it starts, if it is to start one.
    pub(crate) starts: Option<Start>,
}

/// What kind of thing a tool call does, whatever the agent calls it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Does {
    /// It runs a command.
    Command,
    /// It changes files.
    Change,
    /// It starts a helper, or has to do with one.
    Helper,
    /// It uses a tool of a server that the user added.
    Tool,
    Other,
}

/// What a tool call did to a helper.
#[derive(Debug)]
pub(crate) enum Did {
    Started(Start),
    /// It interrupted the one that its caller names so, by its id or its name.
    Interrupted(String),
}

/// What a call that starts a helper tells of it.
#[derive(Clone, Debug)]
pub(crate) struct Start {
    /// Its id, if the call's answer has that.
    pub(crate) helper: Option<String>,
    pub(crate) name: Option<String>,
    pub(crate) task: Option<String>,
    /// The call may still start one once the turn it is of is over.
    pub(crate) outlasts: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_option_is_one_that_the_agent_has() {
        let about = Codex.about();
        for given in ["effort=huge", "model=", "sandbox=none", "effort"] {
            assert!(about.options(&[given]).is_err(), "{given}");
        }
        let options = about.options(&["model=a=b", "effort=low"]).unwrap();
        assert_eq!(options["model"], "a=b");
        assert_eq!(options["effort"], "low");
    }
}
