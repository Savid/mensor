//! A daemon's lifecycle: who it is, and how `stop` ends it.
//!
//! The daemon writes an identity record, `<dir>/daemon.json`, once it holds the socket's lock: its pid, its start
//! time in clock ticks since boot (`/proc/<pid>/stat` field 22) and a random nonce. Its keeper removes it once the
//! daemon and all it started have ended.
//!
//! `stop` asks the daemon to end and waits for it and its keeper to go. Past its deadline it kills the daemon, when the
//! record's pid still runs with the record's start time, so a reused pid is never killed, and the keeper then ends what
//! the daemon started. A daemon whose session directory is removed ends itself the same way, since no `stop` finds it.

use std::fs::OpenOptions;
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, getsid, kill_process, kill_process_group, test_kill_process};
use serde::{Deserialize, Serialize};

use crate::Harness;
use crate::daemon::{Paths, serving};

/// How long `stop` waits for the daemon to end before killing it, in milliseconds, when not told.
pub const STOP_TIMEOUT_MS: u64 = 5000;
/// The longest `stop --timeout` may ask for, in milliseconds.
pub const STOP_TIMEOUT_MAX_MS: u64 = 600_000;
/// How long `stop` waits for a killed daemon, and all it started, to be gone.
const KILL_WAIT: Duration = Duration::from_secs(5);

/// How long `kill_session` waits for what it killed to be gone.
const SESSION_WAIT: Duration = Duration::from_secs(1);

/// What a daemon says about itself in `<dir>/daemon.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    /// The daemon's process ID.
    pub pid: u32,
    /// Clock ticks since boot when the process started, from `/proc/<pid>/stat`.
    pub start: u64,
    /// Random, so no two records are the same.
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

    /// Whether the process the record names still runs: its pid with the same start time, not a zombie.
    pub fn alive(&self) -> bool {
        stat(self.pid).is_some_and(|(state, start)| start == self.start && state != 'Z')
    }

    /// The process the record names, for a signal.
    fn process(&self) -> Option<Pid> {
        i32::try_from(self.pid).ok().and_then(Pid::from_raw)
    }

    /// Checks that the record names a live process: its pid, started when the record says; why not, otherwise.
    pub fn verify(&self) -> Result<(), String> {
        match stat(self.pid) {
            // Where `/proc` hides what one may not trace (`hidepid`), it hides a daemon, which is closed so.
            None if (self.process()).is_some_and(|pid| test_kill_process(pid).is_ok()) => Ok(()),
            None => Err(format!("no process {} is running", self.pid)),
            Some((_, start)) if start != self.start => Err(format!(
                "process {} started at {start}, not at the record's {}",
                self.pid, self.start
            )),
            Some(('Z', _)) => Err(format!("process {} has exited", self.pid)),
            Some(_) => Ok(()),
        }
    }

    /// Kills the daemon, if the record checks out; its keeper then ends what it started.
    pub(crate) fn kill(&self) -> Result<(), String> {
        self.verify()?;
        let pid = (self.process()).ok_or("the record's pid is not a process id")?;
        match kill_process(pid, Signal::KILL) {
            Ok(()) | Err(rustix::io::Errno::SRCH) => Ok(()),
            Err(e) => Err(format!("cannot kill process {}: {e}", self.pid)),
        }
    }
}

/// A process, from fields 1 and 3 to 6 of its `/proc/<pid>/stat`.
pub(crate) struct Process {
    pub(crate) pid: i32,
    zombie: bool,
    pub(crate) parent: i32,
    group: i32,
    session: i32,
}

/// Every process there is.
pub(crate) fn processes() -> impl Iterator<Item = Process> {
    let all = std::fs::read_dir("/proc").into_iter().flatten().flatten();
    all.filter_map(|entry| {
        let pid = entry.file_name().to_str()?.parse().ok()?;
        let text = std::fs::read_to_string(entry.path().join("stat")).ok()?;
        // Past its name, which may hold anything.
        let mut fields = text[text.rfind(')')? + 1..].split_whitespace();
        let zombie = fields.next()? == "Z";
        let mut next = || fields.next()?.parse().ok();
        Some(Process {
            pid,
            zombie,
            parent: next()?,
            group: next()?,
            session: next()?,
        })
    })
}

/// Kills each of `found` with its whole process group, so that none starts another meanwhile. One in this process's own
/// session is killed alone: its group may hold this process, or one that is not its.
pub(crate) fn kill_all(found: impl IntoIterator<Item = Process>) {
    let mine = getsid(None).ok().map(|s| s.as_raw_nonzero().get());
    let mut groups = Vec::new();
    for process in found {
        if Some(process.session) != mine {
            groups.push(process.group);
        } else if let Some(pid) = Pid::from_raw(process.pid) {
            let _ = kill_process(pid, Signal::KILL);
        }
    }
    groups.sort_unstable();
    groups.dedup();
    for group in groups.into_iter().filter_map(Pid::from_raw) {
        let _ = kill_process_group(group, Signal::KILL);
    }
}

/// Kills every process in `session`, a shell's background jobs in groups of their own included, and waits for them to
/// be gone, looking again for what started meanwhile. Only while its leader is unreaped, so its id cannot name another.
pub fn kill_session(session: Pid) {
    let id = session.as_raw_nonzero().get();
    let until = Instant::now() + SESSION_WAIT;
    let mut pause = Duration::from_millis(1);
    loop {
        let mut left = processes()
            .filter(|p| p.session == id && !p.zombie)
            .peekable();
        if left.peek().is_none() {
            return;
        }
        kill_all(left);
        if Instant::now() >= until {
            return;
        }
        std::thread::sleep(pause);
        pause = (pause * 2).min(Duration::from_millis(50));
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
    // One that does not check out may have ended just now, its keeper still at work.
    let killed = match record.kill() {
        Ok(()) => format!("process {} was killed", record.pid),
        Err(why) => format!("its record does not check out ({why}); not killing it"),
    };
    if wait_gone(paths, Some(record), Instant::now() + KILL_WAIT) {
        return Ok(());
    }
    Err(format!(
        "the daemon did not stop within {waited_ms} ms, and {killed}; it, or what it started, is still there {} s later",
        KILL_WAIT.as_secs()
    ))
}

/// Removes the harness's scratch folders from the session directory `dir`.
pub(crate) fn clear<H: Harness>(dir: &Path) {
    for folder in H::SCRATCH {
        let _ = std::fs::remove_dir_all(dir.join(folder));
    }
}

/// Removes what a gone daemon left: the socket, its lock, the record and the scratch folders. Done under the start lock, so it cannot
/// remove the files of a daemon another client is starting; skipped if that lock stays taken.
pub(crate) fn clean<H: Harness>(paths: &Paths, dir: &Path) {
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
        clear::<H>(dir);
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
