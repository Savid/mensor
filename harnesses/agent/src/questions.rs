//! What a thread or a helper under it asks. The hook that told of it is held until there is an answer, which it hands over.

use std::collections::BTreeMap;
use std::hash::{BuildHasher as _, RandomState};
use std::io::{Read as _, Write as _};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use serde::Serialize;
use serde_json::{Value, json};

use crate::agent::unseen;

/// How long handing over an answer may take.
const HAND: Duration = Duration::from_secs(1);
/// In the id of each that is asked here, by chance: an answer to one of an earlier daemon's reaches no other.
static HERE: LazyLock<String> =
    LazyLock::new(|| format!("{:08x}", RandomState::new().hash_one(0) >> 32));

/// The id of the question `n` of those asked in the terminal `number`.
pub(crate) fn id(number: usize, n: usize) -> String {
    format!("q{}.{number}.{n}", *HERE)
}

/// One thing that is asked. Each may be answered in words of one's own.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Question {
    pub(crate) kind: Kind,
    pub(crate) text: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) choices: Vec<Choice>,
    /// Several of them may be chosen.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(crate) many: bool,
    /// The middle of its text is left out.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(crate) cut: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Kind {
    /// It has answers to choose from.
    Choice,
    Text,
    /// Whether a plan may be carried out.
    Plan,
    /// Whether one thing may be done, which the agent does not do unasked.
    Permission,
}

/// The choices of what can only be allowed or not.
const YES: &str = "Yes";
const NO: &str = "No";

/// `text` with each character written out that could hide some of it where it is shown.
pub(crate) fn plain(text: &str) -> String {
    let mut shown = String::with_capacity(text.len());
    for c in text.chars() {
        if c != '\n' && unseen(c) {
            shown.extend(c.escape_unicode());
        } else {
            shown.push(c);
        }
    }
    shown
}

/// Whether something of that `kind` may be done, as `text` asks. `allowed` takes the answer.
pub(crate) fn may(kind: Kind, text: &str) -> Question {
    let choice = |label: &str, about: &str| Choice {
        label: label.to_owned(),
        about: about.to_owned(),
    };
    Question {
        kind,
        text: plain(text),
        choices: vec![
            choice(YES, "only this word allows it"),
            choice(NO, "as do any other words, which it is told"),
        ],
        many: false,
        cut: false,
    }
}

/// Whether `answer` allows what `may` asks, or why not. Nothing but the one word does, whatever the agent.
pub(crate) fn allowed(answer: &Answer) -> Result<(), String> {
    match answer {
        Ok(answers) if *answers == [YES] => Ok(()),
        Ok(answers) if *answers == [NO] => Err("this was not allowed".to_owned()),
        Ok(answers) => {
            let words = answers.join(" ");
            Err(format!("this was not allowed, with these words: {words}"))
        }
        Err(why) => Err(format!("nobody answered, so this is not done: {why}")),
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Choice {
    pub(crate) label: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(crate) about: String,
}

/// An answer to each thing that was asked, or why there is none.
pub(crate) type Answer = Result<Vec<String>, String>;

/// What was asked at once, and waits.
#[derive(Debug)]
pub(crate) struct Open {
    pub(crate) id: String,
    /// The helper that asks, if it is not the thread.
    pub(crate) helper: Option<String>,
    pub(crate) questions: Vec<Question>,
    until: Instant,
    /// The same in Unix time.
    until_ms: u128,
    hook: Arc<UnixStream>,
}

impl Open {
    pub(crate) fn facts(&self) -> Value {
        let mut facts =
            json!({"question": self.id, "until_ms": self.until_ms, "asks": self.questions});
        if let Some(helper) = &self.helper {
            facts["helper"] = json!(helper);
        }
        facts
    }

    /// Whether the hook has gone, and with it whoever asked.
    fn gone(&self) -> bool {
        let mut fds = [PollFd::new(&self.hook, PollFlags::IN)];
        let news = poll(&mut fds, Some(&Timespec::default())).is_ok_and(|news| news > 0);
        news && !matches!((&*self.hook).read(&mut [0; 64]), Ok(1..))
    }

    /// Gives the hook the answer: whether it took it.
    fn hand(&self, answer: &Answer) -> bool {
        let _ = self.hook.set_write_timeout(Some(HAND));
        let handed = (&*self.hook).write_all(json!(answer).to_string().as_bytes());
        // Whoever waits for news of it holds it too.
        let _ = self.hook.shutdown(Shutdown::Both);
        handed.is_ok()
    }
}

/// What one thread and its helpers ask.
#[derive(Debug)]
pub(crate) struct Questions {
    /// Those that wait, as they came.
    pub(crate) open: Vec<Open>,
    /// What became of the others.
    past: BTreeMap<String, String>,
    /// How long one waits at most.
    most: Duration,
}

impl Questions {
    pub(crate) fn new(most: Duration) -> Questions {
        Questions {
            open: Vec::new(),
            past: BTreeMap::new(),
            most,
        }
    }

    /// Adds one that `hook` waits for, asked in the terminal `number`.
    pub(crate) fn add(
        &mut self,
        number: usize,
        helper: Option<&str>,
        questions: Vec<Question>,
        hook: UnixStream,
        now: Instant,
    ) -> &Open {
        let clock = SystemTime::now().duration_since(UNIX_EPOCH);
        let at = self.open.len();
        self.open.push(Open {
            id: id(number, self.past.len() + at + 1),
            helper: helper.map(str::to_owned),
            questions,
            until: now + self.most,
            until_ms: (clock.unwrap_or_default() + self.most).as_millis(),
            hook: Arc::new(hook),
        });
        &self.open[at]
    }

    /// Whether `id` was asked here.
    pub(crate) fn has(&self, id: &str) -> bool {
        self.past.contains_key(id) || self.open.iter().any(|one| one.id == id)
    }

    /// Answers `id`, or says why that cannot be.
    pub(crate) fn answer(&mut self, id: &str, answer: &Answer) -> Result<Open, String> {
        let Some(at) = self.open.iter().position(|one| one.id == id) else {
            let past = self
                .past
                .get(id)
                .map_or("there is no such question", |why| why);
            return Err(past.to_owned());
        };
        let asked = self.open[at].questions.len();
        if let Ok(answers) = answer
            && answers.len() != asked
        {
            return Err(format!(
                "it asks {asked} things, and {} answers were given: one for each, in order",
                answers.len()
            ));
        }
        let hides = |one: &Question| one.cut && matches!(one.kind, Kind::Plan | Kind::Permission);
        if self.open[at].questions.iter().any(hides) && allowed(answer).is_ok() {
            return Err("it is too long to be shown whole, so it cannot be allowed here: say no, or in other words what to do instead".to_owned());
        }
        let one = self.open.remove(at);
        let handed = one.hand(answer);
        let past = if handed {
            "it was answered already"
        } else {
            "it is not asked any more"
        };
        self.past.insert(id.to_owned(), past.to_owned());
        handed.then_some(one).ok_or_else(|| past.to_owned())
    }

    /// Closes those that `which` picks with no answer, and says `why`. Their hooks wait on until they are dropped.
    pub(crate) fn close(&mut self, which: impl Fn(&Open) -> bool, why: &str) -> Vec<Open> {
        let closed: Vec<_> = self.open.extract_if(.., |one| which(one)).collect();
        for one in &closed {
            self.past.insert(one.id.clone(), why.to_owned());
        }
        closed
    }

    /// Closes those whose time is up `now`, and those that nobody asks any more: each with why.
    pub(crate) fn lapse(&mut self, now: Instant) -> Vec<(Open, String)> {
        let late = format!("nobody answered it within {} s", self.most.as_secs());
        let gone = "it is not asked any more";
        let late_ones = self.close(|one| now >= one.until, &late);
        for one in &late_ones {
            one.hand(&Err(late.clone()));
        }
        let gone_ones = self.close(Open::gone, gone);
        let late_ones = late_ones.into_iter().map(|one| (one, late.clone()));
        let gone_ones = gone_ones.into_iter().map(|one| (one, gone.to_owned()));
        late_ones.chain(gone_ones).collect()
    }

    /// The hooks that wait, and until when.
    pub(crate) fn held(&self) -> impl Iterator<Item = (Arc<UnixStream>, Instant)> {
        (self.open.iter()).map(|one| (Arc::clone(&one.hook), one.until))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_but_the_one_word_allows_anything() {
        let said = |words: &[&str]| Ok(words.iter().map(|&word| word.to_owned()).collect());
        assert_eq!(allowed(&said(&["Yes"])), Ok(()));
        for no in [
            &[][..],
            &[""],
            &["yes"],
            &["Yes "],
            &["Yes", "Yes"],
            &["No"],
        ] {
            assert!(allowed(&said(no)).is_err(), "{no:?}");
        }
        assert!(allowed(&Err("Yes".to_owned())).is_err());
    }

    #[test]
    fn what_is_to_be_allowed_hides_nothing() {
        let asked = "rm -rf /data #\r\x1b[2Kls\u{202e}\u{200b}\u{2028}\n\t\u{3000}ü";
        let shown = r"rm -rf /data #\u{d}\u{1b}[2Kls\u{202e}\u{200b}\u{2028}".to_owned()
            + "\n\\u{9}\u{3000}ü";
        assert_eq!(may(Kind::Permission, asked).text, shown);
    }
}
