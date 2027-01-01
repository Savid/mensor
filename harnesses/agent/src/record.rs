//! What a thread and the helpers under it did, whole and in order: numbered entries, to be read page by page.

use std::fs::File;
use std::io;
use std::os::unix::fs::{FileExt, OpenOptionsExt as _};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

/// Where every thread's entries are kept: a file without a name, which goes with the daemon.
#[derive(Clone, Debug)]
pub(crate) struct Log {
    file: Arc<File>,
    end: Arc<AtomicU64>,
}

impl Log {
    /// An empty one, in the folder `dir`.
    pub(crate) fn new(dir: &Path) -> io::Result<Log> {
        let path = dir.join("record");
        let _ = std::fs::remove_file(&path);
        let file = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        std::fs::remove_file(path)?;
        Ok(Log {
            file: Arc::new(file),
            end: Arc::default(),
        })
    }
}

/// One thread's entries.
#[derive(Debug)]
pub(crate) struct Record {
    log: Log,
    /// The number that they come after: those up to it went with an earlier daemon, or never were.
    before: usize,
    /// Where each is in the log, and its bytes: none if it could not be written.
    entries: Vec<(u64, usize)>,
}

impl Record {
    pub(crate) fn new(log: Log, before: usize) -> Record {
        Record {
            log,
            before,
            entries: Vec::new(),
        }
    }

    /// The number of the first entry, which there may not be yet.
    pub(crate) fn first(&self) -> usize {
        self.before + 1
    }

    /// The number of the last entry.
    pub(crate) fn last(&self) -> usize {
        self.before + self.entries.len()
    }

    /// Adds `entry`, with its number and the time.
    pub(crate) fn add(&mut self, mut entry: Value) {
        entry["n"] = json!(self.last() + 1);
        let now = SystemTime::now().duration_since(UNIX_EPOCH);
        entry["at_ms"] = json!(now.unwrap_or_default().as_millis());
        let text = entry.to_string();
        let at = (self.log.end).fetch_add(text.len() as u64, Ordering::Relaxed);
        // As on a full disk. The thread goes on, and a page says what is missing.
        let written = self.log.file.write_all_at(text.as_bytes(), at);
        self.entries.push((at, written.map_or(0, |()| text.len())));
    }

    /// The entries from number `from` on, of at most `most` bytes unless the first alone has more.
    pub(crate) fn page(&self, from: usize, most: usize) -> io::Result<Vec<Value>> {
        let (mut page, mut bytes) = (Vec::new(), 0);
        let entries = (self.first()..).zip(&self.entries);
        for (number, &(at, len)) in entries.skip(from.saturating_sub(self.first())) {
            bytes += len;
            if bytes > most && !page.is_empty() {
                break;
            }
            if len == 0 {
                page.push(json!({"n": number, "kind": "lost"}));
                continue;
            }
            let mut text = vec![0; len];
            self.log.file.read_exact_at(&mut text, at)?;
            page.push(serde_json::from_slice(&text)?);
        }
        Ok(page)
    }
}
