//! Keeping a browser's downloads under their cap.
//!
//! The browser saves each download under its id in a directory of its own,
//! inside the downloads directory, and tells how far it has got. A download
//! that would take the downloads past their cap, in bytes or in number, is
//! cancelled and its file removed; one that finishes within it is moved into
//! the downloads directory under its own name.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// The most downloads one browser makes.
pub(crate) const MAX_DOWNLOADS: usize = 100;

/// Where the browser saves downloads while they come, within the downloads
/// directory.
const PARTIAL: &str = ".partial";

/// The downloads of a browser.
#[derive(Debug, Default)]
pub(crate) struct Downloads {
    dir: PathBuf,
    /// Bytes already in the downloads directory when the browser started.
    before: u64,
    /// Each download: its name and the bytes it has received.
    each: HashMap<String, (String, u64)>,
    max: u64,
}

/// What to do about a download.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Step {
    /// Nothing.
    Go,
    /// Cancel it, and tell the model why.
    Cancel(String),
    /// Tell the model.
    Note(String),
}

impl Downloads {
    /// The downloads in `dir`, which may take `max` bytes in all.
    pub(crate) fn new(dir: &Path, max: u64) -> Result<Self, String> {
        let partial = dir.join(PARTIAL);
        // What a browser before this one left unfinished.
        let _ = std::fs::remove_dir_all(&partial);
        std::fs::create_dir_all(&partial)
            .map_err(|error| format!("{} cannot be used: {error}", partial.display()))?;
        Ok(Self {
            dir: dir.to_path_buf(),
            before: used(dir),
            each: HashMap::new(),
            max,
        })
    }

    /// Where the browser is to save downloads.
    pub(crate) fn partial(&self) -> PathBuf {
        self.dir.join(PARTIAL)
    }

    /// A download begins.
    pub(crate) fn begin(&mut self, guid: &str, name: &str) -> Step {
        if self.each.len() >= MAX_DOWNLOADS {
            return Step::Cancel(format!(
                "a download was cancelled: this browser has made its {MAX_DOWNLOADS}"
            ));
        }
        self.each.insert(guid.to_owned(), (file_name(name), 0));
        Step::Go
    }

    /// A download has `received` bytes, and is in `state`.
    pub(crate) fn progress(&mut self, guid: &str, received: u64, state: &str) -> Step {
        let Some(entry) = self.each.get_mut(guid) else {
            return Step::Go;
        };
        entry.1 = received;
        let total = self.before + self.each.values().map(|(_, bytes)| bytes).sum::<u64>();
        let over = total > self.max;
        let partial = self.partial().join(guid);
        match state {
            "inProgress" if over => {
                self.drop_download(guid);
                Step::Cancel(self.over())
            }
            "completed" if over => {
                let _ = std::fs::remove_file(&partial);
                self.drop_download(guid);
                Step::Note(self.over())
            }
            "completed" => {
                let name = self
                    .each
                    .get(guid)
                    .map(|(name, _)| name.clone())
                    .unwrap_or_default();
                let to = unique(&self.dir, &name);
                match std::fs::rename(&partial, &to) {
                    Ok(()) => Step::Note(format!(
                        "downloaded: {}",
                        to.file_name().unwrap_or_default().to_string_lossy()
                    )),
                    Err(error) => Step::Note(format!("a download could not be kept: {error}")),
                }
            }
            "canceled" => {
                let _ = std::fs::remove_file(&partial);
                // A cancelled download takes no room, but still counts.
                if let Some(entry) = self.each.get_mut(guid) {
                    entry.1 = 0;
                }
                Step::Go
            }
            _ => Step::Go,
        }
    }

    /// Forgets the bytes of a download that is not kept; it still counts.
    fn drop_download(&mut self, guid: &str) {
        if let Some(entry) = self.each.get_mut(guid) {
            entry.1 = 0;
        }
    }

    fn over(&self) -> String {
        format!(
            "a download was cancelled: downloads may take at most {} MB",
            self.max / (1024 * 1024)
        )
    }
}

/// The bytes of the files directly in `dir`.
fn used(dir: &Path) -> u64 {
    std::fs::read_dir(dir).map_or(0, |entries| {
        entries
            .flatten()
            .filter_map(|entry| entry.metadata().ok())
            .filter(std::fs::Metadata::is_file)
            .map(|metadata| metadata.len())
            .sum()
    })
}

/// A page's name for a file, as a plain file name.
fn file_name(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or_default();
    let clean: String = base
        .chars()
        .filter(|c| !c.is_control())
        .take(120)
        .collect::<String>()
        .trim_start_matches('.')
        .trim()
        .to_owned();
    if clean.is_empty() {
        "download".to_owned()
    } else {
        clean
    }
}

/// `name` in `dir`, or `name (2)` and so on if it is taken.
fn unique(dir: &Path, name: &str) -> PathBuf {
    let first = dir.join(name);
    if std::fs::symlink_metadata(&first).is_err() {
        return first;
    }
    let (stem, extension) = match name.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() => (stem, format!(".{extension}")),
        _ => (name, String::new()),
    };
    (2..10_000)
        .map(|n| dir.join(format!("{stem} ({n}){extension}")))
        .find(|path| std::fs::symlink_metadata(path).is_err())
        .unwrap_or_else(|| dir.join(format!("{stem} ({}){extension}", std::process::id())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn downloads_are_kept_under_their_name_until_the_cap() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("old"), vec![0u8; 100]).unwrap();
        let mut downloads = Downloads::new(dir.path(), 1000).unwrap();
        assert_eq!(downloads.begin("a", "../../etc/a.txt"), Step::Go);
        std::fs::write(downloads.partial().join("a"), vec![0u8; 500]).unwrap();
        assert_eq!(
            downloads.progress("a", 500, "completed"),
            Step::Note("downloaded: a.txt".to_owned())
        );
        assert_eq!(std::fs::read(dir.path().join("a.txt")).unwrap().len(), 500);

        assert_eq!(downloads.begin("b", "a.txt"), Step::Go);
        assert_eq!(downloads.progress("b", 300, "inProgress"), Step::Go);
        assert!(matches!(
            downloads.progress("b", 401, "inProgress"),
            Step::Cancel(_)
        ));
        assert_eq!(downloads.progress("b", 0, "canceled"), Step::Go);

        // One that ends past the cap before its progress is seen.
        assert_eq!(downloads.begin("c", ".hidden"), Step::Go);
        std::fs::write(downloads.partial().join("c"), vec![0u8; 900]).unwrap();
        assert!(
            matches!(downloads.progress("c", 900, "completed"), Step::Note(note) if note.contains("cancelled"))
        );
        assert!(!downloads.partial().join("c").exists());
        assert!(!dir.path().join("hidden").exists());

        assert_eq!(downloads.begin("d", "a.txt"), Step::Go);
        std::fs::write(downloads.partial().join("d"), vec![0u8; 10]).unwrap();
        assert_eq!(
            downloads.progress("d", 10, "completed"),
            Step::Note("downloaded: a (2).txt".to_owned())
        );
        for n in 0..MAX_DOWNLOADS {
            downloads.begin(&format!("n{n}"), "x");
        }
        assert!(matches!(downloads.begin("last", "x"), Step::Cancel(_)));
    }
}
