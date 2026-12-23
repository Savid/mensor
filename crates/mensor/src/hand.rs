//! Running hands: the flags, and the hands they describe.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use clap::Args;
use mensor_hand::{Capabilities, Core, Limits};
use mensor_hand_host::capabilities::{
    Cloning, Commands, Disk, Files, Harness, Launch, Spawn, Started, copies, copy_of, remove_tree,
    stop_all,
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
    /// `NAME=@FILE`: a JSON object, such as a deny list. Its daemon is
    /// started under it and keeps it.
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
    /// unless `--harness-dir` says otherwise: `<clones>/.state/<ID>`. It is
    /// out of the directory, so never copied into a clone, and short, for
    /// the sockets in it. A clone's ID is its copy's, `<mind>~<hand>.<code>`
    /// for `<clones>/<mind>/<hand>.<code>`, so each clone has its own and
    /// either path gives the other; the hand's is a hash of its directory.
    ///
    /// # Errors
    ///
    /// When the directory cannot be read, or a clone's is no copy's.
    pub fn state(&self) -> Result<PathBuf, String> {
        if self.clone {
            return clone_state(&self.dir)
                .ok_or_else(|| format!("{} is no clone's copy", self.dir.display()));
        }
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
    /// Only a state that is not there has no session: one that cannot be
    /// read is not known to be stopped.
    fn stop_left(&self, state: &std::path::Path, copy: &std::path::Path) -> bool {
        let Ok(flags) = self.harness_flags() else {
            return false;
        };
        let sessions = match std::fs::read_dir(state) {
            Ok(sessions) => sessions,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return true,
            Err(error) => {
                unreadable(state, &error);
                return false;
            }
        };
        let workspace = match probe(copy) {
            Ok(Some(found)) if found.is_dir() => copy.to_owned(),
            Ok(_) => match self.dir() {
                Ok(dir) => dir,
                Err(_) => return false,
            },
            Err(_) => return false,
        };
        let known: Vec<&str> = flags.iter().map(|flag| flag.name.as_str()).collect();
        let mut ended = unknown_sessions(state, &known).is_ok_and(|unknown| unknown.is_empty());
        for session in sessions {
            let session = match session {
                Ok(session) => session,
                Err(error) => {
                    unreadable(state, &error);
                    ended = false;
                    continue;
                }
            };
            // A session is a folder of its own, never a link to one.
            match session.file_type() {
                Ok(kind) if kind.is_dir() => {}
                Ok(_) => continue,
                Err(error) => {
                    unreadable(&session.path(), &error);
                    ended = false;
                    continue;
                }
            }
            let name = session.file_name();
            let Some(flag) = flags.iter().find(|flag| *flag.name == *name) else {
                continue;
            };
            let launch = Launch::new(&flag.program, &session.path(), &workspace, &flag.passed)
                .policy(flag.policy.clone());
            ended &= launch.is_ok_and(|launch| launch.stop_blocking());
        }
        ended
    }

    /// The capabilities asked for, and the harnesses among them, which the
    /// hand stops as it ends. A harness of the hand's own owns no session
    /// when built: its folder may be one `--harness-dir` points at, and only
    /// a request sent through it makes the session the hand's, so a hand
    /// that fails to start, or never drives it, touches none. A clone's
    /// harnesses own theirs from the start, in its private state. `clone` starts each clone through `spawn`, and is
    /// left out while a harness's sessions are shared and not let be, so
    /// the mind offers no `fork`, `spawn` or `clone_hand` with this hand.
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
            // A clone's state is made for it alone: whatever runs there is
            // its own, from the start, so it is always stopped as it ends.
            if self.clone {
                harness.claim();
            }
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
    /// The clones directory, locked once it is there, until the hands have
    /// ended: each process starts a hand on every copy in it.
    claimed: Mutex<Option<std::fs::File>>,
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
                claimed: Mutex::default(),
            }),
        }
    }

    /// Starts the hand `hand` of the mind `mind` in the directory, then one
    /// on each copy a clone of a mind of the same root left.
    ///
    /// Before anything else it asks again the sessions of each clone left
    /// over, whose stop or removal failed, to end, and removes its folders
    /// once they have. No hand is started on a copy whose state is still
    /// marked left over. A copy with no state folder ran no harness: a
    /// clone's state is made before any of its harnesses runs, and removed
    /// only after its copy is gone. So it starts again like any copy.
    pub fn start(&self, mind: Name, hand: Name) -> Result<(), String> {
        let does = &self.inner.does;
        let clones = does.clones()?;
        self.inner.claim()?;
        self.inner.retry_leftovers();
        let mut found = copies(&clones, mind.root())
            .map_err(|error| format!("{} cannot be read: {error}", clones.display()))?;
        // Only a marker that is not there lets a copy start: one that
        // cannot be looked for keeps it, logged.
        found.retain(|copy| {
            let marked = clone_id(&copy.dir).is_none_or(|id| {
                !matches!(
                    probe(&clones.join(".state").join(id).join(LEFT_OVER)),
                    Ok(None)
                )
            });
            if marked {
                tracing::warn!(dir = %copy.dir.display(), "a clone left over is not started again");
            }
            !marked
        });
        self.run(mind, hand, does, None)?;
        // Made just now, if the hand has a harness.
        self.inner.claim()?;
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
    /// started did. The clones directory is another process's to take then.
    pub async fn ended(&self) -> Result<(), String> {
        let mut count = self.inner.count.subscribe();
        let _ = count.wait_for(|count| *count == 0).await;
        // Unlocked, not only closed: a command being started has a copy of it.
        if let Some(folder) = self.inner.claimed().take() {
            let _ = folder.unlock();
        }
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
            let mut ended_all = stop_all(&sessions).await;
            // A clone's state may hold a session of a harness it no longer
            // has, which nothing here can stop.
            if let Some(copy) = &copy {
                let known: Vec<&str> = sessions.iter().map(Harness::name).collect();
                ended_all &= clone_state(copy).is_some_and(|state| {
                    unknown_sessions(&state, &known).is_ok_and(|unknown| unknown.is_empty())
                });
            }
            // A clone its mind let go is done with its copy and its state,
            // once its sessions have ended; else both are left over, for the
            // next start to stop again. Any other clone keeps them: one that
            // gave up on its mind may have dialled the wrong host, and its
            // child's work is in it.
            if let Some(copy) = copy.filter(|_| matches!(ended, Ok(Ended::Released))) {
                if ended_all {
                    let _ = tokio::task::spawn_blocking(move || remove_clone(&copy)).await;
                } else {
                    keep(&copy, "a session it ran may not have ended");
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

    fn claimed(&self) -> std::sync::MutexGuard<'_, Option<std::fs::File>> {
        self.claimed.lock().unwrap_or_else(PoisonError::into_inner)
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
            self.inner.claim()?;
            let does = self.inner.does.of_clone(dir.clone())?;
            let (handle, ended) = self.run(mind.clone(), hand.clone(), &does, Some(dir.clone()))?;
            tracing::info!(%mind, %hand, "a clone was started");
            Ok(Box::new(Spawned {
                handle,
                ended,
                copy: dir,
            }) as Box<dyn Started>)
        })
    }

    /// Marks the copy's state left over, made if need be: outside the
    /// copy's own folder, so it can be written when that cannot.
    fn keep(&self, copy: &std::path::Path) -> bool {
        keep(copy, "a clone undone could not be removed")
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
    /// The copy it works in.
    copy: PathBuf,
}

impl Started for Spawned {
    /// Stops the clone, waits for it to end, then removes its copy and,
    /// last, its state, and says whether both are gone. If a session it ran
    /// may not have ended, or either cannot be removed, what is left is
    /// marked left over instead, for the next start.
    fn stop(self: Box<Self>) -> BoxFuture<'static, bool> {
        let Self {
            handle,
            mut ended,
            copy,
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
            if ended_all {
                tokio::task::spawn_blocking(move || remove_clone(&copy))
                    .await
                    .unwrap_or(false)
            } else {
                keep(&copy, "a session it ran may not have ended");
                false
            }
        })
    }
}

/// The file a clone's state holds while the clone is left over: a session
/// it ran may not have ended, or its copy or state could not be removed.
/// Its state and copy are kept, no hand is started on the copy, and its
/// hand's next start tries again. The state is removed last, so the
/// marker goes only once the copy has. No harness can be named so.
const LEFT_OVER: &str = ".left-over";

/// The ID of the state of the clone working in `copy`,
/// `<clones>/<mind>/<hand>.<code>`: `<mind>~<hand>.<code>`. No name holds a
/// `~`, so it reads back as one mind and one copy.
fn clone_id(copy: &std::path::Path) -> Option<String> {
    let name = copy.file_name()?.to_str()?;
    let mind = copy.parent()?.file_name()?.to_str()?;
    Name::new(mind).ok()?;
    copy_of(name)?;
    Some(format!("{mind}~{name}"))
}

/// The state of the clone working in `copy`: `<clones>/.state/<ID>`.
fn clone_state(copy: &std::path::Path) -> Option<PathBuf> {
    let clones = copy.parent()?.parent()?;
    Some(clones.join(".state").join(clone_id(copy)?))
}

/// The mind and the copy's name a clone's state ID is, if it is one: a
/// name, a `~` and a copy's name, so no `/`, `..` or other part.
fn parse_clone_id(id: &str) -> Option<(Name, &str)> {
    let (mind, copy) = id.split_once('~')?;
    let mind = Name::new(mind).ok()?;
    copy_of(copy)?;
    Some((mind, copy))
}

/// Logs that `path` could not be read, so the clone it belongs to is kept
/// as it is: neither started nor removed.
fn unreadable(path: &std::path::Path, error: &std::io::Error) {
    tracing::warn!(
        path = %path.display(),
        kind = ?error.kind(),
        %error,
        "cannot be read: the clone it belongs to is kept as it is, neither started nor removed"
    );
}

/// What is at `path`, a link not followed: none only if nothing is. Any
/// other error is logged, and returned.
fn probe(path: &std::path::Path) -> std::io::Result<Option<std::fs::Metadata>> {
    match std::fs::symlink_metadata(path) {
        Ok(found) => Ok(Some(found)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => {
            unreadable(path, &error);
            Err(error)
        }
    }
}

/// The entries of a clone's `state` that are not sessions of the harnesses
/// `known`, the marker aside: sessions of a harness the hand no longer has.
/// Mensor runs no program but one it is given, never one a session's
/// record names, so it cannot stop them. Logged, with how to clear them. A
/// state that is not there has none; one that cannot be read is an error,
/// logged.
fn unknown_sessions(state: &std::path::Path, known: &[&str]) -> std::io::Result<Vec<String>> {
    let entries = match std::fs::read_dir(state) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            unreadable(state, &error);
            return Err(error);
        }
    };
    let mut unknown = Vec::new();
    for entry in entries {
        let read = entry.and_then(|entry| Ok((entry.file_type()?, entry)));
        let (kind, entry) = read.inspect_err(|error| unreadable(state, error))?;
        let name = entry.file_name();
        let session = kind.is_dir() && known.iter().any(|known| *known == name);
        if name != LEFT_OVER && !session {
            unknown.push(name.to_string_lossy().into_owned());
        }
    }
    if !unknown.is_empty() {
        tracing::warn!(
            state = %state.display(),
            harnesses = ?unknown,
            "a clone's state holds sessions of harnesses the hand no longer has, which it cannot stop: \
             give it those --harness flags again, or stop and remove those folders by hand"
        );
    }
    Ok(unknown)
}

/// Keeps a clone's `state` and `copy`, `why` they cannot go: a daemon may
/// work in the copy, with harness-kit's record of it in the state. A
/// marker in the state, made if need be, keeps the copy from being started
/// and tells the next start to try again: true once it is written.
fn keep(copy: &std::path::Path, why: &str) -> bool {
    tracing::warn!(
        copy = %copy.display(),
        "a clone is left over, its state and copy kept for the next start: {why}"
    );
    let marked = clone_state(copy)
        .ok_or_else(|| std::io::Error::other("no state"))
        .and_then(|state| {
            private(&state)?;
            std::fs::write(state.join(LEFT_OVER), "")
        });
    if let Err(error) = &marked {
        tracing::warn!(copy = %copy.display(), %error, "a clone left over could not be marked");
    }
    marked.is_ok()
}

/// Removes a clone's `copy`, then its `state` last, once its sessions have
/// all ended: true once both are gone. If either cannot be removed, what is
/// left is kept, marked, for the next start: a copy is never started again
/// for its marker having gone first.
fn remove_clone(copy: &std::path::Path) -> bool {
    if let Err(error) = remove_tree(copy) {
        keep(copy, &format!("its copy could not be removed: {error}"));
        return false;
    }
    if let Some(state) = clone_state(copy)
        && let Err(error) = remove_tree(&state)
    {
        keep(copy, &format!("its state could not be removed: {error}"));
        return false;
    }
    true
}

impl Inner {
    /// Takes the clones directory for this process, if it is there and not
    /// taken yet.
    ///
    /// # Errors
    ///
    /// When another process has it: it would start a second hand on each of
    /// that one's copies, which would take the live one's place.
    fn claim(&self) -> Result<(), String> {
        let clones = self.does.clones()?;
        let mut claimed = self.claimed();
        if claimed.is_some() || !clones.is_dir() {
            return Ok(());
        }
        let cannot = |error| format!("{} cannot be used: {error}", clones.display());
        let folder = std::fs::File::open(&clones).map_err(cannot)?;
        folder.try_lock().map_err(|error| match error {
            std::fs::TryLockError::WouldBlock => format!(
                "another process keeps its clones in {}: give this one its own with --clones",
                clones.display()
            ),
            std::fs::TryLockError::Error(error) => cannot(error),
        })?;
        *claimed = Some(folder);
        Ok(())
    }

    /// Asks again the sessions of each clone left over in this hand's
    /// clones folder to end, and removes its state and copy once every one
    /// has. A clone left over is one whose state, `<clones>/.state/<ID>`,
    /// holds the marker; both paths come from this folder and the ID alone,
    /// checked strictly, and none through a link. A clone still left over
    /// keeps its marker.
    fn retry_leftovers(&self) {
        let Ok(clones) = self.does.clones() else {
            return;
        };
        let states = clones.join(".state");
        let entries = match std::fs::read_dir(&states) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
            Err(error) => {
                unreadable(&states, &error);
                return;
            }
        };
        match probe(&states) {
            Ok(Some(found)) if found.is_dir() => {}
            Ok(_) => {
                tracing::warn!(states = %states.display(), "a link is not followed to clones left over");
                return;
            }
            Err(_) => return,
        }
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    unreadable(&states, &error);
                    continue;
                }
            };
            let name = entry.file_name();
            let Some((mind, copy)) = name.to_str().and_then(parse_clone_id) else {
                continue;
            };
            let state = states.join(&name);
            let folder = clones.join(mind.as_str());
            let copy = folder.join(copy);
            // Each is looked at as it is, and an error keeps the clone.
            match probe(&state.join(LEFT_OVER)) {
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => continue,
            }
            let (Ok(state_is), Ok(folder_is), Ok(copy_is)) =
                (probe(&state), probe(&folder), probe(&copy))
            else {
                continue;
            };
            let linked = |found: &Option<std::fs::Metadata>| {
                found
                    .as_ref()
                    .is_some_and(|found| found.file_type().is_symlink())
            };
            if !state_is.is_some_and(|found| found.is_dir())
                || linked(&folder_is)
                || linked(&copy_is)
            {
                tracing::warn!(
                    state = %state.display(),
                    copy = %copy.display(),
                    "a clone left over is reached through a link, and is left be"
                );
                continue;
            }
            if !self.does.stop_left(&state, &copy) {
                tracing::warn!(
                    state = %state.display(),
                    copy = %copy.display(),
                    "a clone left over could still not be stopped, and is kept"
                );
            } else if remove_clone(&copy) {
                tracing::info!(copy = %copy.display(), "a clone left over was stopped and removed");
            }
        }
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

        fn keep(&self, _: &std::path::Path) -> bool {
            false
        }
    }

    /// Fails to start a clone, as one whose start fails does, once its
    /// mind's folder of copies cannot be written; keeps a copy as `hands`
    /// do.
    struct FailsReadOnly {
        hands: Hands,
        read_only: Mutex<Option<Mode>>,
    }

    impl Spawn for FailsReadOnly {
        fn spawn(
            &self,
            _: Name,
            _: Name,
            dir: PathBuf,
        ) -> mensor_hand_host::BoxFuture<'_, Result<Box<dyn Started>, String>> {
            *self.read_only.lock().unwrap() = Some(Mode::set(dir.parent().unwrap(), 0o555));
            Box::pin(async { Err("it could not start".to_owned()) })
        }

        fn keep(&self, copy: &std::path::Path) -> bool {
            Spawn::keep(&self.hands, copy)
        }
    }

    #[tokio::test]
    async fn a_clone_that_fails_to_start_and_cannot_be_removed_is_not_started_again() {
        use mensor_hand::Capability;
        not_root();
        let (_root, does) = with_harness("independent", &[]);
        let (dir, clones) = (does.dir().unwrap(), does.clones().unwrap());
        let hands = hands(does.clone());
        let failing = Arc::new(FailsReadOnly {
            hands: hands.clone(),
            read_only: Mutex::default(),
        });
        let cloning = Cloning::new(&dir, &clones, failing.clone());
        let reply = cloning
            .call(
                "clone",
                serde_json::json!({"into": [{"mind": "m", "hand": "a1-2"}]}),
            )
            .await;
        assert!(
            format!("{reply:?}").contains("it could not start"),
            "{reply:?}"
        );
        // Neither removed nor renamed: the copy is there, whole.
        let copies: Vec<PathBuf> = std::fs::read_dir(clones.join("m"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(copies.len(), 1, "{copies:?}");
        assert!(copy_of(copies[0].file_name().unwrap().to_str().unwrap()).is_some());

        // Its folder writable again, the next start starts the hand alone.
        drop(failing.read_only.lock().unwrap().take());
        hands.start(name("m"), name("a1")).unwrap();
        assert_eq!(hands.inner.running().hands.len(), 1);
        assert!(!copies[0].exists(), "the copy left over is removed");
        hands.stop();
        hands.ended().await.unwrap_or_default();
    }

    /// Makes `path` an executable holding `contents`, written by another
    /// process: one this process wrote could still be open for writing in a
    /// child another test forked meanwhile, and could not run ("Text file
    /// busy").
    fn executable(path: &std::path::Path, contents: &str) {
        let source = path.with_extension("source");
        std::fs::write(&source, contents).unwrap();
        let installed = std::process::Command::new("install")
            .args(["-m", "755"])
            .arg(&source)
            .arg(path)
            .status()
            .unwrap();
        assert!(
            installed.success(),
            "{} could not be installed",
            path.display()
        );
    }

    /// A hand in a fresh directory with the harness `a`, whose schema
    /// says `sessions`, and `flags` besides.
    fn with_harness(sessions: &str, flags: &[(&str, &str)]) -> (tempfile::TempDir, Does) {
        // In /tmp, not TMPDIR: a session's socket must fit in 107 bytes.
        let root = tempfile::tempdir_in("/tmp").unwrap();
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
        executable(&program, &fake);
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
        let (_root, does) = with_harness("shared", &[]);
        let (capabilities, sessions) = capabilities(&does);
        assert_eq!(sessions.len(), 1);
        assert!(capabilities.get("clone").is_none());
        assert!(capabilities.get("a").is_some());
        // A copy left from before is not started with it.
        let copy = does.clones().unwrap().join("m/a1-2.0123abcd");
        std::fs::create_dir_all(&copy).unwrap();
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
        // The same folder for the same directory; another for a copy,
        // which names it.
        assert_eq!(does.state().unwrap(), state);
        let copy = does.clones().unwrap().join("m/a1-2.0123abcd");
        std::fs::create_dir_all(&copy).unwrap();
        let theirs = does.of_clone(copy).unwrap().state().unwrap();
        assert_eq!(theirs, state.with_file_name("m~a1-2.0123abcd"));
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

    /// A clone of mind `m.a`, its copy and its state, with a session of
    /// the harness `a`, left over as a failed stop leaves it, in `clones`.
    fn left_over(clones: &std::path::Path) -> (PathBuf, PathBuf) {
        let copy = clones.join("m.a").join("a1.0123abcd");
        std::fs::create_dir_all(&copy).unwrap();
        let state = clones.join(".state").join(clone_id(&copy).unwrap());
        assert_eq!(state.file_name().unwrap(), "m.a~a1.0123abcd");
        std::fs::create_dir_all(state.join("a")).unwrap();
        keep(&copy, "a session it ran may not have ended");
        (copy, state)
    }

    fn hands(does: Does) -> Hands {
        Hands::new(WebSocket::new("ws://127.0.0.1:9/v1/attach"), does)
    }

    fn stops(root: &tempfile::TempDir) -> Vec<String> {
        calls(root)
            .into_iter()
            .filter(|call| call.ends_with(" stop --timeout 5000"))
            .collect()
    }

    #[test]
    fn a_clone_left_over_is_stopped_again_and_removed_only_once_it_ends() {
        let (root, does) = with_harness("independent", &[]);
        let hands = hands(does);
        let clones = hands.inner.does.clones().unwrap();
        let (copy, state) = left_over(&clones);
        std::fs::write(root.path().join("stubborn"), "").unwrap();

        // Its stop still fails: both are kept, and still marked.
        hands.inner.retry_leftovers();
        assert!(copy.exists() && state.join(LEFT_OVER).exists());
        let stops = stops(&root);
        assert_eq!(stops.len(), 1, "{stops:?}");
        assert!(stops[0].starts_with(&format!("--dir {} ", state.join("a").display())));
        // It ran where the session's daemon works: the copy.
        let places = std::fs::read_to_string(root.path().join("places")).unwrap();
        assert_eq!(places.lines().last(), copy.to_str());

        // Once it ends, both go.
        std::fs::remove_file(root.path().join("stubborn")).unwrap();
        hands.inner.retry_leftovers();
        assert!(!copy.exists() && !state.exists());
        // A clone not left over is left be.
        assert!(clones.join(".state").exists());
    }

    #[test]
    fn recovery_reaches_only_the_clones_folder_it_was_given() {
        let (root, does) = with_harness("independent", &[]);
        let original = does.clones().unwrap();
        let (copy, state) = left_over(&original);
        // The clones folder copied whole, and a hand on the copy.
        let copied = root.path().join("copied");
        let status = std::process::Command::new("cp")
            .arg("-a")
            .arg(&original)
            .arg(&copied)
            .status()
            .unwrap();
        assert!(status.success());
        let mut on_copy = does.clone();
        on_copy.clones = Some(copied.clone());
        hands(on_copy).inner.retry_leftovers();

        // The copy's leftover went; the original's is as it was.
        assert!(!copied.join("m.a/a1.0123abcd").exists());
        assert!(!copied.join(".state/m.a~a1.0123abcd").exists());
        assert!(copy.exists() && state.join(LEFT_OVER).exists() && state.join("a").exists());
        let stops = stops(&root);
        assert_eq!(stops.len(), 1, "{stops:?}");
        let session = copied.join(".state/m.a~a1.0123abcd/a");
        assert!(
            stops[0].starts_with(&format!("--dir {} ", session.display())),
            "{stops:?}"
        );
    }

    #[test]
    fn a_leftover_reached_through_a_link_is_refused() {
        let (root, does) = with_harness("independent", &[]);
        let clones = does.clones().unwrap();
        let elsewhere = root.path().join("elsewhere");
        let link = |to: &std::path::Path, at: &std::path::Path| {
            std::fs::create_dir_all(at.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(to, at).unwrap();
        };
        let checks: [(&str, &dyn Fn()); 3] = [
            // A state that links to another's: its marker is not followed.
            ("state", &|| {
                let (copy, theirs) = left_over(&elsewhere);
                let ours = clones.join(".state").join(theirs.file_name().unwrap());
                link(&theirs, &ours);
                std::fs::create_dir_all(clones.join("m.a")).unwrap();
                link(&copy, &clones.join("m.a/a1.0123abcd"));
            }),
            // The folder of the states: a link.
            (".state", &|| {
                left_over(&elsewhere);
                link(&elsewhere.join(".state"), &clones.join(".state"));
            }),
            // A real state whose copy's mind is a link to another's.
            ("mind", &|| {
                left_over(&elsewhere);
                let state = clones.join(".state/m.a~a1.0123abcd");
                std::fs::create_dir_all(state.join("a")).unwrap();
                std::fs::write(state.join(LEFT_OVER), "").unwrap();
                link(&elsewhere.join("m.a"), &clones.join("m.a"));
            }),
        ];
        for (what, arrange) in checks {
            let _ = std::fs::remove_dir_all(&clones);
            let _ = std::fs::remove_dir_all(&elsewhere);
            arrange();
            hands(does.clone()).inner.retry_leftovers();
            assert!(
                elsewhere.join("m.a/a1.0123abcd").exists(),
                "{what}: what it links to is removed"
            );
            assert!(
                elsewhere.join(".state/m.a~a1.0123abcd/a").exists(),
                "{what}: what it links to is removed"
            );
            assert!(stops(&root).is_empty(), "{what}: {:?}", stops(&root));
            if what == "mind" {
                let marker = clones.join(".state/m.a~a1.0123abcd").join(LEFT_OVER);
                assert!(marker.exists(), "{what}: the marker is kept");
            }
        }
    }

    #[test]
    fn a_clone_state_id_is_one_mind_and_one_copy() {
        assert_eq!(
            parse_clone_id("m.a~a1-2.0123abcd").map(|(mind, copy)| (mind.to_string(), copy)),
            Some(("m.a".to_owned(), "a1-2.0123abcd"))
        );
        for bad in [
            "0123456789ab",
            "..~a1.0123abcd",
            "m~..",
            "m~a1.0123abcd/..",
            "m/x~a1.0123abcd",
            "m~a1.0123abcd~b",
            "m~a1.0123abcd.part",
            "m~a1.0123abcg",
            "~a1.0123abcd",
            "m~",
        ] {
            assert!(parse_clone_id(bad).is_none(), "{bad}");
        }
        let copy = PathBuf::from("/c/m.a/a1.0123abcd");
        assert_eq!(clone_id(&copy).as_deref(), Some("m.a~a1.0123abcd"));
        assert_eq!(clone_id(std::path::Path::new("/c/m.a/notes")), None);
    }

    #[tokio::test]
    async fn a_clone_owns_its_sessions_from_the_start() {
        let (root, does) = with_harness("independent", &[]);
        let copy = does.clones().unwrap().join("m/a1-2.0123abcd");
        std::fs::create_dir_all(&copy).unwrap();
        // The hand's own harness owns no session until it drives one.
        let (_, sessions) = capabilities(&does);
        assert!(!sessions[0].claimed());
        assert!(stop_all(&sessions).await);
        assert!(stops(&root).is_empty());
        // A clone's, started again after a stop that failed and let go
        // before any request, still asks its session to end, and says when
        // it could not.
        let clone = does.of_clone(copy).unwrap();
        let (_, sessions) = capabilities(&clone);
        assert!(sessions[0].claimed());
        std::fs::write(root.path().join("stubborn"), "").unwrap();
        assert!(!stop_all(&sessions).await);
        let session = clone.state().unwrap().join("a");
        let stops = stops(&root);
        assert_eq!(stops.len(), 1, "{stops:?}");
        assert!(stops[0].starts_with(&format!("--dir {} ", session.display())));
    }

    #[tokio::test]
    async fn a_copy_left_over_is_not_started_again() {
        let (root, does) = with_harness("independent", &[]);
        let hands = hands(does);
        let clones = hands.inner.does.clones().unwrap();
        let (left, _) = left_over(&clones);
        let kept = clones.join("m.b").join("a1.89abcdef");
        std::fs::create_dir_all(&kept).unwrap();
        std::fs::write(root.path().join("stubborn"), "").unwrap();
        hands.start(name("m"), name("a1")).unwrap();
        // The hand itself, and the copy that was not left over.
        assert_eq!(hands.inner.running().hands.len(), 2);
        assert!(left.exists());
        hands.stop();
        hands.ended().await.unwrap_or_default();
    }

    #[tokio::test]
    async fn a_second_process_on_the_same_clones_is_refused_until_the_first_has_ended() {
        let (_root, does) = with_harness("independent", &[]);
        let (first, second) = (hands(does.clone()), hands(does));
        first.start(name("m"), name("a1")).unwrap();
        let refused = second.start(name("m"), name("w1")).unwrap_err();
        assert!(refused.contains("--clones"), "{refused}");
        first.stop();
        first.ended().await.unwrap_or_default();
        second.start(name("m"), name("w1")).unwrap();
        second.stop();
        second.ended().await.unwrap_or_default();
    }

    /// Refuses to run as root, who reads and removes what modes forbid, so
    /// a test of a folder that cannot be would pass without showing it. CI
    /// runs as a user.
    fn not_root() {
        use std::os::unix::fs::MetadataExt;
        let root = std::fs::metadata("/proc/self").is_ok_and(|me| me.uid() == 0);
        assert!(
            !root,
            "run this test as a user: root ignores what modes forbid"
        );
    }

    /// Sets `dir`'s mode, and puts it back as it is dropped.
    struct Mode(PathBuf);

    impl Mode {
        fn set(dir: &std::path::Path, mode: u32) -> Self {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode)).unwrap();
            Self(dir.to_owned())
        }
    }

    impl Drop for Mode {
        fn drop(&mut self) {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
        }
    }

    #[test]
    fn a_leftover_of_a_harness_no_longer_given_is_kept_until_it_is_given_again() {
        let (root, does) = with_harness("independent", &[]);
        let clones = does.clones().unwrap();
        let (copy, state) = left_over(&clones);
        std::fs::create_dir(state.join("b")).unwrap();
        // `b` is not given: its session cannot be stopped, so nothing goes.
        hands(does.clone()).inner.retry_leftovers();
        assert!(copy.exists() && state.join("b").exists() && state.join(LEFT_OVER).exists());
        assert!(stops(&root).iter().all(|stop| !stop.contains("/b ")));
        assert_eq!(unknown_sessions(&state, &["a"]).unwrap(), ["b"]);
        // Given again, it is stopped, and both go.
        let mut again = does;
        let program = root.path().join("harness");
        again.harnesses.push(format!("b={}", program.display()));
        hands(again).inner.retry_leftovers();
        assert!(!copy.exists() && !state.exists());
        let session = state.join("b");
        assert!(
            stops(&root)
                .iter()
                .any(|stop| stop.starts_with(&format!("--dir {} ", session.display()))),
            "{:?}",
            stops(&root)
        );
    }

    #[tokio::test]
    async fn a_copy_that_cannot_be_removed_keeps_its_marker_and_is_not_started_again() {
        not_root();
        let (_root, does) = with_harness("independent", &[]);
        let clones = does.clones().unwrap();
        let (copy, state) = left_over(&clones);
        {
            let _read_only = Mode::set(&clones.join("m.a"), 0o555);
            let hands = hands(does.clone());
            hands.start(name("m"), name("a1")).unwrap();
            // Its stop succeeded, but its copy is still there: the marker,
            // removed last, is too, and no hand is started on the copy.
            assert!(copy.exists() && state.join(LEFT_OVER).exists());
            assert_eq!(hands.inner.running().hands.len(), 1);
            hands.stop();
            hands.ended().await.unwrap_or_default();
        }
        hands(does).inner.retry_leftovers();
        assert!(!copy.exists() && !state.exists());
    }

    #[test]
    fn a_clone_is_removed_copy_first_and_kept_marked_if_it_cannot_be() {
        not_root();
        let root = tempfile::tempdir().unwrap();
        let clones = root.path().join("clones");
        let copy = clones.join("m/a1-2.0123abcd");
        std::fs::create_dir_all(copy.join("work")).unwrap();
        let state = clones.join(".state/m~a1-2.0123abcd");
        std::fs::create_dir_all(state.join("a")).unwrap();
        {
            let _read_only = Mode::set(&clones.join("m"), 0o555);
            assert!(!remove_clone(&copy));
            // The state, removed last, is untouched but for the marker.
            assert!(copy.exists() && state.join("a").exists() && state.join(LEFT_OVER).exists());
            // A clone whose state is not there yet is marked all the same.
            std::fs::remove_dir_all(&state).unwrap();
            assert!(!remove_clone(&copy));
            assert!(state.join(LEFT_OVER).exists());
        }
        assert!(remove_clone(&copy));
        assert!(!copy.exists() && !state.exists());
    }

    /// What `work` logs, as text.
    fn logged<T>(work: impl FnOnce() -> T) -> (T, String) {
        #[derive(Clone, Default)]
        struct Log(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Log {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let log = Log::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .finish();
        let done = tracing::subscriber::with_default(subscriber, work);
        let text = String::from_utf8_lossy(&log.0.lock().unwrap()).into_owned();
        (done, text)
    }

    #[tokio::test]
    async fn a_clone_whose_marker_cannot_be_looked_for_is_neither_started_nor_removed() {
        not_root();
        let (root, does) = with_harness("independent", &[]);
        let clones = does.clones().unwrap();
        let (copy, state) = left_over(&clones);
        let hands = hands(does);
        {
            let _unreadable = Mode::set(&state, 0o000);
            let ((), log) = logged(|| hands.start(name("m"), name("a1")).unwrap());
            // The hand alone: the clone is not started, nor stopped, nor
            // removed, and why is logged.
            assert_eq!(hands.inner.running().hands.len(), 1);
            assert!(copy.join("..").exists() && copy.exists());
            assert!(std::fs::symlink_metadata(&state).is_ok());
            assert!(stops(&root).is_empty(), "{:?}", stops(&root));
            let marker = state.join(LEFT_OVER);
            assert!(log.contains(&marker.display().to_string()), "{log}");
            assert!(log.contains("PermissionDenied"), "{log}");
        }
        assert!(state.join(LEFT_OVER).exists() && state.join("a").exists());
        hands.stop();
        hands.ended().await.unwrap_or_default();
    }

    #[test]
    fn a_state_that_cannot_be_read_is_not_taken_for_one_with_no_sessions() {
        not_root();
        let (root, does) = with_harness("independent", &[]);
        let clones = does.clones().unwrap();
        let (copy, state) = left_over(&clones);
        {
            let _unreadable = Mode::set(&state, 0o000);
            let (unknown, log) = logged(|| unknown_sessions(&state, &["a"]));
            assert_eq!(
                unknown.unwrap_err().kind(),
                std::io::ErrorKind::PermissionDenied
            );
            assert!(log.contains(&state.display().to_string()), "{log}");
            assert!(log.contains("PermissionDenied"), "{log}");
            let (ended, _) = logged(|| does.stop_left(&state, &copy));
            assert!(
                !ended,
                "an unreadable state's sessions were taken to have ended"
            );
            let ((), log) = logged(|| hands(does.clone()).inner.retry_leftovers());
            assert!(log.contains("PermissionDenied"), "{log}");
            assert!(copy.exists());
        }
        assert!(state.join(LEFT_OVER).exists() && state.join("a").exists());
        assert!(stops(&root).is_empty(), "{:?}", stops(&root));
        // Only a state that is not there has no sessions.
        let gone = clones.join(".state/m.a~a1.89abcdef");
        assert_eq!(
            unknown_sessions(&gone, &["a"]).unwrap(),
            Vec::<String>::new()
        );
        assert!(does.stop_left(&gone, &copy));
    }

    fn name(name: &str) -> Name {
        Name::new(name).unwrap()
    }
}
