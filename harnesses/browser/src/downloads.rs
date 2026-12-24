//! A browser's downloads.
//!
//! The browser saves each download under its id in a directory of its own, inside the downloads directory; one that
//! finishes is moved into the downloads directory under its own name.

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use crate::snapshot;

/// The most bytes of a name kept, but for its extension: a file's is 255 at most, and a number may be added.
const STEM: usize = 200;

/// The downloads of a browser.
#[derive(Debug, Default)]
pub(crate) struct Downloads {
    dir: PathBuf,
    /// Where the browser saves them while they come: of this browser alone, as others may share the directory.
    partial: PathBuf,
    /// Those that come, by their ids.
    each: HashMap<String, Download>,
}

#[derive(Debug)]
struct Download {
    name: String,
    /// The caller knows that it comes.
    told: bool,
}

impl Downloads {
    /// The downloads in `dir` of the browser whose own files are in `runtime`.
    pub(crate) fn new(dir: &Path, runtime: &Path) -> Result<Self, String> {
        let mut own = DefaultHasher::new();
        runtime.hash(&mut own);
        let partial = dir.join(format!(".partial-{:016x}", own.finish()));
        // What a browser before this one left unfinished.
        let _ = std::fs::remove_dir_all(&partial);
        std::fs::create_dir_all(&partial)
            .map_err(|error| format!("{} cannot be used: {error}", partial.display()))?;
        Ok(Self {
            dir: dir.to_path_buf(),
            partial,
            each: HashMap::new(),
        })
    }

    /// Where the browser is to save downloads.
    pub(crate) fn partial(&self) -> &Path {
        &self.partial
    }

    /// A download begins.
    pub(crate) fn begin(&mut self, guid: &str, name: &str) {
        let name = file_name(name);
        self.each
            .insert(guid.to_owned(), Download { name, told: false });
    }

    /// The names of those that came to begin since this was last asked, and have not ended.
    pub(crate) fn begun(&mut self) -> Vec<String> {
        let each = self.each.values_mut().filter_map(|download| {
            let told = std::mem::replace(&mut download.told, true);
            (!told).then(|| download.name.clone())
        });
        each.collect()
    }

    /// A download is in `state`: once it is over, what to tell the caller.
    pub(crate) fn progress(&mut self, guid: &str, state: &str) -> Option<String> {
        if state != "completed" && state != "canceled" {
            return None;
        }
        let name = self.each.remove(guid)?.name;
        let saved = self.partial.join(guid);
        if state == "canceled" {
            // Whatever ended it: a full disk, a connection that broke.
            let _ = std::fs::remove_file(&saved);
            let _ = std::fs::remove_file(saved.with_extension("crdownload"));
            return Some(format!("a download failed: {name}"));
        }
        let kept = unique(&self.dir, &name).and_then(|to| {
            let moved = std::fs::rename(&saved, &to);
            if moved.is_err() {
                let _ = std::fs::remove_file(&to);
            }
            moved.map(|()| to)
        });
        Some(match kept {
            Ok(to) => format!("downloaded: {}", to.display()),
            Err(error) => format!("a download could not be kept: {name}: {error}"),
        })
    }
}

/// A page's name for a file, as a plain file name.
fn file_name(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or_default();
    let clean = snapshot::clean(base);
    let clean = clean.trim_start_matches('.').trim();
    let (stem, extension) = match clean.rfind('.') {
        Some(dot) if dot > 0 && clean.len() - dot <= 20 => clean.split_at(dot),
        _ => (clean, ""),
    };
    let stem = &stem[..stem.floor_char_boundary(STEM)];
    if stem.is_empty() {
        "download".to_owned()
    } else {
        format!("{stem}{extension}")
    }
}

/// A new file in `dir` called `name`, or `name (2)` and so on if that is taken: made, so that no other browser takes it.
fn unique(dir: &Path, name: &str) -> std::io::Result<PathBuf> {
    let (stem, extension) = match name.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() => (stem, format!(".{extension}")),
        _ => (name, String::new()),
    };
    let mut n = 1;
    loop {
        let path = dir.join(match n {
            1 => name.to_owned(),
            n => format!("{stem} ({n}){extension}"),
        });
        match std::fs::File::create_new(&path) {
            Ok(_) => return Ok(path),
            Err(error) if error.kind() == ErrorKind::AlreadyExists && n < 10_000 => n += 1,
            Err(error) => return Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn downloads_are_kept_under_their_own_name() {
        let dir = crate::testdir::TestDir::new("downloads");
        let mut downloads = Downloads::new(dir.path(), Path::new("/one")).unwrap();
        // Another browser that shares the directory leaves what this one saves alone.
        let mut save = |guid: &str, name: &str| {
            downloads.begin(guid, name);
            std::fs::write(downloads.partial().join(guid), guid).unwrap();
            Downloads::new(dir.path(), Path::new("/two")).unwrap();
            let told = downloads.progress(guid, "completed").unwrap();
            let path = told.strip_prefix("downloaded: ").unwrap().to_owned();
            assert_eq!(std::fs::read_to_string(&path).unwrap(), guid);
            let path = Path::new(&path);
            assert_eq!(path.parent(), Some(dir.path()));
            path.file_name().unwrap().to_str().unwrap().to_owned()
        };
        assert_eq!(save("a", "../../etc/a.txt"), "a.txt");
        assert_eq!(save("b", "a.txt"), "a (2).txt");
        let long = save("c", &format!("{}.pdf", "请".repeat(100)));
        assert_eq!(long, format!("{}.pdf", "请".repeat(66)));
    }

    #[test]
    fn a_download_that_comes_is_told_once_and_one_that_fails_too() {
        let dir = crate::testdir::TestDir::new("downloads-failed");
        let mut downloads = Downloads::new(dir.path(), Path::new("/one")).unwrap();
        downloads.begin("a", ".hidden");
        assert_eq!(downloads.begun(), ["hidden"]);
        assert!(downloads.begun().is_empty());
        let rest = downloads.partial().join("a.crdownload");
        std::fs::write(&rest, "x").unwrap();
        assert_eq!(downloads.progress("a", "inProgress"), None);
        let told = downloads.progress("a", "canceled");
        assert_eq!(told.as_deref(), Some("a download failed: hidden"));
        assert!(!rest.exists());
    }
}
