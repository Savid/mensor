//! A daemon's lifecycle: who it is, and how `stop` ends it.
//!
//! The daemon writes an identity record, `<dir>/daemon.json`, once its keeper holds the socket's lock: its pid, what
//! tells it from another process with that pid, and a random nonce. Its keeper removes it once the daemon and all it
//! started have ended.
//!
//! `stop` asks the daemon to end and waits for it and its keeper to go. Past its deadline it kills the daemon, when the
//! record's pid is still the record's process, so a reused pid is never killed, and the keeper then ends what
//! the daemon started. A daemon whose session directory is removed ends itself the same way, since no `stop` finds it.

use std::fs::OpenOptions;
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, kill_process};
use serde::{Deserialize, Serialize};

use crate::Harness;
use crate::daemon::{Paths, hold, serving};
use crate::system::{self, Found};

pub use crate::system::{exit_of, kill_session};

/// How long `stop` waits for the daemon to end before killing it, in milliseconds, when not told.
pub const STOP_TIMEOUT_MS: u64 = 5000;
/// The longest `stop --timeout` may ask for, in milliseconds.
pub const STOP_TIMEOUT_MAX_MS: u64 = 600_000;
/// How long `stop` waits for a killed daemon, and all it started, to be gone.
const KILL_WAIT: Duration = Duration::from_secs(5);

/// How long `kill_session`, and an end of what a killed keeper left, wait for what they killed to be gone.
pub(crate) const SESSION_WAIT: Duration = Duration::from_secs(1);

/// What a daemon says about itself in `<dir>/daemon.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    /// The daemon's process ID.
    pub pid: u32,
    /// What tells its process from another with the same pid: on Linux the clock ticks since boot when it started, from
    /// `/proc/<pid>/stat`, on macOS the pid's version.
    pub start: u64,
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
}

impl Left {
    pub(crate) fn runs(&self) -> bool {
        system::look(self.pid) == Found::Runs(self.start)
    }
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
            nonce,
            keeper,
            left: Vec::new(),
        })
    }

    /// Writes the record, replacing a stale one: the caller holds the socket's lock, so no daemon owns it.
    pub fn write(&self, paths: &Paths) -> std::io::Result<()> {
        match std::fs::remove_file(&paths.record) {
            Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&paths.record)?;
        let text = serde_json::to_string(self).map_err(std::io::Error::other)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()
    }

    /// The record in `paths`, if there is a readable one.
    pub fn read(paths: &Paths) -> Option<Record> {
        let file = OpenOptions::new().read(true).open(&paths.record).ok()?;
        let mut text = String::new();
        file.take(4096).read_to_string(&mut text).ok()?;
        serde_json::from_str(&text).ok()
    }

    /// Whether the record in `paths` is still this one: a daemon started since has written its own.
    pub(crate) fn kept(&self, paths: &Paths) -> bool {
        Record::read(paths).is_some_and(|r| r.nonce == self.nonce)
    }

    /// Removes the socket and the record if the record is still this one, as the keeper does when all has ended.
    pub fn leave(&self, paths: &Paths) {
        if self.kept(paths) {
            let _ = std::fs::remove_file(&paths.socket);
            let _ = std::fs::remove_file(&paths.record);
        }
    }

    /// Whether the process the record names still runs.
    pub fn alive(&self) -> bool {
        system::look(self.pid) == Found::Runs(self.start)
    }

    /// Lets the keeper go on, if something stopped it, as ^Z does to a `serve` in a terminal: it could end nothing.
    pub(crate) fn wake_keeper(&self) {
        if let Some(keeper) = i32::try_from(self.keeper).ok().and_then(Pid::from_raw) {
            let _ = kill_process(keeper, Signal::CONT);
        }
    }

    /// Checks that the record names a live process, its own; why not, otherwise.
    pub fn verify(&self) -> Result<(), String> {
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
    use std::fmt::Write as _;
    let mut bytes = [0u8; 16];
    let random = std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut bytes));
    if random.is_err() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        bytes = (now ^ (u128::from(std::process::id()) << 64)).to_le_bytes();
    }
    bytes.iter().fold(String::with_capacity(32), |mut hex, b| {
        let _ = write!(hex, "{b:02x}");
        hex
    })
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
    let mut pause = Duration::from_millis(5);
    loop {
        let anothers = || {
            let now = Record::read(paths);
            now.is_some_and(|now| record.is_some_and(|r| r.nonce != now.nonce))
        };
        if !record.is_some_and(Record::alive) && (!serving(paths) || anothers()) {
            return true;
        }
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        std::thread::sleep(pause.min(deadline - now));
        pause = (pause * 2).min(Duration::from_millis(100));
    }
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

/// Ends what is left of the last session in `dir`, its scratch folders too. Only while holding the socket's lock.
pub(crate) fn settle<H: Harness>(paths: &Paths, dir: &Path) -> Settled {
    let settled = Record::read(paths).map(|mut last| {
        last.left.retain(Left::runs);
        // The daemon does this itself when it outlives its keeper.
        if last.pid != std::process::id() {
            let _ = last.kill();
        }
        Settled {
            ended: system::end_marked(&last),
            left: last.left,
        }
    });
    clear::<H>(dir);
    settled.unwrap_or_default()
}

/// Ends and removes what a gone daemon left, but its record while something runs on that could not be ended. Done under
/// the start lock, so it cannot remove the files of a daemon another client is starting; skipped if that lock stays
/// taken, or another daemon runs by now.
pub(crate) fn clean<H: Harness>(paths: &Paths, dir: &Path) -> Settled {
    let Ok(start) = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&paths.lock)
    else {
        return Settled::default();
    };
    let deadline = Instant::now() + Duration::from_secs(1);
    while start.try_lock().is_err() {
        if Instant::now() >= deadline {
            return Settled::default();
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let Ok(_held) = hold(paths) else {
        return Settled::default();
    };
    let settled = settle::<H>(paths, dir);
    let _ = std::fs::remove_file(&paths.socket);
    if settled.left.is_empty() {
        let _ = std::fs::remove_file(&paths.record);
    }
    let _ = std::fs::remove_file(&paths.socket_lock);
    settled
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
        me.write(&paths).unwrap();
        assert_eq!(Record::read(&paths), Some(me.clone()));
        std::fs::write(&paths.socket, "").unwrap();
        later.leave(&paths);
        assert!(paths.record.exists() && paths.socket.exists());
        me.leave(&paths);
        assert!(!paths.record.exists() && !paths.socket.exists());
    }
}
