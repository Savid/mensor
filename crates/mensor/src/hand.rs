//! Running hands: the flags, and the hands they describe.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use clap::Args;
use mensor_hand::{Capabilities, Core, Limits};
use mensor_hand_host::capabilities::{
    Cloning, Commands, Disk, Files, Harness, Launch, Spawn, Started, copies, remove_tree,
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
    /// `--dir`. `<dir>/.harness/NAME` unless set, and always for a clone.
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

    /// The capabilities asked for, and the harnesses among them, whose
    /// sessions whoever runs the hand stops as it ends. `clone` starts each
    /// clone through `spawn`, and refuses while a harness's sessions are
    /// shared and not let be.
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
        for flag in self.harness_flags()? {
            let session = match &flag.dir {
                Some(session) => dir.join(session),
                None => dir.join(".harness").join(&flag.name),
            };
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
        let refusal = (!shared.is_empty()).then(|| {
            format!(
                "this hand cannot be cloned: the sessions of harness {} are shared, so a \
                 clone would drive the same thing; --harness-share {} allows it",
                shared.join(", "),
                shared.join(" --harness-share ")
            )
        });
        if self.clone
            && let Some(refusal) = refusal
        {
            return Err(refusal);
        }
        let mut capabilities = Capabilities::new();
        for capability in self.capabilities.iter().filter(|name| !name.is_empty()) {
            capabilities = match capability.as_str() {
                "commands" => capabilities.with(Commands::new(&dir).hide(CREDENTIALS)),
                "files" => capabilities.with(Files::new(Disk::new(&dir))),
                "clone" => capabilities.with(
                    Cloning::new(&dir, self.clones()?, Arc::clone(spawn)).refusing(refusal.clone()),
                ),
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
            // A clone's sessions are its own, in its copy.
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
            }),
        }
    }

    /// Starts the hand `hand` of the mind `mind` in the directory, then one
    /// on each copy a clone of a mind of the same root left.
    pub fn start(&self, mind: Name, hand: Name) -> Result<(), String> {
        let does = &self.inner.does;
        let clones = does.clones()?;
        let found = copies(&clones, mind.root())
            .map_err(|error| format!("{} cannot be read: {error}", clones.display()))?;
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
    /// works in, removed once its mind lets it go.
    fn run(
        &self,
        mind: Name,
        hand: Name,
        does: &Does,
        copy: Option<PathBuf>,
    ) -> Result<Handle, String> {
        let spawn: Arc<dyn Spawn> = Arc::new(self.clone());
        let (capabilities, sessions) = does.capabilities(&spawn)?;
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
            // Each harness's session ends, its daemon gone, before the copy
            // that holds its socket can go, and before the process may exit.
            for session in &sessions {
                session.stop().await;
            }
            // A clone its mind let go is done with its copy. Any other keeps
            // it: a clone that gave up on its mind may have dialled the wrong
            // host, and its child's work is in it.
            if let Some(copy) = copy.filter(|_| matches!(ended, Ok(Ended::Released))) {
                let removed = tokio::task::spawn_blocking(move || remove_tree(&copy)).await;
                if let Ok(Err(error)) = removed {
                    tracing::warn!(%mind, %hand, %error, "a clone's copy could not be removed");
                }
            }
            inner.running().hands.remove(&id);
            if id == 0 {
                *inner.first.lock().unwrap_or_else(PoisonError::into_inner) =
                    Some(ended.map(|_| ()).map_err(|error| error.to_string()));
            }
            inner.count.send_modify(|count| *count -= 1);
        });
        Ok(handle)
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
            let handle = self.run(mind.clone(), hand.clone(), &does, Some(dir))?;
            tracing::info!(%mind, %hand, "a clone was started");
            Ok(Box::new(Spawned(handle)) as Box<dyn Started>)
        })
    }
}

/// A clone a [`Hands`] started.
struct Spawned(Handle);

impl Started for Spawned {
    fn stop(self: Box<Self>) {
        self.0.stop();
    }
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
        std::fs::write(&program, format!("#!/bin/sh\nprintf '%s' '{schema}'\n")).unwrap();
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
            if *flag == "harness-share" {
                does.harness_shares.push((*value).to_owned());
            }
        }
        (root, does)
    }

    async fn clone_reply(does: &Does) -> mensor_protocol::Reply {
        let spawn: Arc<dyn Spawn> = Arc::new(NoSpawn);
        let (capabilities, sessions) = does.capabilities(&spawn).unwrap();
        assert_eq!(sessions.len(), 1);
        let clone = capabilities.get("clone").unwrap();
        let into = serde_json::json!({"into": [{"mind": "m.a", "hand": "a1"}]});
        clone.call("clone", into).await
    }

    #[tokio::test]
    async fn a_hand_whose_harness_shares_its_sessions_is_not_cloned() {
        let (root, does) = with_harness("shared", &[]);
        let mensor_protocol::Reply::Error(error) = clone_reply(&does).await else {
            panic!("the hand was cloned");
        };
        assert!(error.contains("harness a are shared"), "{error}");
        assert!(error.contains("--harness-share a"), "{error}");
        // A copy left from before is not started with it.
        let copy = root.path().join("copy");
        std::fs::create_dir(&copy).unwrap();
        let spawn: Arc<dyn Spawn> = Arc::new(NoSpawn);
        let refused = does.of_clone(copy).unwrap().capabilities(&spawn);
        assert!(refused.unwrap_err().contains("cannot be cloned"));
    }

    #[tokio::test]
    async fn a_hand_whose_harness_may_share_or_is_independent_is_cloned() {
        for (sessions, flags) in [
            ("shared", &[("harness-share", "a")][..]),
            ("independent", &[][..]),
        ] {
            let (_root, does) = with_harness(sessions, flags);
            // It gets as far as starting the clone, which NoSpawn refuses.
            let mensor_protocol::Reply::Error(error) = clone_reply(&does).await else {
                panic!("NoSpawn started a clone");
            };
            assert!(
                error.contains("could not be started"),
                "{sessions}: {error}"
            );
        }
    }
}
