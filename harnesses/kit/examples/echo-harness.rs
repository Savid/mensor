//! The smallest harness: it remembers what it was told to say and says it back. It shows the shape a harness takes
//! on the kit, and the kit's tests run the conformance check against it. Its startup policy bounds what it says: the
//! only words allowed, words denied, and the most times a line repeats; a `say` can only tighten each.

#![forbid(unsafe_code)]

use std::path::Path;

use harness_kit::{Args, Field, Harness, Known, Narrow, Reason, Reply, Sessions, Spec, Trace};
use serde::Serialize;

struct Echo {
    said: Known<String>,
    count: u64,
}

#[derive(Serialize)]
struct Facts<'a> {
    said: &'a Known<String>,
    count: u64,
}

impl Echo {
    fn reply(&self, reason: Reason, detail: &str, trace: Trace) -> Reply {
        let view = self.said.value().cloned().unwrap_or_default();
        Reply::new(reason, detail)
            .view(view)
            .facts(&Facts {
                said: &self.said,
                count: self.count,
            })
            .trace(trace)
    }
}

impl Harness for Echo {
    const NAME: &'static str = "echo-harness";
    const VERSION: &'static str = env!("CARGO_PKG_VERSION");
    const ABOUT: &'static str = "Says back what it is told.";

    fn commands() -> Vec<Spec> {
        let mut commands = vec![
            Spec::new("look", "Show what was said last."),
            Spec::new("say", "Say a line, up to `times` times.")
                .field(Field::line("text", "What to say.", 1, 200).required())
                .field(Field::int("times", "How many times, 1 to 5.", 1, 5))
                .field(Field::texts("allow", "The only words to say.", 16, (1, 32)))
                .field(Field::texts("deny", "Words never to say.", 16, (1, 32)))
                .operand("text"),
        ];
        // For the kit's tests only: a command that never returns, so `stop` has a wedged daemon to kill.
        if std::env::var_os("ECHO_HARNESS_HANG").is_some() {
            commands.push(Spec::new("hang", "Never return (tests only)."));
        }
        commands
    }

    fn policy_spec() -> Spec {
        Spec::new("policy", "What may be said.")
            .field(
                Field::texts(
                    "allow",
                    "The only words said; a say's narrows it.",
                    16,
                    (1, 32),
                )
                .narrows(Narrow::Within),
            )
            .field(
                Field::texts("deny", "Words never said; a say's adds to it.", 16, (1, 32))
                    .narrows(Narrow::Adds),
            )
            .field(
                Field::int("times", "The most times a line repeats.", 1, 5).narrows(Narrow::AtMost),
            )
    }

    // Each daemon keeps its own lines; two sessions never touch each other.
    fn sessions(_: &Args) -> Sessions {
        Sessions::Independent
    }

    fn open(_: &Path, _: &Args) -> Result<Echo, String> {
        Ok(Echo {
            said: Known::Unknown,
            count: 0,
        })
    }

    fn handle(&mut self, command: &str, args: &Args) -> Reply {
        let mut trace = Trace::new();
        self.said = std::mem::take(&mut self.said).aged();
        match command {
            "look" => self.reply(Reason::Done, "", trace),
            "hang" => loop {
                std::thread::sleep(std::time::Duration::from_secs(3600));
            },
            "say" => {
                let text = args.text("text").unwrap_or_default().to_owned();
                let (allow, deny) = (args.texts("allow"), args.texts("deny"));
                let barred = text
                    .split_whitespace()
                    .find(|w| deny.contains(w) || (args.has("allow") && !allow.contains(w)));
                if let Some(word) = barred {
                    return Reply::refused(format!("{word:?} may not be said"));
                }
                for _ in 0..args.int("times").unwrap_or(1) {
                    trace.push("said", &text);
                    self.count += 1;
                }
                self.said = Known::Seen {
                    value: text,
                    at: self.count,
                };
                self.reply(Reason::Done, "", trace)
            }
            other => Reply::refused(format!("no command {other:?}")),
        }
    }

    fn stop(&mut self) -> Reply {
        Reply::new(Reason::Done, "stopped")
    }
}

fn main() {
    std::process::exit(harness_kit::cli::main::<Echo>());
}
