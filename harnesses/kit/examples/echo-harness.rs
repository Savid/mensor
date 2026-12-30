//! The smallest harness: it remembers what it was told to say and says it back. It shows the shape a harness takes
//! on the kit, and the kit's tests run the conformance check against it. Its startup policy names words it never says.

#![forbid(unsafe_code)]

use std::os::unix::process::CommandExt as _;
use std::path::Path;
use std::time::Duration;

use harness_kit::{
    ACTION_MAX_MS, Args, Field, Harness, Known, Reason, Reply, Sessions, Spec, Trace, caller,
};
use serde::Serialize;

struct Echo {
    said: Known<String>,
    count: u64,
    deny: Vec<String>,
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
    const STOPS: &'static str = "End the session: what was said is forgotten.";

    // For the kit's tests only, which make it.
    const SCRATCH: &'static [&'static str] = &["scratch"];

    fn commands() -> Vec<Spec> {
        let mut commands = vec![
            Spec::new("look", "Show what was said last."),
            Spec::new("say", "Say a line, up to `times` times.")
                .field(Field::line("text", "What to say.", 1, 200).required())
                .field(Field::int("times", "How many times, 1 to 5.", 1, 5))
                .operand("text"),
            Spec::new("wait", "Say nothing for `ms`.")
                .field(Field::int("ms", "How long, in ms.", 0, ACTION_MAX_MS).required()),
        ];
        // For the kit's tests only: a command that never returns, so `stop` has a wedged daemon to kill, after it has
        // run the variable's value as a script.
        if std::env::var_os("ECHO_HARNESS_HANG").is_some() {
            commands.push(Spec::new("hang", "Never return (tests only)."));
        }
        commands
    }

    fn policy_spec() -> Spec {
        Spec::new("policy", "What is never said.").field(Field::texts(
            "deny",
            "Words never said.",
            16,
            (1, 32),
        ))
    }

    // Each daemon keeps its own lines; two sessions never touch each other.
    fn sessions(_: &Args) -> Result<Sessions, String> {
        Ok(Sessions::Independent)
    }

    fn open(_: &Path, policy: &Args) -> Result<Echo, String> {
        // For the kit's tests only: a daemon that cannot open its environment.
        if std::env::var_os("ECHO_HARNESS_FAIL_OPEN").is_some() {
            return Err("told not to open".to_owned());
        }
        // In the log: standard output is not the client's.
        println!("open");
        Ok(Echo {
            said: Known::Unknown,
            count: 0,
            deny: policy
                .texts("deny")
                .into_iter()
                .map(str::to_owned)
                .collect(),
        })
    }

    fn handle(&mut self, command: &str, args: &Args) -> Reply {
        let mut trace = Trace::new();
        self.said = std::mem::take(&mut self.said).aged();
        match command {
            "look" => self.reply(Reason::Done, "", trace),
            "hang" => {
                // Its standard input ends with the daemon.
                let _script = std::process::Command::new("sh")
                    .arg("-c")
                    .arg(std::env::var_os("ECHO_HARNESS_HANG").unwrap_or_default())
                    .stdin(std::process::Stdio::piped())
                    .process_group(0)
                    .spawn();
                loop {
                    std::thread::sleep(Duration::from_hours(1));
                }
            }
            "wait" => {
                let most = Duration::from_millis(args.int("ms").unwrap_or_default());
                // Nobody waits any more, or a `stop` does: the session is not held for the rest of it.
                if caller::wait(most) {
                    let why = if caller::gone() {
                        "the caller has gone"
                    } else {
                        "a stop waits"
                    };
                    return self.reply(Reason::Changed, why, trace);
                }
                self.reply(Reason::Done, "", trace)
            }
            "say" => {
                let text = args.text("text").unwrap_or_default().to_owned();
                let barred = text
                    .split_whitespace()
                    .find(|w| self.deny.iter().any(|d| d == w));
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
