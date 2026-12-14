//! Running hands: the flags, and the hands they describe.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use clap::Args;
use mensor_hand::{Capabilities, Core, Limits};
use mensor_hand_host::capabilities::{
    Cloning, Commands, Disk, Files, Harness, Launch, Spawn, Started, copies, remove_tree, stop_all,
};
use mensor_hand_host::{BoxFuture, Config, Dial, Ended, Error, Handle, WebSocket, boot};
use mensor_protocol::Name;
use serde_json::Value;
use tokio::sync::watch;

use crate::{CREDENTIALS, stopped, token};

/// A hand that dials a mind's host.
#[derive(Args)]
pub struct Hand {
    /// Where hands attach on the mind's host.
    #[arg(long, default_value = "ws://127.0.0.1:7878/v1/attach")]
    url: String,
    /// The mind this hand joins. A name its host does not know starts one.
    #[arg(long)]
    mind: Name,
    /// This hand's name in its mind.
    #[arg(long = "hand")]
    name: Name,
    #[command(flatten)]
    does: Does,
}

/// What a hand can do, and where.
#[derive(Args, Clone)]
pub struct Does {
    /// The directory commands run in and relative paths start from.
    #[arg(long, default_value = ".")]
    dir: PathBuf,
    /// Where the hand's clones are made: a directory per mind, and in it a
    /// copy per clone. `<dir>.clones` unless set. Clones run in this
    /// process, and starting it again starts one on each copy.
    #[arg(long)]
    clones: Option<PathBuf>,
    /// What the hand can do: `commands`, `files` and `clone`. `''` is
    /// none of them, for a hand that only offers harnesses.
    #[arg(long, value_delimiter = ',', default_value = "commands,files,clone")]
    capabilities: Vec<String>,
    /// A harness to offer, as `NAME=PATH`: a capability named NAME whose
    /// operations are the commands of the program at PATH, a harness after
    /// harness-kit's contract. Repeat it for more.
    #[arg(long = "harness", value_name = "NAME=PATH")]
    harnesses: Vec<String>,
    /// The policy a harness's session runs under, as `NAME=JSON` or
    /// `NAME=@FILE`: a JSON object, such as an allow list. Its daemon is
    /// started under it and keeps it, and a request can only narrow it.
    #[arg(long = "harness-policy", value_name = "NAME=JSON|@FILE")]
    harness_policies: Vec<String>,
    /// Where a harness keeps its session, as `NAME=DIR`, relative to
    /// `--dir`. Unless set, and always for a clone, a folder of the
    /// hand's own: `<clones>/.state/<ID>/NAME`, where ID names its
    /// directory.
    #[arg(long = "harness-dir", value_name = "NAME=DIR")]
    harness_dirs: Vec<String>,
    /// Variables of this process a harness is given besides the few every
    /// harness is, as `NAME=VAR[,VAR…]`. The hand's token and model keys
    /// are never given.
    #[arg(long = "harness-env", value_name = "NAME=VAR[,VAR…]")]
    harness_envs: Vec<String>,
    /// A harness whose sessions are shared, such as one screen, that the
    /// hand may still be cloned with: each clone then drives the same
    /// thing. Without it such a hand refuses to be cloned.
    #[arg(long = "harness-share", value_name = "NAME")]
    harness_shares: Vec<String>,
    /// Whether this is a clone's, working in a copy.
    #[arg(skip)]
    clone: bool,
    /// Each harness's schema, by program and policy, read once for the
    /// hand and its clones.
    #[arg(skip)]
    schemas: Arc<Mutex<BTreeMap<(PathBuf, String), Value>>>,
}

/// One `--harness`, with its policy, session directory and variables, and
/// whether it may be shared.
struct HarnessFlag {
    name: String,
    program: PathBuf,
    policy: Option<Value>,
    dir: Option<PathBuf>,
    passed: Vec<String>,
    share: bool,
}

impl Does {
    /// A hand that works in `dir`, can do `capabilities`, and makes its
    /// clones in `clones`, or beside `dir` when that is `None`.
    pub fn new(dir: impl Into<PathBuf>, clones: Option<PathBuf>, capabilities: &[&str]) -> Self {
        Self {
            dir: dir.into(),
            clones,
            capabilities: capabilities.iter().map(|&name| name.to_owned()).collect(),
            harnesses: Vec::new(),
            harness_policies: Vec::new(),
            harness_dirs: Vec::new(),
            harness_envs: Vec::new(),
            harness_shares: Vec::new(),
            clone: false,
            schemas: Arc::default(),
        }
    }

    /// The directory the hand works in, made absolute.
    pub fn dir(&self) -> Result<PathBuf, String> {
        std::fs::canonicalize(&self.dir)
            .map_err(|error| format!("{} cannot be used: {error}", self.dir.display()))
    }

    /// Where the hand's clones are made, as an absolute path.
    pub fn clones(&self) -> Result<PathBuf, String> {
        if let Some(clones) = &self.clones {
            return std::path::absolute(clones)
                .map_err(|error| format!("{} cannot be used: {error}", clones.display()));
        }
        let dir = self.dir()?;
        Ok(match dir.file_name() {
            Some(name) => {
                let mut name = name.to_os_string();
                name.push(".clones");
                dir.with_file_name(name)
            }
            None => dir.join(".clones"),
        })
    }

    /// The private folder the sessions of this hand's harnesses live in,
    /// unless `--harness-dir` says otherwise: `<clones>/.state/<ID>`, where
    /// ID names the hand's directory, so each clone has its own. It is out
    /// of the directory, so never copied into a clone, and short, for the
    /// sockets in it.
    pub fn state(&self) -> Result<PathBuf, String> {
        let dir = self.dir()?;
        // FNV-1a: the same folder for the same directory, run after run.
        let id = dir
            .as_os_str()
            .as_encoded_bytes()
            .iter()
            .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
                (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
            });
        Ok(self
            .clones()?
            .join(".state")
            .join(format!("{:012x}", id >> 16)))
    }

    /// Asks each session in a clone's `state` folder to end, with the
    /// harness of its name, working in its `copy`: true once every one has.
    /// A session whose harness the hand no longer has cannot be asked.
    fn stop_left(&self, state: &std::path::Path, copy: &std::path::Path) -> bool {
        let Ok(flags) = self.harness_flags() else {
            return false;
        };
        let Ok(sessions) = std::fs::read_dir(state) else {
            return !state.exists();
        };
        let workspace = if copy.is_dir() {
            copy.to_owned()
        } else {
            match self.dir() {
                Ok(dir) => dir,
                Err(_) => return false,
            }
        };
        let mut ended = true;
        for session in sessions.flatten() {
            let name = session.file_name();
            let Some(flag) = flags.iter().find(|flag| *flag.name == *name) else {
                tracing::warn!(session = %session.path().display(), "no harness of the hand runs this session");
                ended = false;
                continue;
            };
            let launch = Launch::new(&flag.program, &session.path(), &workspace, &flag.passed)
                .policy(flag.policy.clone());
            ended &= launch.is_ok_and(|launch| launch.stop_blocking());
        }
        ended
    }

    /// The capabilities asked for, and the harnesses among them, which the
    /// hand stops as it ends. A harness built here owns no session: only a
    /// request sent through it makes one the hand's, so a hand that fails
    /// to start, or never drives it, touches none. `clone` starts each clone through `spawn`, and is
    /// left out while a harness's sessions are shared and not let be, so
    /// the mind offers neither `fork` nor `clone_hand` with this hand.
    ///
    /// # Errors
    ///
    /// Why the hand cannot start, as a clone's when a harness it would
    /// share is not let be shared.
    pub fn capabilities(
        &self,
        spawn: &Arc<dyn Spawn>,
    ) -> Result<(Capabilities, Vec<Harness>), String> {
        let dir = self.dir()?;
        let mut harnesses = Vec::new();
        let mut shared = Vec::new();
        let flags = self.harness_flags()?;
        // Made only for a hand with a session to keep in it.
        let state = if flags.iter().any(|flag| flag.dir.is_none()) {
            let state = self.state()?;
            private(&state)
                .map_err(|error| format!("{} cannot be used: {error}", state.display()))?;
            state
        } else {
            PathBuf::new()
        };
        for flag in flags {
            let session = flag
                .dir
                .as_ref()
                .map_or_else(|| state.join(&flag.name), |session| dir.join(session));
            let launch = Launch::new(&flag.program, &session, &dir, &flag.passed)
                .policy(flag.policy.clone())
                .map_err(|error| format!("--harness-policy {}: {error}", flag.name))?;
            let schema = self.schema(&flag, &launch)?;
            let harness = Harness::new(&flag.name, launch, &schema)?;
            if harness.shared() && !flag.share {
                shared.push(flag.name.clone());
            }
            harnesses.push(harness);
        }
        let unshared = format!(
            "the sessions of harness {} are shared, so a clone would drive the same thing; \
             --harness-share {} lets it",
            shared.join(", "),
            shared.join(" --harness-share ")
        );
        if self.clone && !shared.is_empty() {
            return Err(format!("a clone cannot start: {unshared}"));
        }
        let mut capabilities = Capabilities::new();
        for capability in self.capabilities.iter().filter(|name| !name.is_empty()) {
            capabilities = match capability.as_str() {
                "commands" => capabilities.with(Commands::new(&dir).hide(CREDENTIALS)),
                "files" => capabilities.with(Files::new(Disk::new(&dir))),
                "clone" if !shared.is_empty() => {
                    tracing::info!("the hand cannot be cloned: {unshared}");
                    capabilities
                }
                "clone" => capabilities.with(Cloning::new(&dir, self.clones()?, Arc::clone(spawn))),
                other => return Err(format!("this hand has no capability named {other}")),
            };
        }
        for harness in &harnesses {
            capabilities = capabilities.with(harness.clone());
        }
        Ok((capabilities, harnesses))
    }

    /// The `--harness` flags, each with its policy and directory.
    fn harness_flags(&self) -> Result<Vec<HarnessFlag>, String> {
        let split = |flag: &str, value: &str| -> Result<(String, String), String> {
            let (name, rest) = value
                .split_once('=')
                .ok_or_else(|| format!("--{flag} {value} is not NAME=…"))?;
            Name::new(name).map_err(|error| format!("--{flag} {value}: {error}"))?;
            Ok((name.to_owned(), rest.to_owned()))
        };
        let mut flags: Vec<HarnessFlag> = Vec::new();
        for value in &self.harnesses {
            let (name, program) = split("harness", value)?;
            let taken = ["commands", "files", "clone"].contains(&name.as_str())
                || flags.iter().any(|flag| flag.name == name);
            if taken {
                return Err(format!("--harness {name} names a capability twice"));
            }
            let program = std::fs::canonicalize(&program)
                .map_err(|error| format!("--harness {name}: {program} cannot be used: {error}"))?;
            flags.push(HarnessFlag {
                name,
                program,
                policy: None,
                dir: None,
                passed: Vec::new(),
                share: false,
            });
        }
        let find = |flag: &str, name: &str| {
            flags
                .iter()
                .position(|known| known.name == name)
                .ok_or_else(|| format!("--{flag} {name}=… names no --harness"))
        };
        let mut policies = Vec::new();
        for value in &self.harness_policies {
            let (name, policy) = split("harness-policy", value)?;
            let text = match policy.strip_prefix('@') {
                Some(file) => std::fs::read_to_string(file)
                    .map_err(|error| format!("--harness-policy {name}: {file}: {error}"))?,
                None => policy,
            };
            let policy: Value = serde_json::from_str(&text)
                .map_err(|error| format!("--harness-policy {name} is not JSON: {error}"))?;
            policies.push((find("harness-policy", &name)?, policy));
        }
        let mut envs = Vec::new();
        let mut dirs = Vec::new();
        for value in &self.harness_dirs {
            let (name, dir) = split("harness-dir", value)?;
            dirs.push((find("harness-dir", &name)?, PathBuf::from(dir)));
        }
        for value in &self.harness_envs {
            let (name, vars) = split("harness-env", value)?;
            let at = find("harness-env", &name)?;
            for var in vars.split(',') {
                if var.is_empty() || var.contains('=') {
                    return Err(format!("--harness-env {name}: {var:?} names no variable"));
                }
                if CREDENTIALS.contains(&var) {
                    return Err(format!(
                        "--harness-env {name}: {var} is the hand's own, and no harness is given it"
                    ));
                }
                envs.push((at, var.to_owned()));
            }
        }
        let mut shares = Vec::new();
        for name in &self.harness_shares {
            shares.push(find("harness-share", name)?);
        }
        for (at, policy) in policies {
            if flags[at].policy.replace(policy).is_some() {
                return Err(format!(
                    "--harness-policy {} is given twice",
                    flags[at].name
                ));
            }
        }
        for (at, dir) in dirs {
            if flags[at].dir.replace(dir).is_some() {
                return Err(format!("--harness-dir {} is given twice", flags[at].name));
            }
        }
        for (at, var) in envs {
            flags[at].passed.push(var);
        }
        for at in shares {
            flags[at].share = true;
        }
        Ok(flags)
    }

    /// The schema `launch` reads of the harness `flag` names, read the
    /// first time it is asked for under its policy.
    fn schema(&self, flag: &HarnessFlag, launch: &Launch) -> Result<Value, String> {
        let key = (
            flag.program.clone(),
            flag.policy
                .as_ref()
                .map(Value::to_string)
                .unwrap_or_default(),
        );
        let mut schemas = self.schemas.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(schema) = schemas.get(&key) {
            return Ok(schema.clone());
        }
        let schema = launch
            .schema()
            .map_err(|error| format!("harness {}: {error}", flag.name))?;
        schemas.insert(key, schema.clone());
        Ok(schema)
    }

    /// The same, for a clone working in `dir`: its clones go where this
    /// hand's do.
    pub fn of_clone(&self, dir: PathBuf) -> Result<Self, String> {
        Ok(Self {
            dir,
            clones: Some(self.clones()?),
            capabilities: self.capabilities.clone(),
            harnesses: self.harnesses.clone(),
            harness_policies: self.harness_policies.clone(),
            // A clone's sessions are its own, in its state folder.
            harness_dirs: Vec::new(),
            harness_envs: self.harness_envs.clone(),
            harness_shares: self.harness_shares.clone(),
            clone: true,
            schemas: Arc::clone(&self.schemas),
        })
    }
}

/// Runs a hand that dials a mind's host, and its clones, until every one
/// has ended or the process is asked to stop.
pub async fn run(hand: Hand) -> Result<(), String> {
    let dial = WebSocket::new(hand.url).token(token());
    let hands = Hands::new(dial, hand.does);
    hands.start(hand.mind, hand.name)?;
    tokio::select! {
        ended = hands.ended() => ended,
        () = stopped() => {
            hands.stop();
            hands.ended().await
        }
    }
}

/// The hands one process runs: one on a directory, and every clone made
/// from it, each on a task of its own.
///
/// A clone works in a copy of its original's directory, kept under the
/// clones directory as `<clones>/<mind>/<hand>.<code>`. The copies are what
/// the clones are: [`Hands::start`] starts a hand on each copy whose mind
/// shares the root of the one it starts, and a copy is removed once its
/// mind lets its clone go. Any other copy is kept: one whose clone is
/// stopped starts again, and one whose clone gave up on its mind is left
/// for whoever runs the hands to look at.
#[derive(Clone)]
pub struct Hands {
    inner: Arc<Inner>,
}

struct Inner {
    dial: Arc<dyn Dial>,
    does: Does,
    running: Mutex<Running>,
    next: AtomicU64,
    /// How many hands run.
    count: watch::Sender<usize>,
    /// How the first hand started ended, once it has.
    first: Mutex<Option<Result<(), String>>>,
    /// Held while the leftovers' record is read or written.
    leftovers: Mutex<()>,
}

#[derive(Default)]
struct Running {
    /// Each hand that runs, by a number of its own.
    hands: BTreeMap<u64, Handle>,
    /// Whether the hands were told to stop: a clone started after that is
    /// stopped at once.
    stopping: bool,
}

impl Hands {
    /// Hands that reach their minds through `dial`, and do what `does`
    /// says: the one started works in its directory, and each clone in a
    /// copy of it.
    pub fn new(dial: impl Dial + 'static, does: Does) -> Self {
        Self {
            inner: Arc::new(Inner {
                dial: Arc::new(dial),
                does,
                running: Mutex::default(),
                next: AtomicU64::new(0),
                count: watch::Sender::new(0),
                first: Mutex::default(),
                leftovers: Mutex::default(),
            }),
        }
    }

    /// Starts the hand `hand` of the mind `mind` in the directory, then one
    /// on each copy a clone of a mind of the same root left.
    ///
    /// Before anything else it asks again the sessions of each clone left
    /// over, whose stop failed, to end, and removes its folders once they
    /// have; a copy still left over is not started.
    pub fn start(&self, mind: Name, hand: Name) -> Result<(), String> {
        let does = &self.inner.does;
        let clones = does.clones()?;
        let left = self.inner.retry_leftovers();
        let mut found = copies(&clones, mind.root())
            .map_err(|error| format!("{} cannot be read: {error}", clones.display()))?;
        found.retain(|copy| !left.contains(&copy.dir));
        self.run(mind, hand, does, None)?;
        for copy in found {
            tracing::info!(mind = %copy.mind, hand = %copy.hand, dir = %copy.dir.display(), "a clone starts again");
            // The hand runs whatever a copy cannot, such as one whose
            // harness is no longer let be shared; the copy is kept.
            let started = does.of_clone(copy.dir.clone()).and_then(|of_clone| {
                self.run(
                    copy.mind.clone(),
                    copy.hand.clone(),
                    &of_clone,
                    Some(copy.dir),
                )
            });
            if let Err(error) = started {
                tracing::warn!(mind = %copy.mind, hand = %copy.hand, %error, "a clone could not start again");
            }
        }
        Ok(())
    }

    /// Stops every hand, and every clone started from now on. A clone's
    /// copy is kept.
    pub fn stop(&self) {
        let mut running = self.inner.running();
        running.stopping = true;
        for handle in running.hands.values() {
            handle.stop();
        }
    }

    /// Waits until every hand has ended, and says how the first one
    /// started did.
    pub async fn ended(&self) -> Result<(), String> {
        let mut count = self.inner.count.subscribe();
        let _ = count.wait_for(|count| *count == 0).await;
        let first = self
            .inner
            .first
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        first.clone().unwrap_or(Ok(()))
    }

    /// Starts one hand doing what `does` says. `copy` is the copy a clone
    /// works in, removed, with the clone's state, once its mind lets it go.
    /// What it returns says when the hand has ended, its sessions stopped.
    fn run(
        &self,
        mind: Name,
        hand: Name,
        does: &Does,
        copy: Option<PathBuf>,
    ) -> Result<(Handle, watch::Receiver<Option<bool>>), String> {
        let spawn: Arc<dyn Spawn> = Arc::new(self.clone());
        let (capabilities, sessions) = does.capabilities(&spawn)?;
        let state = copy.as_ref().and_then(|_| does.state().ok());
        let (done, ended_rx) = watch::channel(None);
        let core = Core::new(mind.clone(), hand.clone(), boot(), Limits::default());
        let config = Config::over(Arc::clone(&self.inner.dial), capabilities);
        let (handle, task) = mensor_hand_host::start(core, config);
        let id = self.inner.next.fetch_add(1, Ordering::Relaxed);
        {
            let mut running = self.inner.running();
            if running.stopping {
                handle.stop();
            }
            running.hands.insert(id, handle.clone());
        }
        self.inner.count.send_modify(|count| *count += 1);
        let inner = Arc::clone(&self.inner);
        tokio::spawn(async move {
            let ended = task.await.unwrap_or_else(|error| {
                Err(Error::Config(format!("the hand's task failed: {error}")))
            });
            match &ended {
                Ok(how) => tracing::info!(%mind, %hand, ?how, "a hand ended"),
                Err(error) => tracing::warn!(%mind, %hand, %error, "a hand ended"),
            }
            // Each session the hand drove ends before the copy it works in,
            // and the state its socket is in, can go, and before the process
            // may exit.
            let ended_all = stop_all(&sessions).await;
            // A clone its mind let go is done with its copy and its state,
            // once its sessions have ended; else both are left over, for the
            // next start to stop again. Any other clone keeps them: one that
            // gave up on its mind may have dialled the wrong host, and its
            // child's work is in it.
            if let Some(copy) = copy.filter(|_| matches!(ended, Ok(Ended::Released))) {
                if ended_all {
                    let removed = tokio::task::spawn_blocking(move || {
                        remove_tree(&copy)?;
                        state.map_or(Ok(()), |state| remove_tree(&state))
                    })
                    .await;
                    if let Ok(Err(error)) = removed {
                        tracing::warn!(%mind, %hand, %error, "a clone's copy could not be removed");
                    }
                } else if let Some(state) = state {
                    inner.leave(state, copy);
                }
            }
            inner.running().hands.remove(&id);
            if id == 0 {
                *inner.first.lock().unwrap_or_else(PoisonError::into_inner) =
                    Some(ended.map(|_| ()).map_err(|error| error.to_string()));
            }
            let _ = done.send(Some(ended_all));
            inner.count.send_modify(|count| *count -= 1);
        });
        Ok((handle, ended_rx))
    }
}

impl Inner {
    fn running(&self) -> std::sync::MutexGuard<'_, Running> {
        self.running.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Spawn for Hands {
    fn spawn(
        &self,
        mind: Name,
        hand: Name,
        dir: PathBuf,
    ) -> BoxFuture<'_, Result<Box<dyn Started>, String>> {
        Box::pin(async move {
            let does = self.inner.does.of_clone(dir.clone())?;
            let state = does.state().ok();
            let (handle, ended) = self.run(mind.clone(), hand.clone(), &does, Some(dir.clone()))?;
            tracing::info!(%mind, %hand, "a clone was started");
            Ok(Box::new(Spawned {
                handle,
                ended,
                state,
                copy: dir,
                inner: Arc::clone(&self.inner),
            }) as Box<dyn Started>)
        })
    }
}

/// How long a clone being undone may take to end, its harnesses' sessions
/// stopped: their stop, and room.
const UNDONE: Duration = Duration::from_secs(12);

/// A clone a [`Hands`] started.
struct Spawned {
    handle: Handle,
    /// Once the hand has ended, whether every session it drove ended too.
    ended: watch::Receiver<Option<bool>>,
    /// The clone's state, its sessions' folders.
    state: Option<PathBuf>,
    /// The copy it works in.
    copy: PathBuf,
    inner: Arc<Inner>,
}

impl Started for Spawned {
    /// Stops the clone, waits for it to end, then removes its state, and
    /// says its copy may go. If a session it drove may not have ended, its
    /// state and copy are left over instead, for the next start.
    fn stop(self: Box<Self>) -> BoxFuture<'static, bool> {
        let Self {
            handle,
            mut ended,
            state,
            copy,
            inner,
        } = *self;
        Box::pin(async move {
            handle.stop();
            let waited = tokio::time::timeout(UNDONE, ended.wait_for(Option::is_some))
                .await
                .ok()
                .and_then(Result::ok)
                .map(|ended| (*ended).unwrap_or(false));
            let ended_all = waited.unwrap_or_else(|| {
                tracing::warn!("a clone being undone did not end in time");
                false
            });
            match state {
                Some(state) if ended_all => {
                    let _ = tokio::task::spawn_blocking(move || remove_tree(&state)).await;
                    true
                }
                Some(state) => {
                    inner.leave(state, copy);
                    false
                }
                None => ended_all,
            }
        })
    }
}

/// The record of clones left over: `<clones>/.state/leftovers.json`.
fn leftovers(clones: &std::path::Path) -> PathBuf {
    clones.join(".state").join("leftovers.json")
}

/// What the record at `file` lists: each clone's state and copy.
fn read_leftovers(file: &std::path::Path) -> Vec<(PathBuf, PathBuf)> {
    let Ok(text) = std::fs::read_to_string(file) else {
        return Vec::new();
    };
    let listed: Vec<Value> = serde_json::from_str(&text).unwrap_or_default();
    listed
        .iter()
        .filter_map(|left| {
            let path = |key| left.get(key).and_then(Value::as_str).map(PathBuf::from);
            Some((path("state")?, path("copy")?))
        })
        .collect()
}

/// Writes `left` as the record at `file`, or removes it when none is.
fn write_leftovers(file: &std::path::Path, left: &[(PathBuf, PathBuf)]) -> std::io::Result<()> {
    if left.is_empty() {
        return match std::fs::remove_file(file) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        };
    }
    let listed: Vec<Value> = left
        .iter()
        .map(|(state, copy)| {
            serde_json::json!({
                "state": state.to_string_lossy(),
                "copy": copy.to_string_lossy(),
            })
        })
        .collect();
    if let Some(folder) = file.parent() {
        private(folder)?;
    }
    let part = file.with_extension("json.part");
    std::fs::write(&part, Value::Array(listed).to_string())?;
    std::fs::rename(part, file)
}

impl Inner {
    /// Leaves a clone's `state` and `copy` be, because a session it drove
    /// may not have ended, and records them for the next start.
    fn leave(&self, state: PathBuf, copy: PathBuf) {
        tracing::warn!(
            state = %state.display(),
            copy = %copy.display(),
            "a clone's session may not have ended: its state and copy are kept, and the next start stops it again"
        );
        let Ok(clones) = self.does.clones() else {
            return;
        };
        let _held = self
            .leftovers
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let file = leftovers(&clones);
        let mut left = read_leftovers(&file);
        if !left.iter().any(|(known, _)| *known == state) {
            left.push((state, copy));
        }
        if let Err(error) = write_leftovers(&file, &left) {
            tracing::warn!(file = %file.display(), %error, "the leftovers could not be recorded");
        }
    }

    /// Asks the sessions of each clone left over to end again, and removes
    /// its state and copy once every one has. Returns the copies still left
    /// over.
    fn retry_leftovers(&self) -> Vec<PathBuf> {
        let Ok(clones) = self.does.clones() else {
            return Vec::new();
        };
        let _held = self
            .leftovers
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let file = leftovers(&clones);
        let mut left = read_leftovers(&file);
        if left.is_empty() {
            return Vec::new();
        }
        left.retain(|(state, copy)| {
            if self.does.stop_left(state, copy) {
                let _ = remove_tree(copy);
                let _ = remove_tree(state);
                tracing::info!(copy = %copy.display(), "a clone left over was stopped and removed");
                false
            } else {
                tracing::warn!(
                    state = %state.display(),
                    copy = %copy.display(),
                    "a clone left over could still not be stopped, and is kept"
                );
                true
            }
        });
        if let Err(error) = write_leftovers(&file, &left) {
            tracing::warn!(file = %file.display(), %error, "the leftovers could not be recorded");
        }
        left.into_iter().map(|(_, copy)| copy).collect()
    }
}

/// Makes `path` a folder only its owner reaches, mode 0700, its parent
/// `.state` too.
fn private(path: &std::path::Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    let mut folders = Vec::from_iter(path.parent());
    folders.push(path);
    for folder in folders {
        if let Some(parent) = folder.parent() {
            std::fs::create_dir_all(parent)?;
        }
        match std::fs::DirBuilder::new().mode(0o700).create(folder) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                if !std::fs::symlink_metadata(folder)?.is_dir() {
                    return Err(std::io::Error::other("it is not a folder"));
                }
                std::fs::set_permissions(folder, std::fs::Permissions::from_mode(0o700))?;
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn does(flags: &[(&str, &str)]) -> Does {
        let mut does = Does::new(".", None, &[]);
        for (flag, value) in flags {
            let list = match *flag {
                "harness" => &mut does.harnesses,
                "harness-policy" => &mut does.harness_policies,
                "harness-env" => &mut does.harness_envs,
                "harness-share" => &mut does.harness_shares,
                _ => &mut does.harness_dirs,
            };
            list.push((*value).to_owned());
        }
        does
    }

    fn refused(flags: &[(&str, &str)]) -> String {
        match does(flags).harness_flags() {
            Ok(_) => panic!("{flags:?} was taken"),
            Err(error) => error,
        }
    }

    #[test]
    fn each_harness_takes_its_policy_and_directory() {
        let dir = tempfile::tempdir().unwrap();
        let policy = dir.path().join("policy.json");
        std::fs::write(&policy, r#"{"deny": ["x"]}"#).unwrap();
        let flags = does(&[
            ("harness", "a=/bin/sh"),
            ("harness", "b=/bin/sh"),
            ("harness-policy", r#"a={"allow": []}"#),
            ("harness-policy", &format!("b=@{}", policy.display())),
            ("harness-dir", "b=/run/b"),
            ("harness-env", "b=CHROMIUM_BIN,LD_LIBRARY_PATH"),
            ("harness-share", "a"),
        ])
        .harness_flags()
        .unwrap();
        assert_eq!(flags[0].policy, Some(serde_json::json!({"allow": []})));
        assert_eq!(flags[0].dir, None);
        assert!(flags[0].passed.is_empty() && flags[0].share);
        assert_eq!(flags[1].policy, Some(serde_json::json!({"deny": ["x"]})));
        assert_eq!(flags[1].dir, Some(PathBuf::from("/run/b")));
        assert_eq!(flags[1].passed, ["CHROMIUM_BIN", "LD_LIBRARY_PATH"]);
        assert!(!flags[1].share);
    }

    #[test]
    fn a_flag_that_does_not_fit_is_refused() {
        assert!(refused(&[("harness", "a")]).contains("NAME="));
        assert!(refused(&[("harness", ".a=/bin/sh")]).contains("letter or digit"));
        assert!(refused(&[("harness", "files=/bin/sh")]).contains("twice"));
        assert!(refused(&[("harness", "a=/bin/sh"), ("harness", "a=/bin/sh")]).contains("twice"));
        assert!(refused(&[("harness", "a=/no/such")]).contains("cannot be used"));
        assert!(refused(&[("harness-policy", "a={}")]).contains("no --harness"));
        assert!(
            refused(&[("harness", "a=/bin/sh"), ("harness-policy", "a={")]).contains("not JSON")
        );
        assert!(
            refused(&[
                ("harness", "a=/bin/sh"),
                ("harness-dir", "a=x"),
                ("harness-dir", "a=y"),
            ])
            .contains("twice")
        );
        assert!(refused(&[("harness-share", "a")]).contains("no --harness"));
        assert!(refused(&[("harness-env", "a=X")]).contains("no --harness"));
        let env = |vars: &str| {
            refused(&[
                ("harness", "a=/bin/sh"),
                ("harness-env", &format!("a={vars}")),
            ])
        };
        assert!(env("MENSOR_TOKEN").contains("the hand's own"));
        assert!(env("PATH,OPENAI_API_KEY").contains("the hand's own"));
        assert!(env("A=1").contains("names no variable"));
        assert!(env("").contains("names no variable"));
    }

    #[test]
    fn a_clone_keeps_its_harnesses_and_its_own_sessions() {
        let original = does(&[("harness", "a=/bin/sh"), ("harness-dir", "a=/run/a")]);
        let clone = original.of_clone(PathBuf::from("/tmp")).unwrap();
        assert_eq!(clone.harnesses, original.harnesses);
        assert!(clone.harness_dirs.is_empty());
        assert!(clone.clone && !original.clone);
        assert!(Arc::ptr_eq(&clone.schemas, &original.schemas));
    }

    /// Starts nothing.
    struct NoSpawn;

    impl Spawn for NoSpawn {
        fn spawn(
            &self,
            _: Name,
            _: Name,
            _: PathBuf,
        ) -> mensor_hand_host::BoxFuture<'_, Result<Box<dyn Started>, String>> {
            Box::pin(async { Err("no".to_owned()) })
        }
    }

    /// A hand in a fresh directory with the harness `a`, whose schema
    /// says `sessions`, and `flags` besides.
    fn with_harness(sessions: &str, flags: &[(&str, &str)]) -> (tempfile::TempDir, Does) {
        let root = tempfile::tempdir().unwrap();
        let program = root.path().join("harness");
        let schema = serde_json::json!({
            "commands": [{"name": "look"}],
            "sessions": sessions,
        });
        let fake = format!(
            r#"#!/bin/sh
here=$(dirname "$0")
printf '%s\n' "$*" >> "$here/calls"
printf '%s\n' "$PWD" >> "$here/places"
case "$*" in
  *schema) printf '%s' '{schema}' ;;
  *" stop --timeout 5000") [ -e "$here/stubborn" ] && exit 1 ;;
esac
exit 0
"#
        );
        std::fs::write(&program, fake).unwrap();
        std::fs::set_permissions(
            &program,
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .unwrap();
        let work = root.path().join("work");
        std::fs::create_dir(&work).unwrap();
        let mut does = Does::new(&work, None, &["clone"]);
        does.harnesses.push(format!("a={}", program.display()));
        for (flag, value) in flags {
            match *flag {
                "harness-share" => does.harness_shares.push((*value).to_owned()),
                "capabilities" => does.capabilities.push((*value).to_owned()),
                _ => does.harness_dirs.push((*value).to_owned()),
            }
        }
        (root, does)
    }

    fn calls(root: &tempfile::TempDir) -> Vec<String> {
        std::fs::read_to_string(root.path().join("calls"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn capabilities(does: &Does) -> (Capabilities, Vec<Harness>) {
        let spawn: Arc<dyn Spawn> = Arc::new(NoSpawn);
        does.capabilities(&spawn).unwrap()
    }

    #[test]
    fn a_hand_whose_harness_shares_its_sessions_cannot_clone() {
        let (root, does) = with_harness("shared", &[]);
        let (capabilities, sessions) = capabilities(&does);
        assert_eq!(sessions.len(), 1);
        assert!(capabilities.get("clone").is_none());
        assert!(capabilities.get("a").is_some());
        // A copy left from before is not started with it.
        let copy = root.path().join("copy");
        std::fs::create_dir(&copy).unwrap();
        let spawn: Arc<dyn Spawn> = Arc::new(NoSpawn);
        let refused = does.of_clone(copy).unwrap().capabilities(&spawn);
        assert!(refused.unwrap_err().contains("--harness-share a"));
    }

    #[test]
    fn a_hand_whose_harness_may_share_or_is_independent_can_clone() {
        for (sessions, flags) in [
            ("shared", &[("harness-share", "a")][..]),
            ("independent", &[][..]),
        ] {
            let (_root, does) = with_harness(sessions, flags);
            assert!(capabilities(&does).0.get("clone").is_some(), "{sessions}");
        }
    }

    #[test]
    fn sessions_live_in_a_private_folder_of_each_hand_s_own() {
        use std::os::unix::fs::PermissionsExt;
        let (root, does) = with_harness("independent", &[]);
        let state = does.state().unwrap();
        drop(capabilities(&does));
        let mode = std::fs::metadata(&state).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        assert_eq!(
            state.parent().unwrap(),
            does.clones().unwrap().join(".state")
        );
        assert!(!state.starts_with(does.dir().unwrap()));
        assert!(
            calls(&root)[0].starts_with(&format!("--dir {} ", state.join("a").display())),
            "{:?}",
            calls(&root)
        );
        // The same folder for the same directory; another for a copy.
        assert_eq!(does.state().unwrap(), state);
        let copy = root.path().join("copy");
        std::fs::create_dir(&copy).unwrap();
        assert_ne!(does.of_clone(copy).unwrap().state().unwrap(), state);
    }

    #[test]
    fn a_hand_that_fails_to_start_leaves_a_session_be() {
        let (root, does) = with_harness("independent", &[("capabilities", "bogus")]);
        let spawn: Arc<dyn Spawn> = Arc::new(NoSpawn);
        let Err(error) = does.capabilities(&spawn) else {
            panic!("a hand with no such capability started");
        };
        assert!(error.contains("bogus"), "{error}");
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(calls(&root).len(), 1, "{:?}", calls(&root));
        assert!(calls(&root)[0].ends_with(" schema"));
    }

    #[test]
    fn a_clone_left_over_is_stopped_again_and_removed_only_once_it_ends() {
        let (root, does) = with_harness("independent", &[]);
        let hands = Hands::new(WebSocket::new("ws://127.0.0.1:9/v1/attach"), does);
        let clones = hands.inner.does.clones().unwrap();
        let copy = clones.join("m.a").join("a1.0123abcd");
        std::fs::create_dir_all(&copy).unwrap();
        let state = clones.join(".state").join("0123456789ab");
        std::fs::create_dir_all(state.join("a")).unwrap();
        std::fs::write(root.path().join("stubborn"), "").unwrap();
        hands.inner.leave(state.clone(), copy.clone());

        // Its stop still fails: both are kept, and still recorded.
        assert_eq!(hands.inner.retry_leftovers(), std::slice::from_ref(&copy));
        assert!(copy.exists() && state.exists());
        let record = leftovers(&clones);
        assert_eq!(read_leftovers(&record), [(state.clone(), copy.clone())]);
        let calls = calls(&root);
        assert!(
            calls
                .last()
                .unwrap()
                .starts_with(&format!("--dir {} ", state.join("a").display())),
            "{calls:?}"
        );
        assert!(calls.last().unwrap().ends_with(" stop --timeout 5000"));
        // It ran where the session's daemon works: the copy.
        let places = std::fs::read_to_string(root.path().join("places")).unwrap();
        assert_eq!(places.lines().last(), copy.to_str());

        // Once it ends, both go, and so does the record.
        std::fs::remove_file(root.path().join("stubborn")).unwrap();
        assert!(hands.inner.retry_leftovers().is_empty());
        assert!(!copy.exists() && !state.exists());
        assert!(!record.exists());
    }

    #[tokio::test]
    async fn a_copy_left_over_is_not_started_again() {
        let (root, does) = with_harness("independent", &[]);
        let hands = Hands::new(WebSocket::new("ws://127.0.0.1:9/v1/attach"), does);
        let clones = hands.inner.does.clones().unwrap();
        let (left, kept) = (
            clones.join("m.a").join("a1.0123abcd"),
            clones.join("m.b").join("a1.89abcdef"),
        );
        std::fs::create_dir_all(&left).unwrap();
        std::fs::create_dir_all(&kept).unwrap();
        let state = clones.join(".state").join("0123456789ab");
        std::fs::create_dir_all(state.join("a")).unwrap();
        std::fs::write(root.path().join("stubborn"), "").unwrap();
        hands.inner.leave(state, left);
        hands.start(name("m"), name("a1")).unwrap();
        // The hand itself, and the copy that was not left over.
        assert_eq!(hands.inner.running().hands.len(), 2);
        hands.stop();
        hands.ended().await.unwrap_or_default();
    }

    fn name(name: &str) -> Name {
        Name::new(name).unwrap()
    }
}
