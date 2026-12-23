//! A daemon's lifecycle: who it is, and how `stop` ends it.
//!
//! The daemon writes an identity record, `<dir>/daemon.json`, once it holds the socket's lock: its pid, its start
//! time in clock ticks since boot (`/proc/<pid>/stat` field 22) and a random nonce it keeps in memory, so it removes
//! only its own record when it exits.
//!
//! `stop` asks the daemon to end and waits for it to go. Past its deadline it kills the daemon's process group, and
//! each session a child of the daemon leads, when the record's pid still runs with the record's start time, so a reused
//! pid is never killed. A daemon whose session directory is removed ends itself the same way, since no `stop` finds it.

use std::fs::OpenOptions;
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, getpgid, getpid, getsid, kill_process, kill_process_group};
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

    /// Removes the socket and the record if the record is still this one, as the daemon does when it exits: a directory
    /// removed and made again may hold another's.
    pub fn leave(&self, paths: &Paths) {
        if Record::read(paths).is_some_and(|r| r.nonce == self.nonce) {
            let _ = std::fs::remove_file(&paths.socket);
            let _ = std::fs::remove_file(&paths.record);
        }
    }

    /// Whether the process the record names still runs: its pid with the same start time, not a zombie.
    pub fn alive(&self) -> bool {
        stat(self.pid).is_some_and(|(state, start)| start == self.start && state != 'Z')
    }

    /// Checks that the record names a live process: its pid, started when the record says; why not, otherwise.
    pub fn verify(&self) -> Result<(), String> {
        match stat(self.pid) {
            None => Err(format!("no process {} is running", self.pid)),
            Some((_, start)) if start != self.start => Err(format!(
                "process {} started at {start}, not at the record's {}",
                self.pid, self.start
            )),
            Some(('Z', _)) => Err(format!("process {} has exited", self.pid)),
            Some(_) => Ok(()),
        }
    }

    /// Kills each session a child of the daemon leads, then the daemon's process group, or the daemon alone when it
    /// leads none. Only after `verify`.
    pub(crate) fn kill(&self) -> Result<(), String> {
        let pid = i32::try_from(self.pid)
            .ok()
            .and_then(Pid::from_raw)
            .ok_or("the record's pid is not a process id")?;
        // A child that leads a session of its own, such as a terminal's shell, is outside the daemon's group. It is
        // killed first, while the daemon has not reaped it, so its id is still its own.
        let daemon = pid.as_raw_nonzero().get();
        for child in processes().filter(|p| p.parent == daemon && p.session == p.pid) {
            if let Some(session) = Pid::from_raw(child.pid) {
                kill_session(session);
            }
        }
        let killed = if getpgid(Some(pid)).is_ok_and(|group| group == pid) {
            kill_process_group(pid, Signal::KILL)
        } else {
            kill_process(pid, Signal::KILL)
        };
        match killed {
            // It may end by itself meanwhile, as when the program it waited on was killed above.
            Ok(()) | Err(rustix::io::Errno::SRCH) => Ok(()),
            Err(e) => Err(format!("cannot kill process {}: {e}", self.pid)),
        }
    }
}

/// A process, from fields 1 and 4 to 6 of its `/proc/<pid>/stat`.
struct Process {
    pid: i32,
    parent: i32,
    group: i32,
    session: i32,
}

/// Every process there is.
fn processes() -> impl Iterator<Item = Process> {
    let all = std::fs::read_dir("/proc").into_iter().flatten().flatten();
    all.filter_map(|entry| {
        let pid = entry.file_name().to_str()?.parse().ok()?;
        let text = std::fs::read_to_string(entry.path().join("stat")).ok()?;
        // Past its name, which may hold anything, and its state.
        let mut fields = text[text.rfind(')')? + 1..].split_whitespace().skip(1);
        let mut next = || fields.next()?.parse().ok();
        Some(Process {
            pid,
            parent: next()?,
            group: next()?,
            session: next()?,
        })
    })
}

/// Kills every process group in `session`, a shell's background jobs in groups of their own included. Only while its
/// leader is unreaped, so its id cannot name another.
pub fn kill_session(session: Pid) {
    let id = session.as_raw_nonzero().get();
    let mut groups: Vec<i32> = (processes().filter(|p| p.session == id))
        .map(|p| p.group)
        .collect();
    groups.sort_unstable();
    groups.dedup();
    for group in groups.into_iter().filter_map(Pid::from_raw) {
        let _ = kill_process_group(group, Signal::KILL);
    }
}

/// Kills what is left in this daemon's session outside its own process group, as a process it started leaves when it
/// dies without ending what it ran itself. Nothing, for a daemon that leads no session: the rest of it is another's.
pub fn kill_strays() {
    let me = getpid();
    if getsid(None) != Ok(me) {
        return;
    }
    let id = me.as_raw_nonzero().get();
    let mut groups: Vec<i32> = (processes().filter(|p| p.session == id && p.group != id))
        .map(|p| p.group)
        .collect();
    groups.sort_unstable();
    groups.dedup();
    for group in groups.into_iter().filter_map(Pid::from_raw) {
        let _ = kill_process_group(group, Signal::KILL);
    }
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
    if let Err(why) = record.verify() {
        // It may have ended just now.
        if wait_gone(paths, Some(record), Instant::now()) {
            return Ok(());
        }
        return Err(format!(
            "the daemon did not stop within {waited_ms} ms, and its record does not check out ({why}); not killing it"
        ));
    }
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
    fn a_record_checks_out_only_with_its_start_time() {
        let me = Record::mine().unwrap();
        assert!(me.alive());
        assert_eq!(me.nonce.len(), 32);
        let dir = std::path::Path::new("/tmp")
            .join(format!("harness-kit-session-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let paths = Paths::new(&dir);
        assert!(me.verify().is_ok());
        let mut later = me.clone();
        later.start += 1;
        later.nonce = "another daemon's".to_owned();
        assert!(!later.alive());
        assert!(later.verify().unwrap_err().contains("started at"));
        me.write(&paths).unwrap();
        assert_eq!(Record::read(&paths), Some(me.clone()));
        std::fs::write(&paths.socket, "").unwrap();
        later.leave(&paths);
        assert!(paths.record.exists() && paths.socket.exists());
        me.leave(&paths);
        assert!(!paths.record.exists() && !paths.socket.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
