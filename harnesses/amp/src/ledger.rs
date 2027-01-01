//! The threads this session started, kept in `ledger.json` in the session directory (mode 0600) so that a daemon
//! started again, after a crash or a restart, knows them: a `key` given again finds its thread, and a follow-up sent
//! again goes under the same idempotency key, which follows from what it has taken.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::state::State;

const FILE: &str = "ledger.json";
/// The most threads kept; past it, settled ones go.
const KEPT: usize = 200;

/// What this session started, kept in its folder so a key used again finds its thread.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Ledger {
    /// When the ledger was begun, ms since the epoch: the session's clock starts here.
    pub began: u64,
    /// The threads started, oldest first.
    pub threads: Vec<Entry>,
    /// Starts that have had no answer: the label each thread would carry, and when it was asked for.
    pub unanswered: BTreeMap<String, u64>,
}

/// A thread this session started.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Entry {
    /// The caller's key the thread was started under; empty for a helper.
    pub key: String,
    /// For a helper, a thread that one of this session's started and the caller has asked for: that thread.
    pub under: Option<String>,
    /// Its id, `T-…`.
    pub thread: String,
    /// Where a person opens it.
    pub url: String,
    /// The project it works on.
    pub project: String,
    /// The model it runs on, if the API said.
    pub model: Option<String>,
    /// When it was started; ms since the epoch.
    pub started: u64,
    /// When the message it now answers was sent.
    pub sent: u64,
    /// The id of the follow-up it now answers; `None` while it answers its first message.
    pub after: Option<String>,
    /// Accepted sends not yet visible in the transcript. A steer can overtake a queued message.
    pub pending: BTreeSet<String>,
    /// Follow-ups sent.
    pub sends: u32,
    /// The last state seen: `starting` until the agent first reports, then the API's.
    pub state: State,
    /// When `state` was seen.
    pub seen: u64,
    /// Whether its turn on the last message sent is over: the thread is waiting for the caller.
    pub settled: bool,
    /// When it settled.
    pub ended: u64,
    /// Timestamp of the last report that settled the turn or was shown by a wait.
    pub told: u64,
    /// State timestamp before interrupting a delivered turn. A newer idle can end even a silent turn.
    pub halted: Option<u64>,
    /// It works again though it had settled and the caller sent it nothing.
    pub woken: bool,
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

    /// Adds a thread, first dropping settled ones past the most kept: the oldest helpers, then, but not for a helper, the
    /// oldest threads.
    pub fn add(&mut self, entry: Entry) -> usize {
        while self.threads.len() >= KEPT {
            let oldest = |helper: bool| {
                (self.threads.iter()).position(|e| e.settled && (e.under.is_some() || !helper))
            };
            let Some(at) = oldest(true).or_else(|| oldest(false).filter(|_| entry.under.is_none()))
            else {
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

    /// Where the thread started in `project` under `key` is.
    pub fn by_key(&self, project: &str, key: &str) -> Option<usize> {
        self.threads
            .iter()
            .position(|e| e.key == key && e.project.eq_ignore_ascii_case(project))
    }

    /// Where `thread` is.
    pub fn by_thread(&self, thread: &str) -> Option<usize> {
        self.threads.iter().position(|e| e.thread == thread)
    }

    /// Threads started on the UTC day of `now`, helpers and those since gone not counted.
    pub fn started_on_day_of(&self, now: u64) -> usize {
        let day = now / 86_400_000;
        self.threads
            .iter()
            .filter(|e| {
                e.started / 86_400_000 == day && e.state != State::Gone && e.under.is_none()
            })
            .count()
    }

    /// Threads not yet settled: working, or not seen since a message.
    pub fn unsettled(&self) -> impl Iterator<Item = &Entry> {
        self.threads.iter().filter(|e| !e.settled)
    }
}

impl Entry {
    /// Notes what its messages say of the follow-ups sent; true if that is news.
    pub(crate) fn follow(
        &mut self,
        pending: BTreeSet<String>,
        after: Option<String>,
        cursor: Option<String>,
    ) -> bool {
        let news = self.pending != pending || self.after != after || self.cursor != cursor;
        (self.pending, self.after, self.cursor) = (pending, after, cursor);
        news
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
    const DIGITS: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
    let n = n.to_string();
    let mut v = (u128::from(hash(&["id", thread, &n, text])) << 64)
        | u128::from(hash(&["id2", thread, &n, text]));
    let mut id = String::from("M-");
    for _ in 0..22 {
        id.push(char::from(DIGITS[(v % 62) as usize]));
        v /= 62;
    }
    id
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settled(thread: String, under: Option<&str>) -> Entry {
        Entry {
            thread,
            under: under.map(str::to_owned),
            settled: true,
            ..Entry::default()
        }
    }

    #[test]
    fn helpers_make_way_for_each_other_and_for_threads_and_never_a_thread_for_a_helper() {
        let mut ledger = Ledger::default();
        ledger.add(settled("T-root".into(), None));
        for n in 0..KEPT * 2 {
            ledger.add(settled(format!("T-helper{n}"), Some("T-root")));
        }
        assert_eq!(ledger.threads.len(), KEPT);
        assert_eq!(ledger.by_thread("T-root"), Some(0));
        for n in 1..KEPT {
            ledger.add(settled(format!("T-{n}"), None));
        }
        ledger.add(settled("T-helper".into(), Some("T-root")));
        assert_eq!(ledger.by_thread("T-root"), Some(0));
        ledger.add(settled("T-new".into(), None));
        assert_eq!(ledger.threads.len(), KEPT);
        assert_eq!(ledger.by_thread("T-helper"), None);
        assert_eq!(ledger.by_thread("T-root"), None);
    }
}
