//! mensor-harness: a mensor deployment of the session's own, behind the harness contract. It starts a host, makes
//! minds on it, each with a hand from a template and a model the policy allows, asks them and waits for their
//! answers, and ends them; `stop` ends the host and every hand.

#![forbid(unsafe_code)]

mod deployment;
mod policy;
mod watch;

use std::fmt::Write as _;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use harness_kit::{Args, Field, Harness, Reason, Reply, Sessions, Spec};
use minds_client::api::{Failure, Status};
use minds_client::{CALL, Client, named};
use serde_json::{Value, json};

use deployment::{Deployment, Problem, socket_too_long};
use policy::{Model, Policy, Template, root};

/// How long `mind_make` waits for the host to start and the hand to join, unless told.
const MAKE_MS: u64 = 60_000;
/// How long `mind_end` waits for a mind's descendants to end, and how often it looks.
const ENDING: Duration = Duration::from_secs(10);
const LOOK: Duration = Duration::from_millis(100);
/// What the harness sessions a hand left, and could not be stopped, are told as.
const MAY_RUN: &str = "harness sessions that may still run";

/// The harness: the owner's policy, and the deployment once a mind is made.
pub struct Mensor {
    policy: Policy,
    /// Where its store and logs go: a folder of its own in the session directory.
    folder: PathBuf,
    /// Where its hands' directories go: the policy's `dir`, or where the harness runs. A folder of its own is made in
    /// it with the first mind.
    hands_base: PathBuf,
    /// That folder, made absolute, once made.
    hands_dir: Option<PathBuf>,
    running: Option<Deployment>,
    /// Its watch socket, when the policy names a folder for one.
    watch: Option<watch::Watch>,
}

impl Harness for Mensor {
    const NAME: &'static str = "mensor-harness";
    const VERSION: &'static str = env!("CARGO_PKG_VERSION");
    const ABOUT: &'static str = "A mensor deployment of this session's own: make minds, each with a hand and a model \
the policy allows, ask them and wait for their answers, read and interrupt them, and end them.";
    const STOPS: &'static str = "End the whole deployment: its host, every mind on it, at work or not, and their \
hands. Their directories and histories stay on disk, and no session opens them again. `mind_end` ends one mind.";

    fn commands() -> Vec<Spec> {
        let mind = || {
            Field::line(
                "mind",
                "The mind's name, as `mind_make` gave it, or one of its children's.",
                1,
                64,
            )
            .required()
        };
        let mut all = vec![
            Spec::new(
                "mind_make",
                "Make a mind on this deployment, starting it on the first, and give it a hand: it stops once the hand \
has joined. Made the same way before, its hand is started again if it has stopped. `mind_ask` gives it work. Calls \
here run one at a time: to have several minds work at once, `mind_ask` each with `timeout_ms` 0, then `mind_wait` for \
each.",
            )
            .field(
                Field::line(
                    "name",
                    "The mind's name: ASCII letters, digits, `-` and `_`, from a letter or digit.",
                    1,
                    55,
                )
                .required(),
            )
            .field(
                Field::text(
                    "prompt",
                    "Its system prompt: who it is and how it works.",
                    1,
                    50_000,
                )
                .required(),
            )
            .field(
                Field::line("template", "Its hand's template, one the policy's `hands` names; `minds` lists them.", 1, 55)
                    .required(),
            )
            .field(
                Field::line("model", "The model it asks, one the policy's `models` names; `minds` lists them.", 1, 200)
                    .required(),
            )
            .field(Field::int(
                "timeout_ms",
                "How long to wait for the deployment to start and the hand to join, in ms; 60000 if not given.",
                1000,
                600_000,
            )),
        ];
        all.extend(minds_client::commands(
            "List the minds here that have not ended, with their state, hands and length, the hands this session \
started, what `mind_make` may use, and this session's watch socket if the policy has one. `max_minds` counts those made \
and not ended; `max_forks` is how many children each may ever make, ended ones included. An idle mind may have answered, \
failed or been interrupted: `mind_wait` says which for your last prompt, and `mind_read` shows what came after.",
            mind,
        ));
        all.push(
            Spec::new(
                "mind_end",
                "End a mind and its children, and stop its hand. It takes no prompt again, and its history stays.",
            )
            .field(mind()),
        );
        all
    }

    fn policy_spec() -> Spec {
        policy::spec()
    }

    // Each daemon starts a host of its own, in a folder of its own, and serves a watch socket of its own; but two
    // sessions' hands act on the same thing when a template's harness does. Each harness is asked once for each policy
    // it runs under, all by one deadline.
    fn sessions(policy: &Args) -> Sessions {
        let Ok(policy) = Policy::read(policy, Path::new(".")) else {
            return Sessions::Shared;
        };
        let until = Instant::now() + deployment::SCHEMA;
        let mut asked = Vec::new();
        for harness in policy.hands.iter().flat_map(|h| &h.harnesses) {
            let probe = (harness.path.as_str(), harness.policy.as_deref());
            if asked.contains(&probe) && !harness.share {
                continue;
            }
            if deployment::shared(harness, until) {
                return Sessions::Shared;
            }
            asked.push(probe);
        }
        Sessions::Independent
    }

    fn open(dir: &Path, policy: &Args) -> Result<Mensor, String> {
        undumpable()?;
        let cwd =
            std::env::current_dir().map_err(|e| format!("cannot tell where this runs: {e}"))?;
        let policy = Policy::read(policy, &cwd)?;
        policy.check()?;
        let id = random(8)?;
        let hands_base = policy.dir.clone().unwrap_or(cwd);
        let watch = (policy.watch.as_deref())
            .map(|folder| watch::Watch::serve(folder, &id))
            .transpose()?;
        Ok(Mensor {
            policy,
            folder: dir.join(&id),
            hands_base,
            hands_dir: None,
            running: None,
            watch,
        })
    }

    fn handle(&mut self, command: &str, args: &Args) -> Reply {
        if let Some(why) = self.exited() {
            return Reply::error(why);
        }
        let reply = match command {
            "mind_make" => self.make(args).unwrap_or_else(Reply::from),
            "mind_end" => self.end(args),
            "minds" => self.list(),
            _ => {
                let Some(deployment) = self.running.as_mut() else {
                    return Reply::refused("no mind is made yet: `mind_make` makes one");
                };
                match named(args.text("mind").unwrap_or_default()) {
                    Ok(mind) if matches!(command, "mind_ask" | "mind_wait") => {
                        deployment.wait(command, &mind, args)
                    }
                    Ok(mind) => deployment.client.handle(command, &mind, args),
                    Err(why) => Reply::refused(why),
                }
            }
        };
        match self.exited() {
            Some(why) if reply.reason() == Reason::Error => Reply::error(why),
            _ => reply,
        }
    }

    fn stop(&mut self) -> Reply {
        self.watch = None;
        match self.running.take() {
            Some(mut deployment) => {
                let (hands, left) = deployment.stop();
                let store = deployment.folder.join("store.sqlite");
                let left = if left.is_empty() {
                    String::new()
                } else {
                    format!("; {MAY_RUN}: {}", left.join(", "))
                };
                Reply::new(
                    Reason::Done,
                    format!(
                        "stopped the host and {hands} hand(s){left}; the store stays in {}",
                        store.display()
                    ),
                )
            }
            None => Reply::new(Reason::Done, "stopped; no mind was made"),
        }
    }
}

impl Mensor {
    /// Why the host has exited, if it has: then its hands are ended too.
    fn exited(&mut self) -> Option<String> {
        let deployment = self.running.as_mut().filter(|d| !d.up())?;
        // The watch socket lets go of it before it is reaped, which frees its pid.
        if let Some(watch) = &self.watch {
            watch.host(watch::Host::Exited);
        }
        let why = deployment.exited()?;
        deployment.end_hands();
        Some(format!("{why}; `stop` ends the session"))
    }

    /// `mind_make`: refused with nothing done unless the policy allows its template and model. A mind it makes and
    /// cannot give a hand is ended, so it holds no place.
    fn make(&mut self, args: &Args) -> Result<Reply, Problem> {
        let (name, template, model) = allowed(&self.policy, args)?;
        let planned = match &self.hands_dir {
            Some(dir) => dir.clone(),
            None => next_dir(&self.hands_base),
        };
        fits(template, &planned, &name)?;
        let wait = args.int("timeout_ms").unwrap_or(MAKE_MS);
        let until = Instant::now() + Duration::from_millis(wait);
        let deployment = match &mut self.running {
            Some(deployment) => deployment,
            running @ None => {
                let token = random(32).map_err(Problem::error)?;
                let started = Deployment::start(&self.policy, &self.folder, &token, until)?;
                if let Some(watch) = &self.watch {
                    watch.host(watch::Host::Up(started.port(), started.pid(), token));
                }
                running.insert(started)
            }
        };
        let made = match deployment.client.api().mind(&name, until) {
            Ok(status) => Some(status),
            Err(Failure::Status(404, _)) => None,
            Err(failure) => return Err(Problem::failed(&failure)),
        };
        match &made {
            Some(status) if status.state == "ended" => {
                return Err(Problem::refused(format!(
                    "{name} has ended: name another mind"
                )));
            }
            Some(_) => {
                if let Some((_, hand, _)) =
                    deployment.hands().into_iter().find(|(m, ..)| *m == name)
                    && hand.template != template.name
                {
                    return Err(Problem::refused(format!(
                        "{name} was made with the template {}: `mind_end` it, and make another",
                        hand.template
                    )));
                }
            }
            None => room(deployment, self.policy.max_minds, until)?,
        }
        let hands_dir = hands_dir(&self.hands_base, &mut self.hands_dir)?;
        let settings =
            json!({"model": model.name, "system": args.text("prompt").unwrap_or_default()});
        if let Err(failure) = deployment.client.api().make(&name, &settings, until) {
            let problem = Problem::failed(&failure);
            // One the host did not answer may have been made all the same.
            return Err(match failure {
                Failure::Status(409, _) if made.is_some() => Problem::refused(format!(
                    "{name} was made with another prompt or model: give the same to start its hand again, or name \
another mind"
                )),
                Failure::Status(..) => problem,
                _ if made.is_some() => problem,
                _ => deployment.abandon(&name, problem),
            });
        }
        let status = match deployment.hand(&self.policy, &name, template, &hands_dir, until) {
            Ok(status) => status,
            // A hand still on its way is left to join; a mind this call made and could give no hand is ended.
            Err(problem)
                if made.is_some() || (problem.0 == Reason::Bound && deployment.runs(&name)) =>
            {
                return Err(problem);
            }
            Err(problem) => return Err(deployment.abandon(&name, problem)),
        };
        let dir = deployment
            .hands()
            .into_iter()
            .find(|(m, ..)| *m == name)
            .map(|(_, hand, _)| hand.dir.clone())
            .unwrap_or_default();
        let again = if made.is_some() { " again" } else { "" };
        let mut reply = Reply::new(Reason::Done, "")
            .view(format!(
                "{name} is made{again}: it asks {}, and its hand {} has joined, working in {}{}",
                model.name,
                template.name,
                dir.display(),
                template.unset()
            ))
            .facts(&json!({
                "mind": deployment.client.fact(&status),
                "model": model.name,
                "hand": template.name,
                "dir": dir,
            }));
        if let Some(watch) = &self.watch {
            reply.facts.insert("watch".to_owned(), json!(watch.path()));
        }
        Ok(reply)
    }

    /// `mind_end`: the mind, which the host ends with its descendants, then its hand; and a wait, to `ENDING`, until
    /// none of them is live.
    fn end(&mut self, args: &Args) -> Reply {
        let name = match named(args.text("mind").unwrap_or_default()) {
            Ok(name) => name,
            Err(why) => return Reply::refused(why),
        };
        let Some(deployment) = self.running.as_mut() else {
            return Reply::refused("no mind is made yet");
        };
        let status = match deployment.client.api().end(&name, Instant::now() + CALL) {
            Ok(status) => status,
            Err(failure) => return Client::failed(&failure),
        };
        let stopped = deployment.end_hand(&name);
        let stopped_here = stopped.is_some();
        let api = deployment.client.api();
        // The host ends them on tasks of their own, after it answers: each listing says which are still live.
        let until = Instant::now() + ENDING;
        let (mut seen, mut ending) = (Vec::new(), Vec::new());
        let failed = loop {
            match api.minds(until) {
                Ok(minds) => {
                    ending = (descendants(&minds, &name, &seen).iter())
                        .map(|m| m.name.clone())
                        .collect();
                }
                Err(failure) => break Some(failure.describe()),
            }
            for mind in &ending {
                if !seen.contains(mind) {
                    seen.push(mind.clone());
                }
            }
            if ending.is_empty() {
                break None;
            }
            if Instant::now() >= until {
                break Some("the time ran out".to_owned());
            }
            std::thread::sleep(LOOK);
        };
        let mut view = match seen.len() - ending.len() {
            0 => format!("{name} has ended"),
            n => format!("{name} has ended, and {n} descendant(s) with it"),
        };
        let (died, left) = stopped.unwrap_or_default();
        if died {
            view.push_str("; its hand died, or had to be killed: a command it ran may still run, until `stop`");
        } else if stopped_here {
            view.push_str("; its hand has stopped");
        }
        let facts = json!({"mind": deployment.client.fact(&status), "ending": ending});
        let mut unsure = Vec::new();
        match failed {
            None => {}
            Some(why) if ending.is_empty() => unsure.push(format!(
                "{name} has ended; whether its descendants have could not be told: {why}"
            )),
            Some(why) => unsure.push(format!(
                "{name}'s descendants {} are still ending: {why}",
                ending.join(", ")
            )),
        }
        if !left.is_empty() {
            unsure.push(format!("{MAY_RUN}: {}", left.join(", ")));
        }
        let reason = if unsure.is_empty() {
            Reason::Done
        } else {
            Reason::Bound
        };
        Reply::new(reason, unsure.join("; "))
            .view(view)
            .facts(&facts)
    }

    /// `minds`: every mind here, each hand this deployment started, the templates and models the policy allows, and
    /// this session's watch socket.
    fn list(&mut self) -> Reply {
        let (allowed, mut facts) = offered(&self.policy);
        if let Some(watch) = &self.watch {
            facts.insert("watch".to_owned(), json!(watch.path()));
        }
        let Some(deployment) = self.running.as_mut() else {
            let mut reply = Reply::new(Reason::Done, "")
                .view(format!("no mind is made yet\n{allowed}"))
                .facts(&json!({"minds": [], "hands": []}));
            reply.facts.extend(facts);
            return reply;
        };
        let mut reply = deployment.client.list();
        let _ = write!(reply.view, "\n{allowed}");
        reply.facts.extend(facts);
        let mut hands = Vec::new();
        for (mind, hand, runs) in deployment.hands() {
            if !runs {
                let _ = write!(
                    reply.view,
                    "\n{mind}'s hand {} has stopped: {}",
                    hand.template,
                    again(mind)
                );
            }
            hands.push(
                json!({"mind": mind, "hand": hand.template, "dir": hand.dir, "running": runs}),
            );
        }
        reply.facts.insert("hands".to_owned(), Value::Array(hands));
        reply
    }
}

/// The minds among `minds` that `mind` forked or spawned, and theirs: for a root, every mind named after it; for a
/// child, those whose parent is it, one of them, or one `seen` before, so that one whose parent has ended is found too.
fn descendants<'a>(minds: &'a [Status], mind: &str, seen: &[String]) -> Vec<&'a Status> {
    if !mind.contains('.') {
        let prefix = format!("{mind}.");
        return (minds.iter())
            .filter(|m| m.name.starts_with(&prefix))
            .collect();
    }
    let mut found: Vec<&Status> = Vec::new();
    loop {
        let more: Vec<&Status> = (minds.iter())
            .filter(|m| !found.iter().any(|f| f.name == m.name))
            .filter(|m| {
                m.parent.as_deref().is_some_and(|p| {
                    p == mind || found.iter().any(|f| f.name == p) || seen.iter().any(|s| s == p)
                })
            })
            .collect();
        if more.is_empty() {
            return found;
        }
        found.extend(more);
    }
}

/// Whether the sockets of `template`'s harnesses fit, for a mind `name` with its hand in `hands_dir`.
fn fits(template: &Template, hands_dir: &Path, name: &str) -> Result<(), Problem> {
    match (template.harnesses.iter()).find_map(|h| socket_too_long(hands_dir, name, &h.name)) {
        Some(why) => Err(Problem::refused(format!(
            "{name} is too long a name for the template {}: {why}; name it shorter, or give the policy a shorter `dir`",
            template.name
        ))),
        None => Ok(()),
    }
}

/// How the hand of `root`, which has stopped, is started again.
fn again(root: &str) -> String {
    format!("`mind_make` with {root}'s name, prompt, template and model starts it again")
}

/// Whether the deployment has room for another mind.
fn room(deployment: &Deployment, max_minds: u64, until: Instant) -> Result<(), Problem> {
    let minds = (deployment.client.api().minds(until)).map_err(|f| Problem::failed(&f))?;
    let roots = minds.iter().filter(|m| !m.name.contains('.')).count();
    if roots as u64 >= max_minds {
        return Err(Problem::refused(format!(
            "the deployment holds {roots} mind(s), as many as the policy allows: `mind_end` one first"
        )));
    }
    Ok(())
}

/// The name, template and model `mind_make` asks for, if the policy allows them.
fn allowed<'a>(
    policy: &'a Policy,
    args: &Args,
) -> Result<(String, &'a Template, &'a Model), Problem> {
    let name = root(args.text("name").unwrap_or_default()).map_err(Problem::refused)?;
    let asked = args.text("template").unwrap_or_default();
    let Some(template) = policy.hand(asked) else {
        let names: Vec<&str> = policy.hands.iter().map(|h| h.name.as_str()).collect();
        return Err(Problem::refused(format!(
            "the policy has no template {asked:?}; it has {}",
            listed(&names)
        )));
    };
    let asked = args.text("model").unwrap_or_default();
    let Some(model) = policy.model(asked) else {
        let names: Vec<&str> = policy.models.iter().map(|m| m.name.as_str()).collect();
        return Err(Problem::refused(format!(
            "the policy allows no model {asked:?}; it allows {}",
            listed(&names)
        )));
    };
    Ok((name, template, model))
}

/// The templates, models and numbers of minds the policy allows, for the caller: a line for the view, and facts.
fn offered(policy: &Policy) -> (String, serde_json::Map<String, Value>) {
    let templates: Vec<String> = policy
        .hands
        .iter()
        .map(|h| {
            let mut does: Vec<&str> = h.capabilities.iter().map(String::as_str).collect();
            does.extend(h.harnesses.iter().map(|x| x.name.as_str()));
            if does.is_empty() {
                h.name.clone()
            } else {
                format!("{} ({})", h.name, does.join(", "))
            }
        })
        .collect();
    let models: Vec<&str> = policy.models.iter().map(|m| m.name.as_str()).collect();
    let template_names: Vec<&str> = templates.iter().map(String::as_str).collect();
    let line = format!(
        "templates: {}; models: {}",
        listed(&template_names),
        listed(&models)
    );
    let mut facts = serde_json::Map::new();
    let described: Vec<Value> = policy
        .hands
        .iter()
        .map(|h| {
            let harnesses: Vec<&str> = h.harnesses.iter().map(|x| x.name.as_str()).collect();
            json!({"name": h.name, "capabilities": h.capabilities, "harnesses": harnesses})
        })
        .collect();
    facts.insert("templates".to_owned(), Value::Array(described));
    facts.insert("models".to_owned(), json!(models));
    facts.insert("max_minds".to_owned(), json!(policy.max_minds));
    facts.insert("max_forks".to_owned(), json!(policy.max_forks));
    (line, facts)
}

/// The folder `hands_dir` would make in `base` now: its first number not taken.
fn next_dir(base: &Path) -> PathBuf {
    let base = base.canonicalize().unwrap_or_else(|_| base.to_owned());
    (0..u64::MAX)
        .map(|n| base.join(n.to_string()))
        .find(|dir| dir.symlink_metadata().is_err())
        .unwrap_or(base)
}

/// The folder the hands directories go in, made the first time: the first number not yet taken in `base`,
/// so that two sessions never share one and its paths stay short, for the sockets of the hands' harnesses.
fn hands_dir(base: &Path, made: &mut Option<PathBuf>) -> Result<PathBuf, Problem> {
    if let Some(dir) = made {
        return Ok(dir.clone());
    }
    let failed = |e: std::io::Error| {
        Problem::error(format!("cannot make a folder in {}: {e}", base.display()))
    };
    std::fs::create_dir_all(base).map_err(failed)?;
    let base = base.canonicalize().map_err(failed)?;
    if base.to_str().is_none() {
        return Err(Problem::error(format!(
            "{} is not a UTF-8 path",
            base.display()
        )));
    }
    loop {
        let dir = next_dir(&base);
        match std::fs::create_dir(&dir) {
            Ok(()) => {
                *made = Some(dir.clone());
                return Ok(dir);
            }
            // Another session took it since.
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(failed(e)),
        }
    }
}

/// `names` for the caller, or that there are none.
fn listed(names: &[&str]) -> String {
    if names.is_empty() {
        "none".to_owned()
    } else {
        names.join(", ")
    }
}

/// Keeps this user's other processes, the commands of the hands that call this harness among them, from reading this
/// daemon's memory, where the host's token is.
#[cfg(target_os = "linux")]
fn undumpable() -> Result<(), String> {
    use rustix::process::{DumpableBehavior, set_dumpable_behavior};
    set_dumpable_behavior(DumpableBehavior::NotDumpable)
        .map_err(|e| format!("cannot close this process to its user's other processes: {e}"))
}

#[cfg(not(target_os = "linux"))]
fn undumpable() -> Result<(), String> {
    Ok(())
}

/// `bytes` random bytes as hex, from the system's random source.
fn random(bytes: usize) -> Result<String, String> {
    let mut read = vec![0u8; bytes];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut read))
        .map_err(|e| format!("cannot read /dev/urandom: {e}"))?;
    Ok(read.iter().fold(String::new(), |mut hex, b| {
        let _ = write!(hex, "{b:02x}");
        hex
    }))
}
