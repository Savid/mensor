//! What an agent is to the rest of the harness: a program that works in a terminal, and whose own hooks tell what it does.
//! Whatever holds for one such program only is in its adapter.

use std::fmt::Debug;

use serde_json::Value;

use crate::terminal::Screen;
use crate::thread::Thread;

/// An adapter: how one program is started, read, typed to and heard.
pub(crate) trait Agent: Debug + Sync {
    fn about(&self) -> &'static About;

    /// The command line that begins `thread`, or goes on with it if it has an id. At its hooks it runs `hook`, a line for
    /// the shell.
    fn launch(&self, thread: &Thread, hook: &str) -> Vec<String>;

    /// What its window shows. Once a message is `typed` and not entered, that stands there too, whatever it looks like.
    fn screen(&self, screen: &Screen, typed: bool) -> Shown;

    /// What to paste so that Enter sends `text` as a message, or why it cannot be sent.
    fn entry(&self, text: &str) -> Result<String, String>;

    /// The row of its window where a message is typed.
    fn row<'a>(&self, screen: &'a Screen) -> &'a str;

    /// What a hook said; nothing if that does not matter.
    fn hear(&self, said: Value) -> Option<Heard>;

    /// The whole name of the helper that the one named `caller`, or else the thread, calls `target` for short.
    fn helper_name(&self, caller: Option<&str>, target: &str) -> String;
}

#[derive(Debug)]
pub(crate) struct About {
    pub(crate) name: &'static str,
    /// The program, and from which version on it can be followed.
    pub(crate) needs: &'static str,
    /// The key that empties the row for messages, which does nothing else, and how often it takes at most.
    pub(crate) clear: (&'static str, usize),
}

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
    /// A tool call begins. It may be one that starts a helper.
    Step {
        id: String,
        tool: String,
        input: Value,
        starts: Option<Start>,
    },
    /// A tool call was answered.
    Stepped {
        id: String,
        tool: String,
        result: Value,
        did: Option<Did>,
    },
    /// The turn is over, with this answer, which for a helper is a report to whoever started it if it `reports`.
    Over { reply: String, reports: bool },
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
