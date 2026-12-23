use std::os::unix::fs::FileTypeExt as _;
use std::path::{Path, PathBuf};

use tokio::io::AsyncReadExt as _;

use mensor_hand::{FileSystem, FsFuture};

/// The most bytes of a file that are read: a read takes the whole of it into
/// memory, whichever lines are asked for.
const MAX_FILE: u64 = 64 * 1024 * 1024;

/// A hand's files on its own machine's disk, for the `files` capability.
///
/// A relative path is taken from the hand's directory. Nothing confines a
/// path to that directory: keeping a hand inside bounds is the job of
/// whoever runs it.
#[derive(Clone, Debug)]
pub struct Disk {
    directory: PathBuf,
}

impl Disk {
    /// Files whose relative paths start at `directory`.
    pub fn new(directory: impl Into<PathBuf>) -> Self {
        Self {
            directory: directory.into(),
        }
    }

    fn path(&self, path: &str) -> PathBuf {
        self.directory.join(Path::new(path))
    }
}

impl FileSystem for Disk {
    fn read(&self, path: &str) -> FsFuture<'_, Vec<u8>> {
        let path = self.path(path);
        Box::pin(async move {
            // A pipe or a terminal may never end, or never open.
            let kind = tokio::fs::metadata(&path).await.map_err(said)?;
            if !kind.is_file() {
                return Err("it is not a regular file".into());
            }
            let file = tokio::fs::File::open(path).await.map_err(said)?;
            let mut content = Vec::new();
            file.take(MAX_FILE + 1)
                .read_to_end(&mut content)
                .await
                .map_err(said)?;
            if content.len() as u64 > MAX_FILE {
                return Err(format!(
                    "it is over {} MiB: use a command to read or change part of it",
                    MAX_FILE >> 20
                ));
            }
            Ok(content)
        })
    }

    fn write(&self, path: &str, content: Vec<u8>) -> FsFuture<'_, ()> {
        let path = self.path(path);
        Box::pin(async move {
            if let Some(parent) = path.parent() {
                tokio::fs::create_dir_all(parent).await.map_err(said)?;
            }
            // Opening a pipe nobody reads would never end.
            let there = tokio::fs::metadata(&path).await;
            if there.is_ok_and(|there| there.file_type().is_fifo()) {
                return Err("it is a named pipe".into());
            }
            tokio::fs::write(&path, content).await.map_err(said)
        })
    }

    fn list(&self, path: &str) -> FsFuture<'_, Vec<String>> {
        let path = self.path(path);
        Box::pin(async move {
            let mut entries = tokio::fs::read_dir(path).await.map_err(said)?;
            let mut names = Vec::new();
            while let Some(entry) = entries.next_entry().await.map_err(said)? {
                let mut name = entry.file_name().to_string_lossy().into_owned();
                if entry.file_type().await.is_ok_and(|kind| kind.is_dir()) {
                    name.push('/');
                }
                names.push(name);
            }
            Ok(names)
        })
    }
}

fn said(error: impl std::fmt::Display) -> String {
    error.to_string()
}

#[cfg(test)]
mod tests {
    use mensor_hand::{Capability, Files};
    use mensor_protocol::Reply;
    use serde_json::{Value, json};

    use super::*;

    fn here() -> (tempfile::TempDir, Files<Disk>) {
        let dir = tempfile::tempdir().unwrap();
        let files = Files::new(Disk::new(dir.path()));
        (dir, files)
    }

    async fn ok(files: &Files<Disk>, operation: &str, input: Value) -> String {
        match files.call(operation, input).await {
            Reply::Output(Value::String(text)) => text,
            other => panic!("{operation} did not succeed: {other:?}"),
        }
    }

    async fn error(files: &Files<Disk>, operation: &str, input: Value) -> String {
        match files.call(operation, input).await {
            Reply::Error(error) => error,
            other @ (Reply::Output(_) | Reply::Shown { .. }) => {
                panic!("{operation} did not fail: {other:?}")
            }
        }
    }

    #[tokio::test]
    async fn a_file_written_reads_back() {
        let (dir, files) = here();
        let wrote = ok(
            &files,
            "write",
            json!({"path": "a/b.txt", "content": "one\ntwo\nthree\n"}),
        )
        .await;
        assert_eq!(wrote, "wrote 14 bytes to a/b.txt");
        assert!(dir.path().join("a/b.txt").exists());
        assert_eq!(
            ok(&files, "read", json!({"path": "a/b.txt"})).await,
            "one\ntwo\nthree\n"
        );
        assert_eq!(
            ok(
                &files,
                "read",
                json!({"path": "a/b.txt", "offset": 2, "limit": 1})
            )
            .await,
            "two\n"
        );
    }

    #[tokio::test]
    async fn a_long_read_says_what_it_left_out() {
        let (_dir, mut files) = here();
        files.max_read = 5;
        ok(
            &files,
            "write",
            json!({"path": "long", "content": "0123456789"}),
        )
        .await;
        let text = ok(&files, "read", json!({"path": "long"})).await;
        assert!(text.starts_with("01234\n... 5 bytes omitted"), "{text}");
    }

    #[tokio::test]
    async fn an_edit_replaces_text_that_appears_once() {
        let (_dir, files) = here();
        ok(&files, "write", json!({"path": "f", "content": "a b a"})).await;
        assert_eq!(
            ok(&files, "edit", json!({"path": "f", "old": "b", "new": "c"})).await,
            "replaced 1 occurrence in f"
        );

        let twice = error(&files, "edit", json!({"path": "f", "old": "a", "new": "z"})).await;
        assert!(twice.contains("appears 2 times"), "{twice}");
        assert_eq!(
            ok(
                &files,
                "edit",
                json!({"path": "f", "old": "a", "new": "z", "all": true})
            )
            .await,
            "replaced 2 occurrences in f"
        );
        assert_eq!(ok(&files, "read", json!({"path": "f"})).await, "z c z");

        let missing = error(&files, "edit", json!({"path": "f", "old": "q", "new": "z"})).await;
        assert!(missing.contains("is not in f"), "{missing}");
    }

    #[tokio::test]
    async fn a_directory_lists_what_is_directly_in_it() {
        let (_dir, files) = here();
        assert_eq!(
            ok(&files, "list", json!({})).await,
            "the directory is empty"
        );
        for path in ["b.txt", "a/one.txt", "a/deep/two.txt"] {
            ok(&files, "write", json!({"path": path, "content": ""})).await;
        }
        assert_eq!(ok(&files, "list", json!({})).await, "a/\nb.txt");
        assert_eq!(
            ok(&files, "list", json!({"path": "a"})).await,
            "deep/\none.txt"
        );
        let missing = error(&files, "list", json!({"path": "nope"})).await;
        assert!(missing.contains("nope could not be listed"), "{missing}");
    }

    #[tokio::test]
    async fn what_cannot_be_done_is_an_error() {
        let (_dir, files) = here();
        assert!(
            error(&files, "read", json!({"path": "nope"}))
                .await
                .contains("could not be read")
        );
        assert!(error(&files, "read", json!({})).await.contains("not valid"));
        assert!(
            error(&files, "delete", json!({}))
                .await
                .contains("no operation named delete")
        );
    }
}
