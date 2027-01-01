//! A daemon's lifecycle: who it is, and how `stop` ends it.
//!
//! The daemon writes an identity record, `<dir>/daemon.json`, once its keeper holds the socket's lock: its pid, what
//! tells it from another process with that pid, the boot that counts in, and a random nonce. Its keeper removes it once
//! the daemon and all it started have ended, and otherwise writes there what is left.
//!
//! `stop` asks the daemon to end and waits for it and its keeper to go. Past its deadline it kills the daemon, when the
//! record's pid is still the record's process, so a reused pid is never killed, and the keeper then ends what
//! the daemon started. A daemon whose session directory is removed ends itself the same way, since no `stop` finds it.
//!
//! That nothing is left is said by `settle` alone, under the socket's lock. What it cannot look at is an error, and so is
//! what it cannot write down: a record says what is left, or cannot be read. The session's files, which any program of
//! the user may have replaced, are opened by `open` alone, which never waits.

use std::fs::{File, OpenOptions};
use std::hash::{BuildHasher, RandomState};
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::{Duration, Instant};

use rustix::fs::OFlags;
use rustix::process::{Pid, Signal, kill_process};
use serde::{Deserialize, Serialize};

use crate::Harness;
use crate::daemon::{Paths, hold, serving};
use crate::system::{self, Found};

pub use crate::system::{exit_of, kill_session};
#[cfg(target_os = "linux")]
pub use crate::system::{kill_once, session_left};

/// How long `stop` waits for the daemon to end before killing it, in milliseconds, when not told.
pub const STOP_TIMEOUT_MS: u64 = 5000;
/// The longest `stop --timeout` may ask for, in milliseconds.
pub const STOP_TIMEOUT_MAX_MS: u64 = 600_000;
/// How long `stop` waits for a killed daemon, and all it started, to be gone, and for others to let go of the locks.
const KILL_WAIT: Duration = Duration::from_secs(5);
/// The longest from one look at a lock to the next.
const LOOKS: Duration = Duration::from_millis(20);

/// The longest record there is, in bytes: room for the names of thousands of processes left.
const RECORD_MAX: u64 = 1 << 20;
/// The most of those that `stop` names.
const NAMED: usize = 16;

/// How long `kill_session` waits for what it killed to be gone.
pub(crate) const SESSION_WAIT: Duration = Duration::from_secs(1);

/// What a daemon says about itself in `<dir>/daemon.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    /// The daemon's process ID.
    pub pid: u32,
    /// What tells its process from another with the same pid: on Linux the clock ticks since boot when it started, from
    /// `/proc/<pid>/stat`, on macOS the pid's version.
    pub start: u64,
    /// The boot in which all of this counts: pids, and what tells their processes apart, start again in the next. Empty
    /// where the system does not name it.
    pub boot: String,
    /// Random, so no two records are the same. It finds what the daemon started should its keeper be killed.
    pub nonce: String,
    /// The keeper's process ID.
    pub keeper: u32,
    /// What the keeper could not end.
    pub left: Vec<Left>,
}

/// A process the keeper could not end, such as another user's.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Left {
    pub(crate) pid: u32,
    pub(crate) start: u64,
    pub(crate) name: String,
    /// On macOS, what marks also what it starts: see `system::still`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) coalition: Option<u64>,
}

impl std::fmt::Display for Left {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.name, self.pid)
    }
}

impl Record {
    /// This process's record, with the nonce its keeper gave it.
    pub fn mine() -> std::io::Result<Record> {
        let pid = std::process::id();
        let Found::Runs(start) = system::look(pid) else {
            return Err(std::io::Error::other("the system does not show me"));
        };
        let (nonce, keeper) = system::mine();
        Ok(Record {
            pid,
            start,
            boot: system::boot()?,
            nonce,
            keeper,
            left: Vec::new(),
        })
    }

    /// Writes the record, replacing a stale one: the caller holds the socket's lock, so no daemon owns it. It is there
    /// whole or not at all. If it cannot be written, as on a full disk, the one that is there is emptied, which takes no
    /// room: it says too little, and one that cannot be read fails every `stop` and start.
    pub fn write(&self, paths: &Paths) -> std::io::Result<()> {
        self.replace(paths).inspect_err(|_| {
            // Whoever called says why it was not written.
            let old = open(&paths.record, OpenOptions::new().write(true));
            let _ = old.and_then(|old| old.set_len(0));
        })
    }

    fn replace(&self, paths: &Paths) -> io::Result<()> {
        let part = paths.record.with_extension("part");
        match std::fs::remove_file(&part) {
            Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&part)?;
        let text = serde_json::to_string(self).map_err(std::io::Error::other)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&part, &paths.record)
    }

    /// The record in `paths`, if there is one. One that cannot be read is an error: it may name what still runs.
    pub fn read(paths: &Paths) -> std::io::Result<Option<Record>> {
        let read = || {
            let mut text = Vec::new();
            let file = open(&paths.record, OpenOptions::new().read(true))?;
            file.take(RECORD_MAX + 1).read_to_end(&mut text)?;
            if text.len() as u64 > RECORD_MAX {
                return Err(io::Error::other(format!("longer than {RECORD_MAX} bytes")));
            }
            Ok(serde_json::from_slice(&text)?)
        };
        match read() {
            Ok(record) => Ok(Some(record)),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(io::Error::new(
                e.kind(),
                format!(
                    "cannot read {}: {e}; remove it once nothing that the last daemon started runs",
                    paths.record.display()
                ),
            )),
        }
    }

    /// Whether it was written since the machine started. That the system named its boot then and does not now, or the
    /// other way round, says nothing.
    fn is_of_this_boot(&self) -> io::Result<bool> {
        let boot = system::boot()?;
        if boot.is_empty() != self.boot.is_empty() {
            return Err(io::Error::other(
                "daemon.json may be from before the machine was started, or not",
            ));
        }
        Ok(boot == self.boot)
    }

    /// Whether the record in `paths` is still this one: a daemon started since has written its own.
    pub(crate) fn kept(&self, paths: &Paths) -> bool {
        matches!(Record::read(paths), Ok(Some(r)) if r.nonce == self.nonce)
    }

    /// Removes the socket and the record if the record is still this one, as the keeper does when all has ended.
    pub fn leave(&self, paths: &Paths) {
        if self.kept(paths) {
            let _ = std::fs::remove_file(&paths.socket);
            let _ = std::fs::remove_file(&paths.record);
        }
    }

    /// Whether the process the record names still runs, as far as can be told.
    pub fn alive(&self) -> bool {
        self.is_of_this_boot().unwrap_or(true) && system::look(self.pid) == Found::Runs(self.start)
    }

    /// Lets the keeper go on, if something stopped it, as ^Z does to a `serve` in a terminal: it could end nothing.
    pub(crate) fn wake_keeper(&self) {
        if self.is_of_this_boot().unwrap_or(false)
            && let Some(keeper) = i32::try_from(self.keeper).ok().and_then(Pid::from_raw)
        {
            let _ = kill_process(keeper, Signal::CONT);
        }
    }

    /// Checks that the record names a live process, its own; why not, otherwise.
    pub fn verify(&self) -> Result<(), String> {
        if !self.is_of_this_boot().map_err(|e| e.to_string())? {
            return Err("it is from before the machine was started".to_owned());
        }
        match system::look(self.pid) {
            Found::Runs(start) if start == self.start => Ok(()),
            Found::Hidden => Ok(()),
            Found::Runs(_) => Err(format!("process {} is another one by now", self.pid)),
            Found::Nothing => Err(format!("no process {} is running", self.pid)),
        }
    }

    /// Kills the daemon, if the record checks out; its keeper then ends what it started.
    pub(crate) fn kill(&self) -> Result<(), String> {
        self.verify()?;
        system::kill(self.pid, self.start)
            .map_err(|e| format!("cannot kill process {}: {e}", self.pid))
    }
}

/// 128 random bits as hex, from the kernel, or from the time and pid where it has none to give.
pub(crate) fn nonce() -> String {
    random_hex(16).unwrap_or_else(|_| {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        format!("{:032x}", now ^ (u128::from(std::process::id()) << 64))
    })
}

/// `bytes` random bytes as hex, which no one can guess, from the system's random source.
pub fn random_hex(bytes: usize) -> Result<String, String> {
    use std::fmt::Write as _;
    let mut read = vec![0u8; bytes];
    File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut read))
        .map_err(|e| format!("cannot read /dev/urandom: {e}"))?;
    Ok(read.iter().fold(String::new(), |mut hex, b| {
        let _ = write!(hex, "{b:02x}");
        hex
    }))
}

/// How a stop ended.
#[derive(Debug, PartialEq, Eq)]
pub enum Ended {
    /// No daemon was running.
    None,
    /// The daemon ended when asked.
    Asked,
    /// The daemon did not end in time and was killed.
    Killed,
}

/// Waits until the daemon in `paths` is gone, or `deadline`: the process `record` names, if any, has ended, and its
/// keeper has let go of the socket's lock, or another daemon has it by now, as its record says. True once it is.
pub fn wait_gone(paths: &Paths, record: Option<&Record>, deadline: Instant) -> bool {
    loop {
        let anothers = || {
            let now = Record::read(paths).ok().flatten();
            now.is_some_and(|now| record.is_some_and(|r| r.nonce != now.nonce))
        };
        if !record.is_some_and(Record::alive) && (!serving(paths) || anothers()) {
            return true;
        }
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        pause(LOOKS.min(deadline - now));
    }
}

/// Waits for any part of `most`. Looks at even steps could each time meet one who takes the lock as evenly, and never find it
/// free.
fn pause(most: Duration) {
    let [part, ..] = RandomState::new().hash_one(()).to_ne_bytes();
    std::thread::sleep(most * u32::from(part) / u32::from(u8::MAX));
}

/// Kills the daemon `record` names, if it verifies, and waits for it and all it started to be gone.
pub fn kill(paths: &Paths, record: Option<&Record>, waited_ms: u64) -> Result<(), String> {
    let record = record.ok_or_else(|| {
        format!("the daemon did not stop within {waited_ms} ms, and it left no record to kill it by; not killing it")
    })?;
    record.wake_keeper();
    // One that does not check out may have ended just now, its keeper still at work.
    let killed = match record.kill() {
        Ok(()) => format!("process {} was killed", record.pid),
        Err(why) => format!("its record does not check out ({why}); not killing it"),
    };
    if wait_gone(paths, Some(record), Instant::now() + KILL_WAIT) {
        return Ok(());
    }
    Err(format!(
        "the daemon did not stop within {waited_ms} ms, and {killed}; it, or its keeper {}, is still there {} s later; see its log",
        record.keeper,
        KILL_WAIT.as_secs()
    ))
}

/// Removes the harness's scratch folders from the session directory `dir`.
pub(crate) fn clear<H: Harness>(dir: &Path) {
    for folder in H::SCRATCH {
        let _ = std::fs::remove_dir_all(dir.join(folder));
    }
}

/// What was left of the last session.
#[derive(Default)]
pub(crate) struct Settled {
    /// Whether a killed keeper had left anything, ended now.
    pub(crate) ended: bool,
    /// What could not be ended, and still runs.
    pub(crate) left: Vec<Left>,
}

/// Ends what is left of the last session in `dir`, its scratch folders too, and keeps its record only while something
/// of it runs on. Only while holding the socket's lock.
///
/// It fails if it cannot be told what is left, as when the record cannot be read: it is kept then.
pub(crate) fn settle<H: Harness>(paths: &Paths, dir: &Path) -> io::Result<Settled> {
    let mut settled = Settled::default();
    if let Some(mut last) = Record::read(paths)?
        && last.is_of_this_boot()?
    {
        // The daemon does this itself when it outlives its keeper.
        if last.pid != std::process::id() {
            let _ = last.kill();
        }
        settled = system::end_marked(&last)?;
        last.left = still_or(last.left, settled.left);
        if !last.left.is_empty() {
            last.write(paths)?;
        }
        settled.left = last.left;
    }
    clear::<H>(dir);
    if settled.left.is_empty() {
        match std::fs::remove_file(&paths.record) {
            Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    Ok(settled)
}

/// What of `before`, which an earlier end left, still runs, and what the last end could not end, `now`.
pub(crate) fn still_or(before: Vec<Left>, mut now: Vec<Left>) -> Vec<Left> {
    for left in system::still(before) {
        if !now.contains(&left) {
            now.push(left);
        }
    }
    now
}

/// Ends and removes what a gone daemon left: see [`settle`]. Done under the start lock, so it cannot remove the files of
/// a daemon another client is starting. If another daemon runs by now, its keeper has done this, and its record says
/// what was left.
///
/// It fails if neither can be made sure of for a while, as whoever holds a lock may be at work on what is left.
pub(crate) fn clean<H: Harness>(paths: &Paths, dir: &Path) -> io::Result<Settled> {
    let start = match open_lock(&paths.lock) {
        // There is no session directory.
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Settled::default()),
        start => start?,
    };
    let deadline = Instant::now() + KILL_WAIT;
    let _held = loop {
        let held = start.try_lock().map_err(io::Error::from);
        match held.and_then(|()| hold(paths)) {
            Ok(held) => break held,
            Err(e) if !matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::AddrInUse) => {
                return Err(e);
            }
            Err(e) if Instant::now() >= deadline => {
                let why = "another process holds the session's locks";
                return Err(io::Error::new(e.kind(), why));
            }
            Err(_) => {}
        }
        if let Some(now) = Record::read(paths)?
            && now.pid != std::process::id()
            && now.verify().is_ok()
        {
            return Ok(Settled {
                ended: false,
                left: system::still(now.left),
            });
        }
        pause(LOOKS);
    };
    let settled = settle::<H>(paths, dir)?;
    let _ = std::fs::remove_file(&paths.socket);
    let _ = std::fs::remove_file(&paths.socket_lock);
    Ok(settled)
}

/// Opens a file of a session's: a plain one, or it fails, and never waits, as for a named pipe's other end.
pub(crate) fn open(path: &Path, options: &mut OpenOptions) -> io::Result<File> {
    let odd = || io::Error::other(format!("{} is no plain file", path.display()));
    // A socket cannot be opened at all, and a device may act on it.
    if std::fs::symlink_metadata(path).is_ok_and(|told| !told.is_file()) {
        return Err(odd());
    }
    let flags = OFlags::NONBLOCK | OFlags::NOFOLLOW;
    let file = options
        .custom_flags(flags.bits().cast_signed())
        .open(path)?;
    if file.metadata()?.is_file() {
        Ok(file)
    } else {
        Err(odd())
    }
}

/// Opens the lock at `path`, which is made if need be.
pub(crate) fn open_lock(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    open(path, options.create(true).truncate(false).write(true))
}

/// The names of what is `left`, the first of them if there are many.
pub(crate) fn names(left: &[Left]) -> String {
    let named: Vec<String> = left.iter().take(NAMED).map(ToString::to_string).collect();
    let more = match left.len().saturating_sub(NAMED) {
        0 => String::new(),
        more => format!(" and {more} more"),
    };
    named.join(", ") + &more
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_checks_out_only_for_its_own_process() {
        let me = Record::mine().unwrap();
        assert!(me.alive());
        assert_eq!(me.nonce.len(), 32);
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        assert!(me.verify().is_ok());
        let mut later = me.clone();
        later.start += 1;
        later.nonce = "another daemon's".to_owned();
        assert!(!later.alive());
        assert!(later.verify().unwrap_err().contains("another one"));
        let mut earlier = me.clone();
        earlier.boot = "another".to_owned();
        assert!(!earlier.alive());
        assert!(earlier.verify().unwrap_err().contains("before the machine"));
        me.write(&paths).unwrap();
        assert_eq!(Record::read(&paths).unwrap(), Some(me.clone()));
        // One that cannot be replaced says nothing any more.
        let part = paths.record.with_extension("part");
        std::fs::create_dir(&part).unwrap();
        later.write(&paths).unwrap_err();
        Record::read(&paths).unwrap_err();
        std::fs::remove_dir(&part).unwrap();
        me.write(&paths).unwrap();
        std::fs::write(&paths.socket, "").unwrap();
        later.leave(&paths);
        assert!(paths.record.exists() && paths.socket.exists());
        me.leave(&paths);
        assert!(!paths.record.exists() && !paths.socket.exists());
    }
}
