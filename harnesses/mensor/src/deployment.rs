//! The deployment a session runs: one `mensor serve` on a loopback port the system chooses, with its store in the
//! session directory and a token held in this process's memory alone, and one `mensor hand` per mind, holding a token
//! made for that mind alone.
//!
//! The host and the hands are started through `setpriv --pdeathsig TERM`, so however this daemon ends, a SIGKILL
//! included, each is sent the SIGTERM it ends on, and harness-kit then kills what is left.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::net::SocketAddr;
use std::os::fd::OwnedFd;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use harness_kit::{Args, Harness as _, Reason, Reply};
use minds_client::Client;
use minds_client::api::{Api, Failure, Status};
use minds_client::history::{Item, line_of};
use rustix::event::{PollFd, PollFlags, poll};
use rustix::io::Errno;
use rustix::process::{Pid, PidfdFlags, Signal, kill_process, pidfd_open, pidfd_send_signal};
use serde_json::{Map, Value};

use crate::policy::{HarnessUse, Policy, Template, variable};
use crate::{MAY_RUN, Mensor, again, descendants, watch};

/// The variables no process here takes from this one's environment: a host's token, a store's URL, a model's keys and
/// where a model is. Each is set here, or not at all. mensor's own list is `CREDENTIALS` in `crates/mensor/src/lib.rs`:
/// a credential added there is added here.
const CREDENTIALS: [&str; 7] = [
    "MENSOR_TOKEN",
    "MENSOR_POSTGRES",
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "OPENAI_API_KEY",
    "ANTHROPIC_BASE_URL",
    "OPENAI_BASE_URL",
];
/// What every hand is given, whichever template names it: without them its commands find nothing.
const BASIC: [&str; 2] = ["PATH", "HOME"];
/// What a server that needs no key is sent in place of one: `mensor serve` asks an API only when its key is set.
const KEYLESS: &str = "keyless";
/// What `mensor serve` logs once it listens, with the address it bound.
const SERVING: &str = "serving hands and the API";
/// How long a look at the host's log waits before it looks again, while the host starts.
const PROBE: Duration = Duration::from_millis(50);
/// How long a wait for a hand to join blocks on the mind's history before it looks whether the hand has exited.
const JOINING: Duration = Duration::from_secs(1);
/// How long the hands, and then the host, are given to end on `stop` before they are killed: together within the 5 s a
/// harness-kit `stop` waits for the daemon by default.
const HANDS_GRACE: Duration = Duration::from_secs(3);
const HOST_GRACE: Duration = Duration::from_secs(1);
/// How long one mind's hand is given to end otherwise: past the 12 s a hand gives each of its harnesses' `stop`.
const HAND_GRACE: Duration = Duration::from_secs(13);
/// How long a harness session left by a hand that is gone is asked to end before its kit kills it, and how long that may
/// take in all: on `mind_end`, and on `stop`, beside the host's `HOST_GRACE`.
const SESSIONS: (Duration, Duration) = (Duration::from_secs(5), Duration::from_secs(9));
const SESSIONS_AT_STOP: (Duration, Duration) = (Duration::from_millis(500), Duration::from_secs(1));
/// How long a look at a mind's children may take once its turn is told.
const GLANCE: Duration = Duration::from_secs(2);
/// How long ending a mind that could be given no hand may take.
const ABANDON: Duration = Duration::from_secs(5);
/// The most bytes of a log's end shown when a process fails, and of a host's log read for its address.
const LOG_TAIL: u64 = 2048;
const LOG_HEAD: u64 = 64 * 1024;
/// The most bytes of each of a bounded command's streams kept.
const OUTPUT_MAX: u64 = 4 * 1024 * 1024;
/// How long every template's harness, together, has to print its schema: well inside the 10 s a hand gives this
/// harness's own `schema` (`crates/hand-host`'s harness capability), which waits on them.
pub(crate) const SCHEMA: Duration = Duration::from_secs(5);
/// The longest path a hand takes for a harness's socket (`crates/hand-host`'s harness capability).
const SOCKET_MAX: usize = 100;

/// Why something could not be done: the reason its reply stops with, and the detail. A `Reply` is too big for clippy
/// to carry in a `Result`'s error.
pub(crate) struct Problem(pub(crate) Reason, pub(crate) String);

impl Problem {
    pub(crate) fn refused(detail: impl Into<String>) -> Problem {
        Problem(Reason::Refused, detail.into())
    }

    pub(crate) fn error(detail: impl Into<String>) -> Problem {
        Problem(Reason::Error, detail.into())
    }

    /// The problem a request to the host that failed makes, as the minds client tells it.
    pub(crate) fn failed(failure: &Failure) -> Problem {
        let reply = Client::failed(failure);
        Problem(reply.stopped.reason, reply.stopped.detail)
    }
}

impl From<Problem> for Reply {
    fn from(problem: Problem) -> Reply {
        Reply::new(problem.0, problem.1)
    }
}

/// A running deployment.
pub(crate) struct Deployment {
    host: Child,
    port: u16,
    /// The host's token. It is given to `mensor serve` and `mensor token` in their environments, and to `curl` on its
    /// standard input, and never written down.
    token: String,
    pub(crate) client: Client,
    /// Whether the host is not known to have exited: once it is reaped, its pid may be another process's.
    unreaped: Arc<AtomicBool>,
    /// Where its store and logs are.
    pub(crate) folder: PathBuf,
    hands: BTreeMap<String, Hand>,
    following: Following,
}

/// The hands to end as soon as the host has exited, each by a descriptor that names no other process, its mind's name
/// beside it: none once it has, when one started since is ended at once.
type Following = Arc<Mutex<Option<BTreeMap<String, OwnedFd>>>>;

/// Ends the hands in the list this gives as soon as the host, process `pid` and not reaped yet, has exited, from a
/// thread that blocks until then: each would dial its port, which may be anyone's, with its mind's token, and do what it
/// is told there. Without such descriptors (before Linux 5.3) they end with the next request.
fn follow(pid: Pid) -> Following {
    let following: Following = Arc::new(Mutex::new(Some(BTreeMap::new())));
    let hands = Arc::clone(&following);
    if let Ok(host) = pidfd_open(pid, PidfdFlags::empty()) {
        std::thread::spawn(move || {
            let mut fds = [PollFd::new(&host, PollFlags::IN)];
            while poll(&mut fds, None) == Err(Errno::INTR) {}
            let hands = hands.lock().unwrap_or_else(PoisonError::into_inner).take();
            for hand in hands.into_iter().flat_map(BTreeMap::into_values) {
                let _ = pidfd_send_signal(&hand, Signal::TERM);
            }
        });
    }
    following
}

/// A mind's hand: the process, the template it was started from, and where it works.
pub(crate) struct Hand {
    child: Child,
    pub(crate) template: String,
    pub(crate) dir: PathBuf,
    /// Its harnesses, each by name and program.
    harnesses: Vec<(String, String)>,
    /// Whether one before it died: a command that ran may still run.
    after_dead: bool,
}

impl Hand {
    /// Whether it, or one before it, has died or was killed. One that ended when asked, or whose mind let it go, ended
    /// what it ran.
    fn died(&mut self) -> bool {
        self.after_dead || matches!(self.child.try_wait(), Ok(Some(status)) if !status.success())
    }

    /// Each session of its harnesses, its clones' too, that still has a socket, as one left by a hand that died does:
    /// the harness's program and the session's directory.
    fn sessions(&self) -> Vec<(String, PathBuf)> {
        let states = std::fs::read_dir(state(&self.dir));
        let states = states.into_iter().flatten().flatten();
        states
            .flat_map(|state| {
                (self.harnesses.iter())
                    .map(move |(name, path)| (path.clone(), state.path().join(name)))
            })
            .filter(|(_, session)| session.join("sock").exists())
            .collect()
    }
}

impl Deployment {
    /// Starts the host on a loopback port the system chooses, its store and log in `folder`, and waits until it
    /// answers, by `until`.
    pub(crate) fn start(
        policy: &Policy,
        folder: &Path,
        token: &str,
        until: Instant,
    ) -> Result<Deployment, Problem> {
        std::fs::create_dir_all(folder)
            .map_err(|e| Problem::error(format!("cannot make {}: {e}", folder.display())))?;
        let log = folder.join("serve.log");
        let mut serve = orphan_proof(&policy.mensor);
        serve.arg("serve").args(["--listen", "127.0.0.1:0"]);
        serve.arg("--store").arg(folder.join("store.sqlite"));
        // The first model is the host's own, and `mind_make` has found the one it asks among them.
        let mut models = policy
            .models
            .iter()
            .map(|m| format!("{}:{}", m.api, m.name));
        if let Some(own) = models.next() {
            serve.args(["--model", &own]);
        }
        let others: Vec<String> = models.collect();
        if !others.is_empty() {
            serve.args(["--models", &others.join(",")]);
        }
        serve.args(["--max-forks", &policy.max_forks.to_string()]);
        if let Some(tokens) = policy.compact_at {
            serve.args(["--compact-at", &tokens.to_string()]);
        }
        if let Some(tools) = &policy.mind_tools {
            serve.args(["--mind-tools", tools]);
        }
        // Its log is read for its address, and back when it fails, so it says that and is plain text.
        cleared(&mut serve)
            .env("MENSOR_TOKEN", token)
            .env("MENSOR_LOG", "info")
            .env("NO_COLOR", "1");
        for model in &policy.models {
            let key = if model.api == "messages" {
                "ANTHROPIC_AUTH_TOKEN"
            } else {
                "OPENAI_API_KEY"
            };
            serve
                .env(key, KEYLESS)
                .env(variable(&model.api), &model.url);
        }
        // The address is read from the first line that gives one: a host that failed before left its own.
        File::create(&log)
            .map_err(|e| Problem::error(format!("cannot make {}: {e}", log.display())))?;
        let mut host = spawn(&mut serve, &log, &policy.mensor)?;
        let port = match listening(&mut host, &log, until) {
            Ok(port) => port,
            Err(problem) => {
                end(&mut [&mut host], HOST_GRACE);
                return Err(problem);
            }
        };
        let unreaped = Arc::new(AtomicBool::new(true));
        let (pid, up) = (host.id(), Arc::clone(&unreaped));
        // Its port may be anyone's once it has exited, and each request carries its token.
        let api = Api::new(&format!("http://127.0.0.1:{port}"), Some(token.to_owned()))
            .map_err(Problem::error)?
            .only_while(move || up.load(Ordering::Acquire) && watch::alive(pid));
        let following = follow(Pid::from_child(&host));
        let mut deployment = Deployment {
            host,
            port,
            token: token.to_owned(),
            client: Client::new(api),
            unreaped,
            folder: folder.to_owned(),
            hands: BTreeMap::new(),
            following,
        };
        if let Err(failure) = deployment.client.api().minds(until) {
            let problem = match deployment.exited() {
                Some(why) => Problem::error(why),
                None => Problem::failed(&failure),
            };
            deployment.stop();
            return Err(problem);
        }
        Ok(deployment)
    }

    /// The host's process.
    pub(crate) fn pid(&self) -> u32 {
        self.host.id()
    }

    /// The loopback port the host listens on.
    pub(crate) fn port(&self) -> u16 {
        self.port
    }

    /// Whether the host runs still.
    pub(crate) fn up(&self) -> bool {
        self.unreaped.load(Ordering::Acquire) && watch::alive(self.host.id())
    }

    /// Waits for every hand of a host that has exited to end, as [`follow`] asked it to, or here.
    pub(crate) fn end_hands(&mut self) {
        let mut children: Vec<&mut Child> = self.hands.values_mut().map(|h| &mut h.child).collect();
        end(&mut children, HANDS_GRACE);
    }

    /// Why the host is no longer running, if it is not.
    pub(crate) fn exited(&mut self) -> Option<String> {
        if !self.up() {
            self.unreaped.store(false, Ordering::Release);
        }
        let status = self.host.try_wait().ok()??;
        Some(format!(
            "the host has exited ({status}): {}",
            tail(&self.folder.join("serve.log"))
        ))
    }

    /// Gives `mind` a hand from `template`, unless the one it has still runs, and waits until it has joined, by
    /// `until`: the mind as it is then.
    pub(crate) fn hand(
        &mut self,
        policy: &Policy,
        mind: &str,
        template: &Template,
        hands_dir: &Path,
        until: Instant,
    ) -> Result<Status, Problem> {
        if !self.runs(mind) {
            let mut hand = self.start_hand(policy, mind, template, hands_dir, until)?;
            hand.after_dead = self.hands.get_mut(mind).is_some_and(Hand::died);
            if let Ok(fd) = pidfd_open(Pid::from_child(&hand.child), PidfdFlags::empty()) {
                let mut following = self
                    .following
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                match following.as_mut() {
                    Some(hands) => drop(hands.insert(mind.to_owned(), fd)),
                    None => drop(pidfd_send_signal(&fd, Signal::TERM)),
                }
            }
            self.hands.insert(mind.to_owned(), hand);
        }
        let api = self.client.api();
        let status = api.mind(mind, until).map_err(|f| Problem::failed(&f))?;
        if status.hands.contains(&template.name) {
            return Ok(status);
        }
        // The hand joins after the length read: its `attached` item is at or past it.
        let events = api
            .events(mind, status.length, until)
            .map_err(|f| Problem::failed(&f))?;
        loop {
            let Some(hand) = self.hands.get_mut(mind) else {
                return Err(Problem::error("the hand went missing"));
            };
            if let Ok(Some(status)) = hand.child.try_wait() {
                // It ends well by itself only when its mind let go of a hand of its name.
                if status.success() {
                    self.hands.remove(mind);
                    return Err(Problem::refused(format!(
                        "{mind} released its hand {0}, and no hand of that name joins it again: it goes on without one, \
or `mind_end` it and make another",
                        template.name
                    )));
                }
                let log = self.folder.join(format!("{mind}.log"));
                return Err(Problem::error(format!(
                    "{mind}'s hand exited ({status}): {}",
                    tail(&log)
                )));
            }
            match events.next((Instant::now() + JOINING).min(until)) {
                Some(Ok(entry)) => {
                    if let Item::Other(item) = &entry.item
                        && entry.kind == "attached"
                        && item["hand"] == template.name.as_str()
                    {
                        return self
                            .client
                            .api()
                            .mind(mind, until)
                            .map_err(|f| Problem::failed(&f));
                    }
                }
                Some(Err(failure)) => return Err(Problem::failed(&failure)),
                None if Instant::now() >= until => {
                    return Err(Problem(
                        Reason::Bound,
                        format!(
                            "{mind}'s hand {} has not joined yet; it runs on",
                            template.name
                        ),
                    ));
                }
                None => {}
            }
        }
    }

    /// Starts `mensor hand` for `mind` from `template`, one of `policy`'s, with a token made for that mind alone, in a
    /// process group of its own.
    fn start_hand(
        &self,
        policy: &Policy,
        mind: &str,
        template: &Template,
        hands_dir: &Path,
        until: Instant,
    ) -> Result<Hand, Problem> {
        let dir = hands_dir.join(mind);
        std::fs::create_dir_all(&dir)
            .map_err(|e| Problem::error(format!("cannot make {}: {e}", dir.display())))?;
        let mensor = &policy.mensor;
        let token = self.mind_token(mensor, mind, until)?;
        let mut hand = orphan_proof(mensor);
        hand.arg("hand")
            .args(["--url", &format!("ws://127.0.0.1:{}/v1/attach", self.port)])
            .args(["--mind", mind, "--hand", &template.name])
            .arg("--dir")
            .arg(&dir)
            .args(["--capabilities", &template.capabilities.join(",")]);
        for harness in &template.harnesses {
            let name = &harness.name;
            hand.args(["--harness", &format!("{name}={}", harness.path)]);
            if let Some(policy) = &harness.policy {
                hand.args(["--harness-policy", &format!("{name}={policy}")]);
            }
            if !harness.env.is_empty() {
                hand.args([
                    "--harness-env",
                    &format!("{name}={}", harness.env.join(",")),
                ]);
            }
            if harness.share {
                hand.args(["--harness-share", name]);
            }
        }
        // A variable the owner passes to one template's harness is not for another's hand, whose commands would read it.
        for name in policy.hands.iter().flat_map(Template::env) {
            if !BASIC.contains(&name) && !template.env().any(|own| own == name) {
                hand.env_remove(name);
            }
        }
        cleared(&mut hand)
            .env("MENSOR_TOKEN", token)
            .process_group(0);
        if Instant::now() >= until {
            return Err(Problem(
                Reason::Bound,
                format!("no time was left to start {mind}'s hand"),
            ));
        }
        let child = spawn(&mut hand, &self.folder.join(format!("{mind}.log")), mensor)?;
        Ok(Hand {
            child,
            template: template.name.clone(),
            dir,
            harnesses: (template.harnesses.iter())
                .map(|h| (h.name.clone(), h.path.clone()))
                .collect(),
            after_dead: false,
        })
    }

    /// A token for `mind` and its children alone, made by `mensor token` from the host's, by `until`.
    fn mind_token(&self, mensor: &str, mind: &str, until: Instant) -> Result<String, Problem> {
        let mut command = Command::new(mensor);
        command.args(["token", "--mind", mind]);
        cleared(&mut command).env("MENSOR_TOKEN", &self.token);
        let out = bounded(&mut command, until).map_err(|why| match why {
            Some(why) => Problem::error(format!("{mensor} token: {why}")),
            None => Problem(
                Reason::Bound,
                format!("{mensor} token did not end in the time given"),
            ),
        })?;
        let token = String::from_utf8(out.stdout).unwrap_or_default();
        let token = token.trim();
        if !out.status.success() || token.is_empty() {
            let why = String::from_utf8_lossy(&out.stderr);
            return Err(Problem::error(format!(
                "mensor token failed ({}): {}",
                out.status,
                line_of(&why, 300)
            )));
        }
        Ok(token.to_owned())
    }

    /// Ends `mind`, which a `mind_make` made and could give no hand, and its hand, so it holds no place: `problem`,
    /// saying so.
    pub(crate) fn abandon(&mut self, mind: &str, problem: Problem) -> Problem {
        let Problem(reason, mut why) = problem;
        if let Some((_, left)) = self.end_hand(mind)
            && !left.is_empty()
        {
            let _ = write!(why, "; {MAY_RUN}: {}", left.join(", "));
        }
        let ended = match self.client.api().end(mind, Instant::now() + ABANDON) {
            Ok(_) => format!("{mind} is ended, so it holds no place: make another"),
            // The request that would have made it came to nothing.
            Err(Failure::Status(404, _)) => return Problem(reason, why),
            Err(failure) => format!(
                "{mind} is made and could not be ended ({}): `mind_end` it to free its place",
                failure.describe()
            ),
        };
        Problem(reason, format!("{why}; {ended}"))
    }

    /// Stops `mind`'s hand, if it has one here, and what it left if one of its hands died or was killed: whether one was, and each of its harness
    /// sessions that may still run.
    pub(crate) fn end_hand(&mut self, mind: &str) -> Option<(bool, Vec<String>)> {
        let mut hand = self.hands.remove(mind)?;
        if let Some(hands) = (self.following.lock())
            .unwrap_or_else(PoisonError::into_inner)
            .as_mut()
        {
            hands.remove(mind);
        }
        end(&mut [&mut hand.child], HAND_GRACE);
        let died = hand.died();
        Some((died, end_sessions(&hand.sessions(), SESSIONS)))
    }

    /// `mind_ask` and `mind_wait`, as the client answers them, and what this deployment alone knows: which minds wait for
    /// a hand that has stopped, so that only `mind_make` ends their wait, and which children of a mind whose turn is over
    /// still work. While `mind` or a child of it waits so, nothing is waited for: a prompt is given, what was said is read.
    pub(crate) fn wait(&mut self, command: &str, mind: &str, args: &Args) -> Reply {
        let root = mind.split('.').next().unwrap_or(mind);
        let reply = if self.stopped(root).is_some() && !self.kin(mind).0.is_empty() {
            self.client.handle(command, mind, &at_once(command, args))
        } else {
            self.client.handle(command, mind, args)
        };
        if !matches!(
            reply.reason(),
            Reason::Done | Reason::Changed | Reason::Bound
        ) {
            return reply;
        }
        let (stuck, working) = self.kin(mind);
        let mut notes = Vec::new();
        if !working.is_empty() {
            notes.push(format!(
                "still at work under {mind}: {}",
                working.join(", ")
            ));
        }
        let why = (self.stopped(root).filter(|_| !stuck.is_empty())).map(|template| {
            format!(
                "waiting for {root}'s hand {template}, which has stopped: {}; {}, and each goes on with what it was asked",
                stuck.join(", "),
                again(root)
            )
        });
        let Reply {
            view,
            facts,
            stopped,
            ..
        } = reply;
        // An answer is still one, though a child of the mind that gave it waits.
        let mut reply = match why {
            Some(why) if stopped.reason == Reason::Done && !stuck.iter().any(|m| m == mind) => {
                notes.push(why);
                Reply::new(stopped.reason, stopped.detail)
            }
            Some(why) => Reply::new(Reason::Changed, why),
            None => Reply::new(stopped.reason, stopped.detail),
        };
        notes.push(view);
        reply.facts = facts;
        reply.view(notes.join("\n"))
    }

    /// Of `mind` and its descendants, those that wait for a hand their root's process has stopped running, and of its
    /// descendants, those otherwise at work. None when the host does not say so soon.
    fn kin(&mut self, mind: &str) -> (Vec<String>, Vec<String>) {
        let stopped = self
            .stopped(mind.split('.').next().unwrap_or(mind))
            .is_some();
        let Ok(minds) = self.client.api().minds(Instant::now() + GLANCE) else {
            return Default::default();
        };
        let mut kin = descendants(&minds, mind, &[]);
        kin.retain(|m| m.state != "idle");
        kin.extend(minds.iter().find(|m| m.name == mind));
        let (stuck, working): (Vec<_>, Vec<_>) =
            (kin.into_iter()).partition(|m| stopped && m.state == "waiting");
        let names = |minds: Vec<&Status>| minds.iter().map(|m| m.name.clone()).collect::<Vec<_>>();
        let working = working.into_iter().filter(|m| m.name != mind).collect();
        (names(stuck), names(working))
    }

    /// The template of `root`'s hand, if it was given one here that has stopped. Its process ran its clones' hands too.
    fn stopped(&mut self, root: &str) -> Option<String> {
        let template = self.hands.get(root)?.template.clone();
        (!self.runs(root)).then_some(template)
    }

    /// Whether `mind`'s hand runs.
    pub(crate) fn runs(&mut self, mind: &str) -> bool {
        self.hands
            .get_mut(mind)
            .is_some_and(|hand| matches!(hand.child.try_wait(), Ok(None)))
    }

    /// The minds given hands here, each with its hand, and whether that still runs.
    pub(crate) fn hands(&mut self) -> Vec<(&str, &Hand, bool)> {
        self.hands
            .iter_mut()
            .map(|(mind, hand)| {
                let runs = matches!(hand.child.try_wait(), Ok(None));
                (mind.as_str(), &*hand, runs)
            })
            .collect()
    }

    /// Stops every hand, then the host and what a hand that had died left: how many hands there were, and each of their
    /// harness sessions that may still run.
    pub(crate) fn stop(&mut self) -> (usize, Vec<String>) {
        let mut hands: Vec<Hand> = std::mem::take(&mut self.hands).into_values().collect();
        let mut children: Vec<&mut Child> = hands.iter_mut().map(|h| &mut h.child).collect();
        end(&mut children, HANDS_GRACE);
        let left: Vec<_> = hands.iter().flat_map(Hand::sessions).collect();
        let left = std::thread::scope(|scope| {
            let left = scope.spawn(|| end_sessions(&left, SESSIONS_AT_STOP));
            end(&mut [&mut self.host], HOST_GRACE);
            left.join().unwrap_or_default()
        });
        (hands.len(), left)
    }
}

/// `args` of `command`, `mind_ask` or `mind_wait`, with the least wait it takes.
fn at_once(command: &str, args: &Args) -> Args {
    let mut input = match args.to_value() {
        Value::Object(input) => input,
        _ => Map::new(),
    };
    let least = if command == "mind_ask" { 0 } else { 1000 };
    input.insert("timeout_ms".to_owned(), least.into());
    (Mensor::commands().iter().find(|spec| spec.name == command))
        .and_then(|spec| spec.check(input).ok())
        .unwrap_or_else(|| args.clone())
}

/// Where the hand working in `dir` keeps its harnesses' sessions, and its clones', each hand's in a folder of its own, as
/// `crates/mensor`'s hand puts them.
fn state(dir: &Path) -> PathBuf {
    let mut state = dir.as_os_str().to_owned();
    state.push(".clones/.state");
    PathBuf::from(state)
}

/// Runs the `stop` of each session, its program and its directory, all at once, each given `asked` to end and `within`
/// in all: those it could not make sure of. A harness's kit owns its daemon, so nothing here signals one.
fn end_sessions(
    sessions: &[(String, PathBuf)],
    (asked, within): (Duration, Duration),
) -> Vec<String> {
    let until = Instant::now() + within;
    let asked = asked.as_millis().to_string();
    std::thread::scope(|scope| {
        let stops: Vec<_> = sessions
            .iter()
            .map(|(program, session)| {
                let mut stop = Command::new(program);
                stop.arg("--dir").arg(session);
                stop.args(["stop", "--timeout", &asked]);
                let stop = scope.spawn(move || bounded(cleared(&mut stop), until));
                (session, stop)
            })
            .collect();
        stops
            .into_iter()
            .filter_map(|(session, stop)| match stop.join() {
                Ok(Ok(out)) if out.status.success() => None,
                _ => Some(session.display().to_string()),
            })
            .collect()
    })
}

/// Why the socket of a session of `harness` that a hand for `mind` working in `hands_dir` would run is too long a path,
/// if it is. A hand's sessions are in `<12 hex digits>/<harness>` of its [`state`], with its directory made absolute.
pub(crate) fn socket_too_long(hands_dir: &Path, mind: &str, harness: &str) -> Option<String> {
    let length = state(&hands_dir.join(mind)).as_os_str().len()
        + "/".len()
        + 12
        + "/".len()
        + harness.len()
        + "/sock".len();
    (length > SOCKET_MAX).then(|| {
        format!(
            "its harness {harness} would have a socket path of {length} bytes, past the {SOCKET_MAX} a hand takes"
        )
    })
}

/// A command that runs `program` through `setpriv --pdeathsig TERM`, so that the program is sent SIGTERM when this
/// thread ends, as when this daemon is killed. The kit serves every request on its main thread, which lives as long as
/// the daemon does.
fn orphan_proof(program: &str) -> Command {
    let mut command = Command::new("setpriv");
    command.args(["--pdeathsig", "TERM", "--", program]);
    command
}

/// The port the host listens on, from its log, once it says it does, by `until`.
fn listening(host: &mut Child, log: &Path, until: Instant) -> Result<u16, Problem> {
    loop {
        if let Some(port) = logged_port(log) {
            return Ok(port);
        }
        if let Ok(Some(status)) = host.try_wait() {
            return Err(Problem::error(format!(
                "the host has exited ({status}): {}",
                tail(log)
            )));
        }
        if Instant::now() >= until {
            return Err(Problem(
                Reason::Bound,
                "the host did not listen in the time given".to_owned(),
            ));
        }
        std::thread::sleep(PROBE);
    }
}

/// The port of the address `mensor serve` logged it listens on, if it has: `… serving hands and the API
/// listen=127.0.0.1:PORT …`.
fn logged_port(log: &Path) -> Option<u16> {
    let mut text = String::new();
    File::open(log)
        .ok()?
        .take(LOG_HEAD)
        .read_to_string(&mut text)
        .ok()?;
    let line = text.lines().find(|l| l.contains(SERVING))?;
    let address = line
        .split_whitespace()
        .find_map(|w| w.strip_prefix("listen="))?;
    let address: SocketAddr = address.parse().ok()?;
    address.ip().is_loopback().then_some(address.port())
}

/// Asks each of `children` to end, and kills those that have not within `grace`.
fn end(children: &mut [&mut Child], grace: Duration) {
    // A child already reaped is not signalled: its pid may be another process's now.
    for child in children.iter_mut() {
        if matches!(child.try_wait(), Ok(None)) {
            let _ = kill_process(Pid::from_child(child), Signal::TERM);
        }
    }
    let until = Instant::now() + grace;
    while children
        .iter_mut()
        .any(|c| matches!(c.try_wait(), Ok(None)))
        && Instant::now() < until
    {
        std::thread::sleep(PROBE);
    }
    for child in children.iter_mut() {
        if matches!(child.try_wait(), Ok(None)) {
            let _ = child.kill();
        }
        let _ = child.wait();
    }
}

/// Whether `harness`'s sessions act on something that exists once: it may be cloned though they do, or its own
/// `schema`, under its policy, does not say they are `independent`, or is not read by `until`. The error says why it
/// gave none.
pub(crate) fn shared(harness: &HarnessUse, until: Instant) -> Result<bool, String> {
    if harness.share {
        return Ok(true);
    }
    let mut schema = Command::new(&harness.path);
    if let Some(policy) = &harness.policy {
        schema.args(["--policy", policy]);
    }
    schema.arg("schema");
    let failed = |why: &str| format!("the harness {} ({}): {why}", harness.name, harness.path);
    let out = match bounded(cleared(&mut schema), until) {
        Ok(out) => out,
        Err(None) => return Ok(true),
        Err(Some(why)) => return Err(failed(&why)),
    };
    if !out.status.success() {
        return Err(failed(&line_of(&String::from_utf8_lossy(&out.stderr), 600)));
    }
    let said: Option<Value> = serde_json::from_slice(&out.stdout).ok();
    Ok(said.is_none_or(|s| s["sessions"] != "independent"))
}

/// What `command` printed, the first `OUTPUT_MAX` bytes of each stream, and how it ended, once it ends by `until`:
/// `Err(None)` if it had not, and is killed, or why it could not run. Its streams are read as it writes them, on
/// threads of their own, so a command that writes more than a pipe holds still ends.
pub(crate) fn bounded(command: &mut Command, until: Instant) -> Result<Output, Option<String>> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| Some(format!("could not start: {e}")))?;
    let read = |pipe: Option<Box<dyn Read + Send>>| {
        let (send, receive) = std::sync::mpsc::sync_channel(1);
        std::thread::spawn(move || {
            let mut kept = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = (&mut pipe).take(OUTPUT_MAX).read_to_end(&mut kept);
                let _ = std::io::copy(&mut pipe, &mut std::io::sink());
            }
            let _ = send.send(kept);
        });
        receive
    };
    let stdout = read(
        child
            .stdout
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let stderr = read(
        child
            .stderr
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let killed = |child: &mut Child| {
        let _ = child.kill();
        let _ = child.wait();
        Err(None)
    };
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < until => std::thread::sleep(PROBE),
            Ok(None) => return killed(&mut child),
            Err(e) => return Err(Some(e.to_string())),
        }
    };
    let left = || until.saturating_duration_since(Instant::now());
    // A command that left a process holding its streams is past its time once `until` is.
    match (stdout.recv_timeout(left()), stderr.recv_timeout(left())) {
        (Ok(stdout), Ok(stderr)) => Ok(Output {
            status,
            stdout,
            stderr,
        }),
        _ => Err(None),
    }
}

/// `command` without any credential, or any model's address, of this process's environment.
fn cleared(command: &mut Command) -> &mut Command {
    for name in CREDENTIALS {
        command.env_remove(name);
    }
    command
}

/// Starts `command`, its output appended to `log`.
fn spawn(command: &mut Command, log: &Path, program: &str) -> Result<Child, Problem> {
    let open = || {
        File::options()
            .create(true)
            .append(true)
            .open(log)
            .map_err(|e| Problem::error(format!("cannot open {}: {e}", log.display())))
    };
    command
        .stdin(Stdio::null())
        .stdout(open()?)
        .stderr(open()?)
        .spawn()
        .map_err(|e| {
            Problem::error(format!(
                "{program} could not start through setpriv (util-linux): {e}"
            ))
        })
}

/// The end of the log at `path`, its last few lines on one line.
fn tail(path: &Path) -> String {
    let mut text = String::new();
    if let Ok(mut file) = File::open(path) {
        let length = file.metadata().map_or(0, |m| m.len());
        let _ = file.seek(SeekFrom::Start(length.saturating_sub(LOG_TAIL)));
        let mut bytes = Vec::new();
        let _ = file.take(LOG_TAIL).read_to_end(&mut bytes);
        let read = String::from_utf8_lossy(&bytes);
        let lines: Vec<&str> = read.lines().filter(|l| !l.trim().is_empty()).collect();
        for line in &lines[lines.len().saturating_sub(3)..] {
            let _ = write!(text, "{} ", line.trim());
        }
    }
    let text = line_of(&text, 600);
    if text.is_empty() {
        "it said nothing".to_owned()
    } else {
        text
    }
}
