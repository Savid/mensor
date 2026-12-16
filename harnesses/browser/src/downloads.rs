//! A browser's downloads.
//!
//! The browser saves each download under its id in a directory of its own, inside the downloads directory; one that
//! finishes is moved into the downloads directory under its own name.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Where the browser saves downloads while they come, within the downloads directory.
const PARTIAL: &str = ".partial";

/// The downloads of a browser: each one's name, by its id.
#[derive(Debug, Default)]
pub(crate) struct Downloads {
    dir: PathBuf,
    each: HashMap<String, String>,
}

impl Downloads {
    /// The downloads in `dir`.
    pub(crate) fn new(dir: &Path) -> Result<Self, String> {
        let partial = dir.join(PARTIAL);
        // What a browser before this one left unfinished.
        let _ = std::fs::remove_dir_all(&partial);
        std::fs::create_dir_all(&partial)
            .map_err(|error| format!("{} cannot be used: {error}", partial.display()))?;
        Ok(Self {
            dir: dir.to_path_buf(),
            each: HashMap::new(),
        })
    }

    /// Where the browser is to save downloads.
    pub(crate) fn partial(&self) -> PathBuf {
        self.dir.join(PARTIAL)
    }

    /// A download begins.
    pub(crate) fn begin(&mut self, guid: &str, name: &str) {
        self.each.insert(guid.to_owned(), file_name(name));
    }

    /// A download is in `state`: once it is over, what to tell the caller.
    pub(crate) fn progress(&mut self, guid: &str, state: &str) -> Option<String> {
        let partial = self.partial().join(guid);
        match state {
            "completed" => {
                let name = self.each.remove(guid)?;
                let to = unique(&self.dir, &name);
                Some(match std::fs::rename(&partial, &to) {
                    Ok(()) => format!(
                        "downloaded: {}",
                        to.file_name().unwrap_or_default().to_string_lossy()
                    ),
                    Err(error) => format!("a download could not be kept: {error}"),
                })
            }
            "canceled" => {
                let _ = std::fs::remove_file(&partial);
                self.each.remove(guid);
                None
            }
            _ => None,
        }
    }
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
    fn downloads_are_kept_under_their_own_name() {
        let dir = crate::testdir::TestDir::new("downloads");
        let mut downloads = Downloads::new(dir.path()).unwrap();
        downloads.begin("a", "../../etc/a.txt");
        std::fs::write(downloads.partial().join("a"), vec![0u8; 500]).unwrap();
        assert_eq!(downloads.progress("a", "inProgress"), None);
        assert_eq!(
            downloads.progress("a", "completed").as_deref(),
            Some("downloaded: a.txt")
        );
        assert_eq!(std::fs::read(dir.path().join("a.txt")).unwrap().len(), 500);
        downloads.begin("b", "a.txt");
        std::fs::write(downloads.partial().join("b"), vec![0u8; 10]).unwrap();
        assert_eq!(
            downloads.progress("b", "completed").as_deref(),
            Some("downloaded: a (2).txt")
        );
        downloads.begin("c", ".hidden");
        std::fs::write(downloads.partial().join("c"), b"x").unwrap();
        assert_eq!(downloads.progress("c", "canceled"), None);
        assert!(!downloads.partial().join("c").exists());
    }
}
