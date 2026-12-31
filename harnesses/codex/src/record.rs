//! What a thread and the agents under it did, whole and in order: numbered entries, to be read page by page.

use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

/// The most bytes of a page, unless its first entry alone has more.
const PAGE: usize = 200_000;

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
    /// Where each is in the log, and its bytes.
    entries: Vec<(u64, usize)>,
    /// How many could not be written, as on a full disk.
    pub(crate) lost: usize,
}

impl Record {
    pub(crate) fn new(log: Log) -> Record {
        Record {
            log,
            entries: Vec::new(),
            lost: 0,
        }
    }

    /// The number of the last entry; the first is 1.
    pub(crate) fn last(&self) -> usize {
        self.entries.len()
    }

    /// Adds `entry`, with its number and the time.
    pub(crate) fn add(&mut self, mut entry: Value) {
        entry["n"] = json!(self.last() + 1);
        let now = SystemTime::now().duration_since(UNIX_EPOCH);
        entry["at_ms"] = json!(now.unwrap_or_default().as_millis());
        let text = entry.to_string();
        let at = (self.log.end).fetch_add(text.len() as u64, Ordering::Relaxed);
        match self.log.file.write_all_at(text.as_bytes(), at) {
            Ok(()) => self.entries.push((at, text.len())),
            Err(_) => self.lost += 1,
        }
    }

    /// The entries after number `after`: at most `most`, and no more than a page holds.
    pub(crate) fn page(&self, after: usize, most: usize) -> io::Result<Vec<Value>> {
        let (mut page, mut bytes) = (Vec::new(), 0);
        for &(at, len) in self.entries.iter().skip(after).take(most) {
            bytes += len;
            if bytes > PAGE && !page.is_empty() {
                break;
            }
            let mut text = vec![0; len];
            self.log.file.read_exact_at(&mut text, at)?;
            page.push(serde_json::from_slice(&text)?);
        }
        Ok(page)
    }
}
