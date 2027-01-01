//! What an agent is to the rest of the harness: a program that works in a terminal, and whose own hooks tell what it does.
//! Whatever holds for one such program only is in its adapter.

use std::collections::BTreeMap;
use std::fmt::Debug;
use std::path::Path;
use std::sync::LazyLock;
use std::time::Duration;

use serde::Serialize;
use serde_json::{Value, json};

use crate::claude::Claude;
use crate::codex::Codex;
use crate::questions::{Answer, Kind, Question};
use crate::terminal::Screen;
use crate::thread::Thread;

/// Every agent.
pub(crate) const AGENTS: [&dyn Agent; 2] = [&Codex, &Claude];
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
    /// the shell, which is held for up to `held` if it asks something. `file` is free for its settings.
    fn launch(
        &self,
        thread: &Thread,
        hook: &str,
        held: Duration,
        file: &Path,
    ) -> Result<Vec<String>, String>;

    /// What its window shows. Once a message is `typed` and not entered, that stands there too, whatever it looks like.
    fn screen(&self, screen: &Screen, typed: bool) -> Shown;

    /// What its window asks before it works, if that can be answered by choosing.
    fn first(&self, _screen: &Screen) -> Option<First> {
        None
    }

    /// What to paste so that Enter sends `text` as a message, or why it cannot be sent.
    fn entry(&self, text: &str) -> Result<String, String>;

    /// What stands in the row of its window where a message is typed. There is always something, unless that row is not there.
    fn row<'a>(&self, screen: &'a Screen) -> &'a str;

    /// The effort that its window says it runs with, if it does.
    fn effort(&self, screen: &Screen) -> Option<String>;

    /// The models that the program names in `words`, its answer to `About::models`, or why there are none.
    fn models(&self, words: &str) -> Result<Vec<Model>, String>;

    /// What its window says of why its last turn ended without an answer.
    fn error(&self, _screen: &Screen) -> Option<Failed> {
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
    /// The command line that lists the models there are, what that is asked on its input, and what being on the list means.
    pub(crate) models: &'static [&'static str],
    pub(crate) asked: &'static str,
    pub(crate) listed: &'static str,
    /// The key that empties the row for messages, which does nothing else, and how often it takes at most.
    pub(crate) clear: (&'static str, usize),
    /// What can be chosen for a thread: `model`, `effort` and others.
    pub(crate) options: &'static [Setting],
    /// The kinds of question that it asks by a hook, so that they can be answered.
    pub(crate) asks: &'static [Kind],
}

/// Something that can be chosen for a thread, which is the user's own default if not given.
#[derive(Debug)]
pub(crate) struct Setting {
    pub(crate) name: &'static str,
    pub(crate) about: &'static str,
}

/// A model that an agent can run with, as its program has it.
#[derive(Debug, Serialize)]
pub(crate) struct Model {
    /// What to give as the option.
    #[serde(rename = "model")]
    pub(crate) name: String,
    pub(crate) about: String,
    /// The efforts it takes, and the one it has if none is chosen anywhere.
    pub(crate) efforts: Vec<String>,
    pub(crate) effort: Option<String>,
}

impl About {
    pub(crate) fn needs(&self) -> String {
        let [major, minor, patch] = self.oldest;
        format!("{} {major}.{minor}.{patch} or later", self.title)
    }

    pub(crate) fn facts(&self) -> Value {
        let options = self.options.iter();
        let options = options.map(|option| json!({"name": option.name, "about": option.about}));
        json!({
            "agent": self.name,
            "title": self.title,
            "needs": self.needs(),
            "options": options.collect::<Vec<_>>(),
            "asks": self.asks,
        })
    }

    /// `options` with those that `given` chooses, each as `NAME=VALUE`, and without those of no value; or why one cannot be.
    pub(crate) fn options(&self, mut options: Options, given: &[&str]) -> Result<Options, String> {
        for one in given {
            let (name, value) = one.split_once('=').unwrap_or(("", ""));
            let Some(option) = self.options.iter().find(|option| option.name == name) else {
                let names: Vec<_> = self.options.iter().map(|option| option.name).collect();
                return Err(format!(
                    "{one:?} is no option of {}: it has {}, each given as NAME=VALUE",
                    self.title,
                    names.join(", ")
                ));
            };
            if value.is_empty() {
                options.remove(option.name);
            } else {
                options.insert(option.name, value.to_owned());
            }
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
    /// It neither works nor has a row for messages, and what it shows is not known: a question, mostly.
    Unknown,
    /// It asks something as it starts that it can go on without.
    Skips(Skip),
}

impl Shown {
    pub(crate) fn asks(&self) -> bool {
        matches!(self, Shown::Asks | Shown::Unknown | Shown::Skips(_))
    }
}

/// What an agent asks once before it works, in its own words.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct First {
    /// As the window has it, whatever is hidden in it. Its choices stand below each other as they do here.
    pub(crate) asks: Question,
    /// The one of them that its mark stands at, which Enter would take.
    pub(crate) at: usize,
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
    /// No hook tells when one of that kind starts or ends.
    pub(crate) silent: bool,
    /// The turn's id.
    pub(crate) turn: String,
    /// The model and the effort it runs with, if it says them.
    pub(crate) model: Option<String>,
    pub(crate) effort: Option<String>,
    pub(crate) event: Event,
}

/// `text` from the first character on that is seen: an agent may drop others before it looks at how a message begins.
pub(crate) fn visible(text: &str) -> &str {
    text.trim_start_matches(|c: char| c.is_whitespace() || unseen(c))
}

/// Whether `c` is none that stands where it is written: a control character, one that ends a line, or one that Unicode has
/// ignored where text is shown (`Default_Ignorable_Code_Point`), some of which turn the order of the others.
pub(crate) fn unseen(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{ad}' | '\u{34f}' | '\u{61c}' | '\u{115f}'..='\u{1160}' | '\u{17b4}'..='\u{17b5}'
                | '\u{180b}'..='\u{180f}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}'
                | '\u{2060}'..='\u{206f}' | '\u{3164}' | '\u{fe00}'..='\u{fe0f}' | '\u{feff}' | '\u{ffa0}'
                | '\u{fff0}'..='\u{fff8}' | '\u{1bca0}'..='\u{1bca3}' | '\u{1d173}'..='\u{1d17a}'
                | '\u{e0000}'..='\u{e0fff}'
        )
}

#[derive(Debug)]
pub(crate) enum Event {
    /// It was given this, which begins a turn or comes into the running one.
    Prompt(String),
    /// The same, but it gave itself that, as when a helper reports: `why`, in its own words, if it says.
    Woken { prompt: String, why: String },
    /// The helper starts.
    Starts,
    /// A tool call begins.
    Step(Call),
    /// A tool call was answered.
    Stepped(Done),
    /// It asks this, and its hook waits for the answer.
    Asks(Vec<Question>),
    /// The turn is over, with this answer, which for a helper is a report to whoever started it if it `reports`.
    Over {
        reply: String,
        reports: bool,
        /// All that it left at work under the thread, if it says that.
        left: Option<Vec<Left>>,
    },
    /// The turn is over without an answer.
    Failed(Failed),
    /// Its user interrupted it in its window.
    Interrupted,
}

/// Why a turn has no answer.
#[derive(Debug)]
pub(crate) struct Failed {
    /// In the agent's words.
    pub(crate) why: String,
    /// If that is a usage limit: the words that begin with when it is over, or none.
    pub(crate) limit: Option<String>,
}

/// What goes on once a turn is over: a helper, or a command, a schedule or the like, which may wake its agent.
#[derive(Clone, Debug, Serialize)]
pub(crate) struct Left {
    pub(crate) id: String,
    /// The agent's own word for what it is.
    pub(crate) kind: String,
    pub(crate) what: String,
}

/// What came of a tool call, or that it `failed` with that, and what it `did` to a helper.
#[derive(Debug)]
pub(crate) struct Done {
    pub(crate) id: String,
    pub(crate) does: Does,
    pub(crate) tool: String,
    pub(crate) result: Value,
    /// What else came of it, if the result is only its text.
    pub(crate) more: Option<String>,
    pub(crate) failed: bool,
    pub(crate) did: Option<Did>,
    /// What it began that goes on by itself.
    pub(crate) left: Option<Left>,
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
    /// What else it is given, if the input is only its text.
    pub(crate) more: Option<String>,
    /// The helper that it starts, if it is to start one.
    pub(crate) starts: Option<Start>,
}

/// What kind of thing a tool call does, whatever the agent calls it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "does", rename_all = "lowercase")]
pub(crate) enum Does {
    /// It runs a command.
    Command,
    /// It changes files.
    Change,
    /// It starts a helper, or has to do with one, and how if that is known.
    Helper {
        #[serde(skip_serializing_if = "Option::is_none")]
        with_helper: Option<WithHelper>,
    },
    /// It reads a file or a page.
    Read,
    /// It looks for something in files or on the web.
    Search,
    /// It uses a tool of a server that the user added.
    Tool,
    Other,
}

/// What a tool call does with a helper.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum WithHelper {
    Start,
    /// It says something to one that there is.
    Tell,
    Wait,
    Stop,
    /// It looks which there are.
    Look,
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
    /// The helper's own answer, if that of the call is it: its turn is over then.
    pub(crate) over: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_option_is_one_that_the_agent_has() {
        let about = Codex.about();
        for given in ["sandbox=none", "effort", "=low"] {
            assert!(about.options(Options::new(), &[given]).is_err(), "{given}");
        }
        let options = about.options(Options::new(), &["model=a=b", "effort=low"]);
        let options = options.unwrap();
        assert_eq!(options["model"], "a=b");
        assert_eq!(options["effort"], "low");
        let options = about.options(options, &["effort="]).unwrap();
        assert_eq!(options.into_keys().collect::<Vec<_>>(), ["model"]);
    }
}
