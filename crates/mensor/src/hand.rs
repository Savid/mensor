//! Running hands: the flags, and the hands they describe.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use clap::Args;
use mensor_hand::{Capabilities, Core, Limits};
use mensor_hand_host::capabilities::screen::{self, Android, Guard, Policy, Screen};
use mensor_hand_host::capabilities::{
    Allow, Browser, BrowserSettings, Cloning, Commands, Disk, Files, Spawn, Started, copies,
    remove_tree,
};
use mensor_hand_host::{BoxFuture, Config, Dial, Ended, Error, Handle, WebSocket, boot};
use mensor_protocol::Name;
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
    /// What the hand can do: `commands`, `files`, `clone` and `browser`,
    /// and on Android `screen`.
    #[arg(long, value_delimiter = ',', default_value = "commands,files,clone")]
    capabilities: Vec<String>,
    /// The apps `screen` will not read or work, and the packages under
    /// each: while one is on the screen, it answers with only its name, and
    /// lets only back, home and wake through. An empty list denies none.
    #[arg(long, value_delimiter = ',', default_value = SCREEN_DENY)]
    screen_deny: Vec<String>,
    /// The only apps `screen` reads and works, when set: while anything else
    /// is in front or on the screen, it does as for a denied app, and it
    /// launches only these. The deny list still holds.
    #[arg(long, value_delimiter = ',')]
    screen_allow: Vec<String>,
    #[command(flatten)]
    browser: BrowserFlags,
}

/// How the `browser` capability reaches its browser, and what it may do.
#[derive(Args, Clone, Default)]
pub struct BrowserFlags {
    /// The Chromium to start. The first of chromium, chromium-browser,
    /// google-chrome-stable, google-chrome and chrome on PATH unless set.
    #[arg(long = "browser-bin", value_name = "PATH")]
    bin: Option<PathBuf>,
    /// Attach to a running browser at this `webSocketDebuggerUrl`, in place
    /// of starting one.
    #[arg(long = "browser-connect", value_name = "WS-URL")]
    connect: Option<String>,
    /// A profile directory that is kept, so sign-ins last. A new one each
    /// time the browser starts unless set. Relative to --dir.
    #[arg(long = "browser-profile", value_name = "DIR")]
    profile: Option<PathBuf>,
    /// The only hosts the browser may load anything from, in any tab, frame
    /// or worker, pages, redirects, images, scripts, fetches and web sockets
    /// included: `example.org` or `*.example.org`. Any public host unless
    /// set.
    #[arg(long = "browser-allow", value_name = "HOSTS", value_delimiter = ',')]
    allow: Vec<String>,
    /// Let the browser reach private networks too: loopback, LAN,
    /// link-local and Tailscale addresses, localhost, and local names. A host
    /// named in --browser-allow is reached without it.
    #[arg(long = "browser-private")]
    private: bool,
    /// Where downloads go, relative to --dir. Downloads are refused unless
    /// set.
    #[arg(long = "browser-downloads", value_name = "DIR")]
    downloads: Option<PathBuf>,
    /// The most megabytes downloads may take, those already in the
    /// directory included: 200 unless set.
    #[arg(long = "browser-download-max", value_name = "MB")]
    download_max: Option<u64>,
    /// Let the model run JavaScript in pages, with `eval`.
    #[arg(long = "browser-eval")]
    eval: bool,
    /// One more argument for the browser the hand starts. Repeat it for
    /// more.
    #[arg(long = "browser-arg", value_name = "ARG", allow_hyphen_values = true)]
    arg: Vec<String>,
}

impl BrowserFlags {
    fn settings(&self, dir: &std::path::Path) -> Result<BrowserSettings, String> {
        Ok(BrowserSettings {
            bin: self.bin.clone(),
            connect: self.connect.clone(),
            profile: self.profile.as_ref().map(|profile| dir.join(profile)),
            allow: Allow::new(&self.allow)?.private(self.private),
            downloads: self.downloads.as_ref().map(|downloads| dir.join(downloads)),
            download_max: self.download_max.unwrap_or(200).saturating_mul(1024 * 1024),
            eval: self.eval,
            args: self.arg.clone(),
        })
    }
}

/// [`screen::DEFAULT_DENY`], as the flag's default.
const SCREEN_DENY: &str = "org.telegram.messenger,com.discord,org.thoughtcrime.securesms,\
org.thunderdog.challegram,im.molly.app,org.telegram.plus,tw.nekomimi.nekogram,\
com.exteragram.messenger,app.nicegram,com.aliucord";

impl Does {
    /// A hand that works in `dir`, can do `capabilities`, and makes its
    /// clones in `clones`, or beside `dir` when that is `None`.
    pub fn new(dir: impl Into<PathBuf>, clones: Option<PathBuf>, capabilities: &[&str]) -> Self {
        Self {
            dir: dir.into(),
            clones,
            capabilities: capabilities.iter().map(|&name| name.to_owned()).collect(),
            screen_deny: screen::DEFAULT_DENY
                .iter()
                .map(|&name| name.to_owned())
                .collect(),
            screen_allow: Vec::new(),
            browser: BrowserFlags::default(),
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

    /// The capabilities asked for. `clone` starts each clone through
    /// `spawn`.
    pub fn capabilities(&self, spawn: &Arc<dyn Spawn>) -> Result<Capabilities, String> {
        let dir = self.dir()?;
        let mut capabilities = Capabilities::new();
        for capability in &self.capabilities {
            capabilities = match capability.as_str() {
                "commands" => capabilities.with(Commands::new(&dir).hide(CREDENTIALS)),
                "files" => capabilities.with(Files::new(Disk::new(&dir))),
                "clone" => capabilities.with(Cloning::new(&dir, self.clones()?, Arc::clone(spawn))),
                "screen" => {
                    let phone = Android::here().ok_or(
                        "the screen capability needs Android: there is no /system/bin/screencap",
                    )?;
                    let policy = Policy::deny(&self.screen_deny).allow(&self.screen_allow);
                    capabilities.with(Screen::new(Guard::new(phone, policy)))
                }
                "browser" => capabilities.with(Browser::new(self.browser.settings(&dir)?)),
                other => return Err(format!("this hand has no capability named {other}")),
            };
        }
        Ok(capabilities)
    }

    /// The same, for a clone working in `dir`: its clones go where this
    /// hand's do.
    pub fn of_clone(&self, dir: PathBuf) -> Result<Self, String> {
        Ok(Self {
            dir,
            clones: Some(self.clones()?),
            capabilities: self.capabilities.clone(),
            screen_deny: self.screen_deny.clone(),
            screen_allow: self.screen_allow.clone(),
            browser: self.browser.clone(),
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
            let of_clone = does.of_clone(copy.dir.clone())?;
            self.run(copy.mind, copy.hand, &of_clone, Some(copy.dir))?;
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
        let capabilities = does.capabilities(&spawn)?;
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

    #[test]
    fn the_screen_flag_denies_what_the_capability_does_by_default() {
        assert_eq!(
            SCREEN_DENY.split(',').collect::<Vec<_>>(),
            screen::DEFAULT_DENY
        );
    }

    struct Never;
    impl Spawn for Never {
        fn spawn(
            &self,
            _: Name,
            _: Name,
            _: PathBuf,
        ) -> BoxFuture<'_, Result<Box<dyn Started>, String>> {
            Box::pin(async { Err("no".to_owned()) })
        }
    }

    #[test]
    fn screen_is_refused_where_there_is_no_android() {
        let dir = tempfile::tempdir().unwrap();
        let does = Does::new(dir.path(), None, &["screen"]);
        let spawn: Arc<dyn Spawn> = Arc::new(Never);
        if std::path::Path::new("/system/bin/screencap").exists() {
            return;
        }
        let error = does.capabilities(&spawn).unwrap_err();
        assert!(error.contains("needs Android"), "{error}");
    }
}
