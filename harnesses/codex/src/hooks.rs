//! Codex's [hooks](https://learn.chatgpt.com/docs/hooks.md): the settings that have Codex run this program at each of
//! them, the program's side of that, and the desk in the daemon that hears it. They only tell: Codex goes on whatever
//! becomes of them.

use std::ffi::OsString;
use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use harness_kit::caller;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::thread::Thread;

/// The hooks: Codex's name of each, and the one its settings use for its trust.
const HOOKS: [(&str, &str); 6] = [
    ("UserPromptSubmit", "user_prompt_submit"),
    ("PreToolUse", "pre_tool_use"),
    ("PostToolUse", "post_tool_use"),
    ("Stop", "stop"),
    ("SubagentStart", "subagent_start"),
    ("SubagentStop", "subagent_stop"),
];
/// How long Codex waits for a hook at most, in seconds.
const HOOK_S: u64 = 5;
/// How long a hook tries to tell, and the daemon to hear it.
const TELL: Duration = Duration::from_secs(1);
/// The most a hook may say: a patch, or what a command wrote.
const SAID_MAX: u64 = 16 * 1024 * 1024;

/// Codex's settings for one start: at each hook it runs `command`. Codex runs only a hook whose hash its settings trust,
/// so they hold the hash of this one, as Codex 0.180 makes it. Were it made otherwise, no hook would run.
pub(crate) fn settings(command: &str) -> Vec<String> {
    let mut settings = Vec::new();
    let mut trust = Vec::new();
    for (event, label) in HOOKS {
        let hook =
            json!({"type": "command", "command": command, "timeout": HOOK_S, "async": false});
        // serde_json writes an object's keys in order, as Codex does before it hashes.
        let known = json!({"event_name": label, "hooks": [hook]}).to_string();
        let hash = Sha256::digest(known.as_bytes());
        settings.push(format!(
            "hooks.{event}=[{{hooks=[{{type=\"command\",command={},timeout={HOOK_S}}}]}}]",
            json!(command)
        ));
        trust.push(format!(
            "\"/<session-flags>/config.toml:{label}:0:0\"={{trusted_hash=\"sha256:{hash:x}\"}}"
        ));
    }
    settings.push(format!("hooks.state={{{}}}", trust.join(",")));
    settings
}

/// What Codex runs as a hook: hands on what it is given to the daemon at `socket`. It prints nothing and never fails, so
/// that it has no say in what Codex does.
pub fn tell(socket: Option<OsString>) {
    let told = || -> std::io::Result<()> {
        let mut said = Vec::new();
        std::io::stdin().read_to_end(&mut said)?;
        let mut daemon = UnixStream::connect(socket.unwrap_or_default())?;
        daemon.set_write_timeout(Some(TELL))?;
        daemon.write_all(&said)
    };
    let _ = told();
}

/// The session's threads, which the hooks keep up to date from a thread of their own.
pub(crate) struct Desk {
    threads: Arc<Mutex<Vec<Thread>>>,
    /// Readable once a hook has told something.
    news: UnixStream,
    socket: PathBuf,
}

impl Desk {
    /// Listens at `socket`.
    pub(crate) fn open(socket: PathBuf) -> std::io::Result<Desk> {
        let _ = std::fs::remove_file(&socket);
        let listener = UnixListener::bind(&socket)?;
        let (news, bell) = UnixStream::pair()?;
        news.set_nonblocking(true)?;
        bell.set_nonblocking(true)?;
        let threads = Arc::<Mutex<Vec<Thread>>>::default();
        let heard = Arc::clone(&threads);
        std::thread::spawn(move || {
            // One after the other, as they came: a step ends after it began.
            for hook in listener.incoming().flatten() {
                if let Some(said) = said(&hook) {
                    hear(&said, &heard);
                    let _ = (&bell).write(&[0]);
                }
            }
        });
        Ok(Desk {
            threads,
            news,
            socket,
        })
    }

    /// Where it listens.
    pub(crate) fn socket(&self) -> &Path {
        &self.socket
    }

    /// The threads, oldest first.
    pub(crate) fn threads(&self) -> MutexGuard<'_, Vec<Thread>> {
        lock(&self.threads)
    }

    /// Waits until a hook tells something, or until `until`. False once nobody waits for the reply any more.
    pub(crate) fn news(&self, until: Instant) -> bool {
        let left = until.saturating_duration_since(Instant::now());
        let mut fds = vec![PollFd::new(&self.news, PollFlags::IN)];
        if let Some(caller) = caller::fd() {
            fds.push(PollFd::from_borrowed_fd(caller, PollFlags::IN));
        }
        let _ = poll(&mut fds, Timespec::try_from(left).ok().as_ref());
        let _ = (&self.news).read(&mut [0; 64]);
        !caller::wait(Duration::ZERO)
    }
}

fn lock(threads: &Mutex<Vec<Thread>>) -> MutexGuard<'_, Vec<Thread>> {
    threads.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What a hook says, whole; nothing if it is not JSON.
fn said(hook: &UnixStream) -> Option<Value> {
    hook.set_read_timeout(Some(TELL)).ok()?;
    let mut said = Vec::new();
    hook.take(SAID_MAX).read_to_end(&mut said).ok()?;
    serde_json::from_slice(&said).ok()
}

/// Hands what a hook said to its thread.
fn hear(said: &Value, threads: &Mutex<Vec<Thread>>) {
    let id = said["session_id"].as_str().unwrap_or_default();
    let mut threads = lock(threads);
    // The one that is being started has no id until its first hook gives it.
    let known = threads.iter().position(|t| t.id == id);
    let at = known.or_else(|| threads.iter().position(|t| t.id.is_empty()));
    if let Some(thread) = at.map(|at| &mut threads[at])
        && thread.terminal.is_some()
    {
        id.clone_into(&mut thread.id);
        thread.hear(said);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Worked out apart from this code, in the way Codex 0.180.0 does it.
    #[test]
    fn a_hook_is_trusted_by_the_hash_codex_makes_of_it() {
        let settings = settings("python3 -I /tmp/hook.py");
        assert!(settings[6].contains(HASH), "{}", settings[6]);
    }

    const HASH: &str = "c74a1ee55dc4d7bd7026f986c6dbeafbeeb8408e5a72bebdee17bf75c6238fb6";
}
