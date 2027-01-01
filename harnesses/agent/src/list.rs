//! The threads that a session had, in its folder, so that they can be gone on with after its daemon has ended. It holds
//! nothing of what was said or done.

use std::collections::BTreeSet;
use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind, Write as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

const FILE: &str = "threads.json";
/// How many threads it holds, unless more are at work.
const KEPT: usize = 200;
/// How many numbers the entries of a thread have for themselves each time the session is opened: more than a disk has room
/// for. So none comes twice, whatever became of the last ones, and no count of them has to be kept.
const ROOM: usize = 1_000_000_000;
/// How often a session can be opened, so that a number in JSON stays exact.
const OPENED: usize = (1 << 53) / ROOM;

#[derive(Debug, Default, Deserialize, Serialize)]
pub(crate) struct List {
    /// How often the session was opened, this time too.
    opened: usize,
    /// Those it started, oldest first.
    pub(crate) threads: Vec<Kept>,
}

/// What it takes to go on with a thread.
#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct Kept {
    pub(crate) agent: String,
    pub(crate) thread: String,
    pub(crate) folder: PathBuf,
    /// Each as NAME=VALUE.
    pub(crate) options: Vec<String>,
}

impl List {
    /// That of the session in `dir`, which is opened with it.
    pub(crate) fn open(dir: &Path) -> Result<List, String> {
        let path = dir.join(FILE);
        let read = match File::open(&path) {
            Ok(file) => serde_json::from_reader(io::BufReader::new(file))
                .map_err(io::Error::from)
                .and_then(|list: List| match list.opened {
                    OPENED.. => Err(io::Error::other("it says it was opened too often")),
                    _ => Ok(list),
                }),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(List::default()),
            Err(e) => Err(e),
        };
        let mut list = read.map_err(|e| {
            format!("the list of its threads, {}, cannot be read, and without it they cannot be gone on with: {e}", path.display())
        })?;
        list.opened += 1;
        list.write(dir)?;
        Ok(list)
    }

    /// Keeps `thread` as it is now. For one too many the oldest goes that is not `working`, by its id.
    pub(crate) fn keep(
        &mut self,
        dir: &Path,
        thread: Kept,
        working: &BTreeSet<String>,
    ) -> Result<(), String> {
        let known = |kept: &&mut Kept| kept.thread == thread.thread;
        if let Some(kept) = self.threads.iter_mut().find(known) {
            *kept = thread;
            return self.write(dir);
        }
        while self.threads.len() >= KEPT {
            let rests = |kept: &Kept| !working.contains(&kept.thread);
            let Some(at) = self.threads.iter().position(rests) else {
                break;
            };
            self.threads.remove(at);
        }
        self.threads.push(thread);
        self.write(dir)
    }

    /// The number that the entries of a thread come after, if an earlier opening had it.
    pub(crate) fn before(&self) -> usize {
        (self.opened - 1).saturating_mul(ROOM)
    }

    /// Writes it whole or not at all.
    fn write(&self, dir: &Path) -> Result<(), String> {
        let new = dir.join(FILE).with_extension("new");
        let write = || {
            let mut file = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&new)?;
            file.write_all(&serde_json::to_vec_pretty(self)?)?;
            file.sync_all()?;
            std::fs::rename(&new, dir.join(FILE))
        };
        write().map_err(|e: io::Error| format!("the list of its threads cannot be written: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_oldest_that_rests_makes_room() {
        let dir = tempfile::tempdir().unwrap();
        let mut list = List::open(dir.path()).unwrap();
        let working = BTreeSet::from(["0".to_owned()]);
        for number in 0..=KEPT {
            let thread = Kept {
                agent: "codex".to_owned(),
                thread: number.to_string(),
                folder: "/".into(),
                options: Vec::new(),
            };
            list.keep(dir.path(), thread, &working).unwrap();
        }
        let list = List::open(dir.path()).unwrap();
        let ids: Vec<_> = list.threads.iter().map(|kept| &*kept.thread).collect();
        assert_eq!((ids.len(), &ids[..2]), (KEPT, &["0", "2"][..]));
    }

    #[test]
    fn one_that_cannot_be_read_is_not_taken_for_an_empty_one() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(List::open(dir.path()).unwrap().before(), 0);
        assert_eq!(List::open(dir.path()).unwrap().before(), ROOM);
        let often = format!("{{\"opened\": {}, \"threads\": []}}", usize::MAX);
        for broken in ["{", &often] {
            std::fs::write(dir.path().join(FILE), broken).unwrap();
            let why = List::open(dir.path()).unwrap_err();
            assert!(why.contains(FILE), "{why}");
            let left = std::fs::read_to_string(dir.path().join(FILE)).unwrap();
            assert_eq!(left, broken);
        }
    }
}
