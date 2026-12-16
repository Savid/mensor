//! A daemon's lifecycle: who it is, and how `stop` ends it.
//!
//! The daemon writes an identity record, `<dir>/daemon.json` (0600, created exclusively once it holds the socket's
//! lock): its pid, its start time in clock ticks since boot (`/proc/<pid>/stat` field 22), the binary it runs and a
//! random nonce it keeps in memory, so it removes only its own record when it exits.
//!
//! `stop` asks the daemon to end and waits for it to go. Past its deadline it kills the daemon's process group, but
//! only when the record still names a live process that is this session's daemon: the same pid and start time, the
//! record's binary at `/proc/<pid>/exe`, `serve` as its last argument, and this session's `sock.lock` among its open
//! files. A record that fails any of these is never acted on, since anyone who can write the session directory can
//! write it.

use std::fs::OpenOptions;
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, getpgid, kill_process, kill_process_group};
use serde::{Deserialize, Serialize};

use crate::daemon::{Paths, serving};

/// How long `stop` waits for the daemon to end before killing it, in milliseconds, when not told.
pub const STOP_TIMEOUT_MS: u64 = 5000;
/// The longest `stop --timeout` may ask for, in milliseconds.
pub const STOP_TIMEOUT_MAX_MS: u64 = 600_000;
/// How long `stop` waits for a killed daemon to be gone.
const KILL_WAIT: Duration = Duration::from_secs(3);

/// What a daemon says about itself in `<dir>/daemon.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    /// The daemon's process ID.
    pub pid: u32,
    /// Clock ticks since boot when the process started, from `/proc/<pid>/stat`.
    pub start: u64,
    /// The binary the daemon runs.
    pub exe: PathBuf,
    /// Random, kept in the daemon's memory, so it removes only its own record.
    pub nonce: String,
}

impl Record {
    /// This process's record, with a fresh nonce.
    pub fn mine() -> std::io::Result<Record> {
        let pid = std::process::id();
        Ok(Record {
            pid,
            start: start_time(pid)
                .ok_or_else(|| std::io::Error::other("cannot read my start time"))?,
            exe: std::env::current_exe()?,
            nonce: nonce(),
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

    /// Removes the record if it is still this one, as the daemon does when it exits.
    pub fn remove_if_mine(&self, paths: &Paths) {
        if Record::read(paths).is_some_and(|r| r.nonce == self.nonce) {
            let _ = std::fs::remove_file(&paths.record);
        }
    }

    /// Whether the process the record names still runs: its pid with the same start time, not a zombie.
    pub fn alive(&self) -> bool {
        stat(self.pid).is_some_and(|(state, start)| start == self.start && state != 'Z')
    }

    /// Checks that the record names a live process that is this session's daemon; why not, otherwise.
    pub fn verify(&self, paths: &Paths) -> Result<(), String> {
        let proc = PathBuf::from(format!("/proc/{}", self.pid));
        match stat(self.pid) {
            None => return Err(format!("no process {} is running", self.pid)),
            Some((_, start)) if start != self.start => {
                return Err(format!(
                    "process {} started at {start}, not at the record's {}",
                    self.pid, self.start
                ));
            }
            Some(('Z', _)) => return Err(format!("process {} has exited", self.pid)),
            Some(_) => {}
        }
        let exe = std::fs::read_link(proc.join("exe"))
            .map_err(|e| format!("cannot read process {}'s binary: {e}", self.pid))?;
        let replaced = PathBuf::from(format!("{} (deleted)", self.exe.display()));
        if exe != self.exe && exe != replaced {
            return Err(format!(
                "process {} runs {}, not the record's {}",
                self.pid,
                exe.display(),
                self.exe.display()
            ));
        }
        let cmdline = std::fs::read(proc.join("cmdline")).unwrap_or_default();
        if cmdline.split(|b| *b == 0).rfind(|a| !a.is_empty()) != Some(b"serve") {
            return Err(format!("process {} is not a daemon (serve)", self.pid));
        }
        let lock =
            session_lock(paths).ok_or("this session's sock.lock is missing or not a plain file")?;
        let holds = std::fs::read_dir(proc.join("fd"))
            .map_err(|e| format!("cannot read process {}'s open files: {e}", self.pid))?
            .filter_map(Result::ok)
            .any(|fd| std::fs::read_link(fd.path()).is_ok_and(|p| p == lock));
        if !holds {
            return Err(format!(
                "process {} does not hold {}",
                self.pid,
                lock.display()
            ));
        }
        Ok(())
    }

    /// Kills the daemon's process group, or the daemon alone when it leads none. Only after `verify`.
    fn kill(&self) -> Result<(), String> {
        let pid = i32::try_from(self.pid)
            .ok()
            .and_then(Pid::from_raw)
            .ok_or("the record's pid is not a process id")?;
        let killed = if getpgid(Some(pid)).is_ok_and(|group| group == pid) {
            kill_process_group(pid, Signal::KILL)
        } else {
            kill_process(pid, Signal::KILL)
        };
        killed.map_err(|e| format!("cannot kill process {}: {e}", self.pid))
    }
}

/// The real path of this session's `sock.lock`, when it is a plain file and not a link to another.
fn session_lock(paths: &Paths) -> Option<PathBuf> {
    let meta = std::fs::symlink_metadata(&paths.socket_lock).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let dir = paths.socket_lock.parent()?.canonicalize().ok()?;
    Some(dir.join("sock.lock"))
}

/// The state and start time of `pid`, from `/proc/<pid>/stat`.
fn stat(pid: u32) -> Option<(char, u64)> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The command name, field 2, is in parentheses and may hold anything; the fields after its last `)` start at 3.
    let rest = &text[text.rfind(')')? + 1..];
    let mut fields = rest.split_whitespace();
    let state = fields.next()?.chars().next()?;
    let start = fields.nth(18)?.parse().ok()?;
    Some((state, start))
}

/// When `pid` started, in clock ticks since boot.
pub fn start_time(pid: u32) -> Option<u64> {
    stat(pid).map(|(_, start)| start)
}

/// 128 random bits as hex, from the kernel, or from the time and pid where it has none to give.
fn nonce() -> String {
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

/// Waits until no daemon remains in `paths`, or `deadline`: no one holds the socket's lock and the process `record`
/// names, if any, is gone. True when none remains.
pub fn wait_gone(paths: &Paths, record: Option<&Record>, deadline: Instant) -> bool {
    let mut pause = Duration::from_millis(5);
    loop {
        if !serving(paths) && !record.is_some_and(Record::alive) {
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

/// Kills the daemon `record` names, if it verifies, and waits for it to be gone.
pub fn kill(paths: &Paths, record: Option<&Record>, waited_ms: u64) -> Result<(), String> {
    let record = record.ok_or_else(|| {
        format!("the daemon did not stop within {waited_ms} ms, and it left no record to kill it by; not killing it")
    })?;
    record.verify(paths).map_err(|why| {
        format!("the daemon did not stop within {waited_ms} ms, and its record does not check out ({why}); not killing it")
    })?;
    record.kill()?;
    if wait_gone(paths, Some(record), Instant::now() + KILL_WAIT) {
        Ok(())
    } else {
        Err(format!(
            "process {} was killed but is still there after {} s",
            record.pid,
            KILL_WAIT.as_secs()
        ))
    }
}

/// Removes what a gone daemon left: the socket, its lock and the record. Done under the start lock, so it cannot
/// remove the files of a daemon another client is starting; skipped if that lock stays taken.
pub fn clean(paths: &Paths) {
    let Ok(start) = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&paths.lock)
    else {
        return;
    };
    let deadline = Instant::now() + Duration::from_secs(1);
    while start.try_lock().is_err() {
        if Instant::now() >= deadline {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    if !serving(paths) {
        for path in [&paths.socket, &paths.record, &paths.socket_lock] {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn my_record_checks_out_only_as_a_daemon() {
        let me = Record::mine().unwrap();
        assert!(me.alive());
        assert_eq!(me.nonce.len(), 32);
        let dir = std::path::Path::new("/tmp")
            .join(format!("harness-kit-session-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let paths = Paths::new(&dir);
        std::fs::write(&paths.socket_lock, b"").unwrap();
        // A test runner's last argument is not `serve`, and it does not hold the lock.
        assert!(me.verify(&paths).is_err());
        let mut later = me.clone();
        later.start += 1;
        later.nonce = "another daemon's".to_owned();
        assert!(!later.alive());
        assert!(later.verify(&paths).unwrap_err().contains("started at"));
        me.write(&paths).unwrap();
        assert_eq!(Record::read(&paths), Some(me.clone()));
        later.remove_if_mine(&paths);
        assert!(paths.record.exists());
        me.remove_if_mine(&paths);
        assert!(!paths.record.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stat_reads_past_a_name_with_parentheses() {
        assert!(start_time(std::process::id()).is_some());
        assert_eq!(start_time(u32::MAX), None);
    }
}
