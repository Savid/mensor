//! What an agent asks its user once before it works, as whether a folder is trusted: shown to a person, and answered only
//! with the choice that they made. Nothing here answers by itself.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use harness_kit::caller;
use serde_json::{Value, json};

use crate::agent::{Agent, First, Shown};
use crate::questions;
use crate::terminal::{Screen, Terminal};
use crate::{GONE, LOOK, START};

/// How long its mark may take to move by one.
const MOVE: Duration = Duration::from_secs(2);
const UP: &str = "\\e[A";
const DOWN: &str = "\\e[B";

/// An agent that was started for what it asks first, and waits.
#[derive(Debug)]
pub(crate) struct Setup {
    agent: &'static dyn Agent,
    folder: PathBuf,
    terminal: Terminal,
    /// That terminal's number.
    number: usize,
    /// How many things were asked there, with this one.
    count: usize,
    id: String,
    asks: First,
}

/// What became of an agent that was started for that.
pub(crate) enum Next {
    /// It asks this.
    Asks(Box<Setup>),
    /// It asks nothing more, and would work. It is ended.
    Works,
    /// It ended by itself after a choice, as after a no, and showed this.
    Ended(String),
    /// Neither is known, for this reason, which says what is known of a choice. It is ended.
    Failed(String),
}

/// A choice that Enter was pressed on.
struct Chosen {
    label: String,
    /// What was asked.
    asked: First,
    /// How many things were, with that one.
    count: usize,
    /// Why it is not known whether the key arrived, if so.
    unsure: Option<String>,
}

impl Setup {
    /// Starts `agent` with `argv` in `folder`, as a thread of it would be, and has what it asks.
    pub(crate) fn start(
        agent: &'static dyn Agent,
        (terminal, number): (Terminal, usize),
        folder: &Path,
        argv: &[String],
    ) -> Next {
        if let Err(why) = terminal.start(folder, argv) {
            return failed(&terminal, why);
        }
        next(agent, (terminal, number), folder.to_owned(), None)
    }

    pub(crate) fn is(&self, id: &str) -> bool {
        self.id == id
    }

    /// Whether `label` is one of the choices, as written.
    pub(crate) fn has(&self, label: &str) -> bool {
        self.place(label).is_some()
    }

    fn place(&self, label: &str) -> Option<usize> {
        let mut choices = self.asks.asks.choices.iter();
        choices.position(|choice| questions::plain(&choice.label) == label)
    }

    pub(crate) fn end(&self) -> Result<(), String> {
        self.terminal.end()
    }

    /// For a person to read: what would be hidden there is written out.
    pub(crate) fn facts(&self) -> Value {
        let mut asks = self.asks.asks.clone();
        asks.text = questions::plain(&asks.text);
        for choice in &mut asks.choices {
            choice.label = questions::plain(&choice.label);
        }
        let folder = questions::plain(&self.folder.to_string_lossy());
        json!({"agent": self.agent.about().name, "folder": folder, "question": self.id, "asks": [asks]})
    }

    /// Chooses the choice `label`, once its mark is seen to stand there, and has what comes next.
    pub(crate) fn answer(self, label: &str) -> Next {
        match self.choose(label) {
            Ok(unsure) => {
                let chosen = Chosen {
                    label: label.to_owned(),
                    asked: self.asks,
                    count: self.count,
                    unsure,
                };
                let terminal = (self.terminal, self.number);
                next(self.agent, terminal, self.folder, Some(&chosen))
            }
            Err(why) => failed(&self.terminal, format!("nothing was chosen: {why}")),
        }
    }

    /// Presses Enter on `label`: why it is not known whether that arrived, if so. An error is from before that.
    fn choose(&self, label: &str) -> Result<Option<String>, String> {
        let wanted = self.place(label).ok_or("there is no such choice")?;
        // Once for each choice there is, at most.
        for _ in 0..=self.asks.asks.choices.len() {
            let at = self.mark()?;
            if at == wanted {
                return Ok(self.terminal.press("\\r").err());
            }
            self.terminal.press(if at < wanted { DOWN } else { UP })?;
            let until = Instant::now() + MOVE;
            while self.mark()? == at {
                if Instant::now() >= until || caller::wait(LOOK) {
                    return Err("its mark does not move".to_owned());
                }
            }
        }
        Err("its mark did not get there".to_owned())
    }

    /// Where its mark stands, if it runs and still asks the same. What it asked stays in the window once it ended.
    fn mark(&self) -> Result<usize, String> {
        let screen = self.terminal.look()?;
        if !screen.running {
            return Err(format!("it ended. It showed:\n{}", shows(&screen)));
        }
        let now = self.agent.first(&screen);
        now.filter(|now| now.asks == self.asks.asks)
            .map(|now| now.at)
            .ok_or_else(|| format!("it asks that no longer. It shows:\n{}", shows(&screen)))
    }
}

/// Waits until the `agent` in `terminal` asks something, but for what was `chosen`, or waits for a message. Whatever fails
/// then, what is known of the choice is said first.
fn next(
    agent: &'static dyn Agent,
    terminal: (Terminal, usize),
    folder: PathBuf,
    chosen: Option<&Chosen>,
) -> Next {
    let mut taken = false;
    match (wait(agent, terminal, folder, chosen, &mut taken), chosen) {
        (Next::Failed(why), Some(Chosen { label, .. })) if taken => {
            Next::Failed(format!("\"{label}\" was chosen. After that: {why}"))
        }
        (Next::Failed(why), Some(Chosen { label, unsure, .. })) => {
            let unsure = unsure
                .as_ref()
                .map_or_else(String::new, |why| format!(" ({why})"));
            Next::Failed(format!(
                "Enter was pressed on \"{label}\"{unsure}, but whether that was taken is not known. After that: {why}"
            ))
        }
        (next, _) => next,
    }
}

/// `taken` is whether it asked something else than what was `chosen`, or nothing, when last seen.
fn wait(
    agent: &'static dyn Agent,
    (terminal, number): (Terminal, usize),
    folder: PathBuf,
    chosen: Option<&Chosen>,
    taken: &mut bool,
) -> Next {
    let until = Instant::now() + START;
    loop {
        let look = terminal.look();
        let mut why = None;
        if let Ok(screen) = &look {
            let asks = agent.first(screen);
            let same = |chosen: &Chosen| {
                asks.as_ref()
                    .is_some_and(|one| one.asks == chosen.asked.asks)
            };
            let still = chosen.is_some_and(same);
            // One that ended may leave in the window what it asked. It took the choice only if the key arrived.
            let arrived = chosen.is_some_and(|chosen| chosen.unsure.is_none());
            *taken = !still || (!screen.running && arrived);
            match (agent.screen(screen, false), asks) {
                _ if !screen.running => match chosen {
                    Some(_) if *taken => return ended(&terminal, Next::Ended(shows(screen))),
                    _ => why = Some("it ended".to_owned()),
                },
                (Shown::Ready | Shown::Skips(_), _) => return ended(&terminal, Next::Works),
                // It may not have taken the choice yet.
                (Shown::Asks, _) if still => {}
                (Shown::Asks, Some(asks)) => {
                    let count = chosen.map_or(1, |chosen| chosen.count + 1);
                    return Next::Asks(Box::new(Setup {
                        agent,
                        folder,
                        terminal,
                        number,
                        count,
                        id: questions::id(number, count),
                        asks,
                    }));
                }
                (Shown::Asks, None) => {
                    why = Some("it asks something that this harness does not know".to_owned());
                }
                (Shown::Busy | Shown::Unknown, _) => {}
            }
        }
        let why = match why {
            Some(why) => why,
            None if Instant::now() >= until => match &look {
                Ok(_) => "it did not get ready".to_owned(),
                Err(why) => why.clone(),
            },
            None if caller::wait(LOOK) => GONE.to_owned(),
            None => continue,
        };
        let shows = look.as_ref().map_or_else(|_| "nothing".to_owned(), shows);
        return failed(&terminal, format!("{why}. It shows:\n{shows}"));
    }
}

/// The end of what `screen` shows, for a person to read.
fn shows(screen: &Screen) -> String {
    questions::plain(screen.end())
}

fn failed(terminal: &Terminal, why: String) -> Next {
    ended(terminal, Next::Failed(why))
}

/// Ends what runs in `terminal`: `next`, unless that cannot be.
fn ended(terminal: &Terminal, next: Next) -> Next {
    match (terminal.end(), next) {
        (Ok(()), next) => next,
        (Err(still), Next::Failed(why)) => {
            Next::Failed(format!("{why}\nAnd it could not be ended: {still}"))
        }
        (Err(still), Next::Ended(_)) => {
            Next::Failed(format!("it ended, but not all that it started: {still}"))
        }
        (Err(still), _) => Next::Failed(format!("it would work, but could not be ended: {still}")),
    }
}
