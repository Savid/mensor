//! The threads this session started, kept in `ledger.json` in the session directory (mode 0600) so that a daemon
//! started again, after a crash or a restart, knows them: a `key` the caller gave once never starts a second
//! thread, and a follow-up sent again goes under the same idempotency key, which follows from what it has taken.

use std::fs;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

const FILE: &str = "ledger.json";
/// The most threads kept; past it, the oldest settled ones go.
const KEPT: usize = 200;

/// What this session started, kept in its folder so a key never starts a second thread.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Ledger {
    /// When the ledger was begun, ms since the epoch: the session's clock starts here.
    pub began: u64,
    /// The threads started, oldest first.
    pub threads: Vec<Entry>,
}

/// A thread this session started.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Entry {
    /// The caller's key the thread was started under.
    pub key: String,
    /// Its id, `T-…`.
    pub thread: String,
    /// Where a person opens it.
    pub url: String,
    /// The project it works on.
    pub project: String,
    /// The model it runs on, if the API said.
    pub model: Option<String>,
    /// Its agent mode, if the API said.
    pub mode: Option<String>,
    /// When it was started; ms since the epoch.
    pub started: u64,
    /// When the message it now answers was sent.
    pub sent: u64,
    /// The id of the follow-up it now answers; `None` while it answers its first message.
    pub after: Option<String>,
    /// Accepted sends not yet seen together in the transcript. A steer can overtake a queued message.
    pub pending: std::collections::BTreeSet<String>,
    /// State timestamp at rediscovery. That report cannot establish what was still queued.
    pub recovered: Option<u64>,
    /// Numbered (unkeyed) follow-ups sent.
    pub sends: u32,
    /// The last state seen: `starting` until the agent first reports, then the API's.
    pub state: String,
    /// When `state` was seen.
    pub seen: u64,
    /// Whether its turn on the last message sent is over: the thread is waiting for the caller.
    pub settled: bool,
    /// When what a wait last told of an unsettled turn was reported: an approval it asked for, or a failure.
    pub told: u64,
    /// State timestamp before interrupting a delivered turn. A newer idle can end even a silent turn.
    pub halted: Option<u64>,
    /// The cursor of the page of its messages holding the last one sent, so a read pages from there.
    pub cursor: Option<String>,
}

impl Ledger {
    fn path(dir: &Path) -> PathBuf {
        dir.join(FILE)
    }

    /// The ledger in `dir`, begun at `now` if there is none yet.
    pub fn load(dir: &Path, now: u64) -> Result<Ledger, String> {
        let mut ledger = match fs::read(Ledger::path(dir)) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|e| format!("{FILE} is not a ledger: {e}"))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ledger::default(),
            Err(e) => return Err(format!("{FILE} cannot be read: {e}")),
        };
        if ledger.began == 0 {
            ledger.began = now;
        }
        Ok(ledger)
    }

    /// Adds a thread, first dropping the oldest settled ones past the most kept.
    pub fn add(&mut self, entry: Entry) -> usize {
        while self.threads.len() >= KEPT {
            let Some(at) = self.threads.iter().position(|e| e.settled) else {
                break;
            };
            self.threads.remove(at);
        }
        self.threads.push(entry);
        self.threads.len() - 1
    }

    /// Writes it whole to a new file and renames it over the old, so a crash leaves one or the other.
    pub fn save(&self, dir: &Path) -> Result<(), String> {
        let bytes = serde_json::to_vec_pretty(self).map_err(|e| e.to_string())?;
        let tmp = dir.join(format!("{FILE}.new"));
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|e| format!("{FILE} cannot be written: {e}"))?;
        file.write_all(&bytes)
            .and_then(|()| file.sync_all())
            .map_err(|e| format!("{FILE} cannot be written: {e}"))?;
        fs::rename(&tmp, Ledger::path(dir)).map_err(|e| format!("{FILE} cannot be written: {e}"))
    }

    /// Where the thread started under `key` is.
    pub fn by_key(&self, key: &str) -> Option<usize> {
        self.threads.iter().position(|e| e.key == key)
    }

    /// Where `thread` is.
    pub fn by_thread(&self, thread: &str) -> Option<usize> {
        self.threads.iter().position(|e| e.thread == thread)
    }

    /// Threads started on the UTC day of `now`, those since gone not counted.
    pub fn started_on_day_of(&self, now: u64) -> usize {
        let day = now / 86_400_000;
        self.threads
            .iter()
            .filter(|e| e.started / 86_400_000 == day && e.state != crate::GONE)
            .count()
    }

    /// Threads not yet settled: working, or not seen since a message.
    pub fn unsettled(&self) -> usize {
        self.threads.iter().filter(|e| !e.settled).count()
    }
}

/// FNV-1a, 64 bits: a stable hash for labels and idempotency keys, the same in every build.
fn hash(parts: &[&str]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for part in parts {
        for b in part.bytes().chain([0]) {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
    }
    h
}

/// The label a thread started in `project` under `key` carries, found again by it if the ledger lost the thread.
pub fn label(project: &str, key: &str) -> String {
    let project = project.to_ascii_lowercase();
    format!("mk-{:016x}", hash(&["key", &project, key]))
}

/// The idempotency key of the `n`th follow-up to `thread` with this text: `M-` and 22 letters and digits.
pub fn message_id(thread: &str, n: u32, text: &str) -> String {
    id(thread, &n.to_string(), text)
}

/// A caller can name a send independently of the local counter, even in a new session.
pub fn keyed_id(thread: &str, key: &str, text: &str) -> String {
    // Two 11-digit halves. The first identifies a keyed send on rediscovery without storing the caller's key.
    let mut message = keyed_prefix(thread, text);
    message.push_str(&id(thread, &format!("key-{key}"), text)[2..13]);
    message
}

pub(crate) fn keyed_prefix(thread: &str, text: &str) -> String {
    id(thread, "keyed", text)[..13].to_owned()
}

fn id(thread: &str, n: &str, text: &str) -> String {
    const DIGITS: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
    let mut v = (u128::from(hash(&["id", thread, n, text])) << 64)
        | u128::from(hash(&["id2", thread, n, text]));
    let mut id = String::from("M-");
    for _ in 0..22 {
        id.push(char::from(DIGITS[(v % 62) as usize]));
        v /= 62;
    }
    id
}
