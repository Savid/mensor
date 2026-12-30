//! The harness contract (`HARNESS.md`) and what every harness shares: the daemon and its client, the request check
//! and schema, the reply envelope, the bounded loop, `Known`, goldens and the conformance check.
//!
//! A harness implements [`Harness`] and calls [`cli::main`] from its `main`.

#![forbid(unsafe_code)]

pub mod bounded;
pub mod caller;
pub mod cli;
pub mod conformance;
pub mod curl;
pub mod daemon;
pub mod golden;
mod keeper;
pub mod known;
pub mod policy;
pub mod reply;
pub mod session;
pub mod spec;
mod system;

use std::path::Path;

use serde_json::{Value, json};

pub use bounded::{Bounds, Env, Outcome, Verdict};
pub use known::Known;
pub use reply::{Event, Media, Reason, Reply, Trace};
pub use spec::{Args, Field, Kind, Spec};

/// Longest any action may run, in milliseconds. A harness's own time bounds stay within it, so the client's wait
/// for a reply covers every command.
pub const ACTION_MAX_MS: u64 = 600_000;

/// One harness: its commands and what it does for each.
pub trait Harness: Sized {
    /// The program's name, such as `tty-harness`. The default session directory is `.<NAME>`.
    const NAME: &'static str;
    /// The program's version, reported by `schema`.
    const VERSION: &'static str;
    /// One sentence on what the harness drives.
    const ABOUT: &'static str;
    /// What `stop` ends and what it leaves, as its description: a caller must be able to tell before it asks.
    const STOPS: &'static str;
    /// Whether what the session started, such as an application opened for a person, runs on after a `stop` the daemon
    /// answered. Otherwise everything ends with the daemon; when the daemon is killed, everything does in any case.
    const LEAVES: bool = false;
    /// Folders in the session directory that end with the session, such as a browser's temporary profile. The harness
    /// makes them; the kit removes them once all it started has ended, though the daemon was killed, and before a start.
    const SCRATCH: &'static [&'static str] = &[];

    /// The harness's commands. The kit adds `stop`.
    fn commands() -> Vec<Spec>;

    /// The startup policy's fields: values from the caller's configuration, given with `--policy` when the daemon
    /// starts and kept for its life. None by default.
    fn policy_spec() -> Spec {
        Spec::new("policy", "No policy.")
    }

    /// Whether `command` does not run under `policy`: `schema` then leaves it out, and the daemon refuses it as one the
    /// harness has not.
    fn withholds(policy: &Args, command: &str) -> bool {
        let _ = (policy, command);
        false
    }

    /// The harness the daemon serves, made once, before the first request. `dir` is the session directory and
    /// `policy` the startup policy, checked against `policy_spec`.
    fn open(dir: &Path, policy: &Args) -> Result<Self, String>;

    /// Answers one request, whose input the kit has checked against the command's `Spec`.
    fn handle(&mut self, command: &str, args: &Args) -> Reply;

    /// Ends the session, once, before the daemon exits.
    fn stop(&mut self) -> Reply;

    /// Whether two sessions under `policy` can run at once without touching each other: `Independent` when each
    /// daemon makes its own environment, `Shared` when it drives something that exists once. `Shared` by default,
    /// the safe claim for a harness that does not say. The error says why no session can run under `policy`, such as a
    /// program it names that is not there: `schema` then refuses it, so a caller hears of it before it starts one. Nothing else
    /// asks this, so `open` refuses such a policy too, where it can tell.
    fn sessions(policy: &Args) -> Result<Sessions, String> {
        let _ = policy;
        Ok(Sessions::Shared)
    }
}

/// What two sessions of one harness share, as `schema` reports it under `sessions`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sessions {
    /// Each daemon makes its own environment, such as a terminal or a browser with a fresh profile; two sessions
    /// cannot interfere.
    Independent,
    /// The daemon drives something that exists once, such as a screen, a device or a persistent profile; two
    /// sessions at once act on the same thing.
    Shared,
}

impl Sessions {
    /// The word `schema` reports under `sessions`.
    pub fn name(self) -> &'static str {
        match self {
            Sessions::Independent => "independent",
            Sessions::Shared => "shared",
        }
    }
}

/// The `stop` command every harness has, which does what `about` says.
pub fn stop_spec(about: &'static str) -> Spec {
    Spec::new("stop", about).field(Field::int(
        "timeout",
        "How long to wait for the daemon to end before killing it, in ms; 5000 if not given.",
        0,
        session::STOP_TIMEOUT_MAX_MS,
    ))
}

/// Every command, the harness's and the kit's.
pub fn specs<H: Harness>() -> Vec<Spec> {
    let mut all = H::commands();
    all.push(stop_spec(H::STOPS));
    all
}

/// Those of [`specs`] that run under `policy`.
pub fn specs_under<H: Harness>(policy: &Args) -> Vec<Spec> {
    let mut specs = specs::<H>();
    specs.retain(|spec| !H::withholds(policy, spec.name));
    specs
}

/// What `schema` prints under `policy`: the commands' inputs, the request and reply shapes, the exit codes and what
/// sessions share. The error says why no session can run under it.
pub fn schema<H: Harness>(policy: &Args) -> Result<Value, String> {
    let commands: Vec<Value> = specs_under::<H>(policy).iter().map(Spec::schema).collect();
    let reasons: Vec<&str> = Reason::ALL.iter().map(|r| r.name()).collect();
    let mut schema = json!({
        "harness": H::NAME,
        "version": H::VERSION,
        "about": H::ABOUT,
        "sessions": H::sessions(policy)?.name(),
        "request": "One JSON object on one line: {\"cmd\": NAME, ...that command's input}, and \"policy\" when --policy is given.",
        "commands": commands,
        "reply": {
            "type": "object",
            "required": ["code", "view", "facts", "stopped", "trace", "media"],
            "properties": {
                "code": {"type": "integer"},
                "view": {"type": "string"},
                "facts": {"type": "object"},
                "stopped": {"type": "object", "required": ["reason", "detail"], "properties": {
                    "reason": {"type": "string", "enum": reasons},
                    "detail": {"type": "string"},
                }},
                "trace": {"type": "array", "maxItems": reply::TRACE_EVENTS, "items": {
                    "type": "object", "required": ["ms", "event", "text"],
                    "properties": {"ms": {"type": "integer"}, "event": {"type": "string"},
                                   "text": {"type": "string", "maxLength": reply::TRACE_TEXT}},
                }},
                "media": {"type": "array", "maxItems": reply::MEDIA_MAX, "items": {
                    "type": "object", "required": ["mediaType", "width", "height", "data"],
                    "properties": {"mediaType": {"enum": ["image/png", "image/jpeg", "image/webp"]},
                                   "width": {"type": "integer"}, "height": {"type": "integer"},
                                   "data": {"type": "string", "maxLength": reply::MEDIA_BYTES}},
                }},
            },
        },
        "exitCodes": {
            "0": "done",
            "1": "error, or no daemon could be reached",
            "2": "stopped short: changed, guard or bound",
            "3": "ended",
            "6": "the client could not print the reply",
            "64": "refused: nothing was done",
        },
    });
    let spec = H::policy_spec();
    if !spec.fields.is_empty() {
        let mut p = spec.input_schema();
        p["description"] = json!(format!(
            "Given with --policy when the daemon starts, and kept for its life. {}",
            spec.about
        ));
        schema["policy"] = p;
    }
    Ok(schema)
}
