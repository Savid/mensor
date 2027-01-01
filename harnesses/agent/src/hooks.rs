//! What an agent's hooks tell: the program that it runs at each of them, and the desk in the daemon that hears it. They only
//! tell: the agent goes on whatever becomes of them.

use std::ffi::OsString;
use std::fs::Permissions;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use harness_kit::caller;
use harness_kit::daemon::log;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use serde_json::{Value, json};

use crate::thread::Thread;

/// How long a hook tries to tell, and the daemon to hear it.
const TELL: Duration = Duration::from_secs(1);
/// How long until a hook is accepted again when one could not be.
const ACCEPT_AGAIN: Duration = Duration::from_millis(50);
/// The most a hook may say. Of more, a tool's answer is left out.
const SAID_MAX: u64 = 16 * 1024 * 1024;

/// What an agent runs as a hook: hands on what it is given to the daemon at `socket`, after the `number` of the terminal
/// that the agent runs in. It prints nothing and never fails, so that it has no say in what the agent does.
pub fn tell(socket: Option<OsString>, number: Option<OsString>) {
    let told = || -> std::io::Result<()> {
        let mut said = Vec::new();
        std::io::stdin().read_to_end(&mut said)?;
        if said.len() as u64 > SAID_MAX {
            // An agent may cut what a command wrote, but not what an MCP server answered. The step has ended all the same.
            let mut less: Value = serde_json::from_slice(&said)?;
            less["tool_response"] = json!("(too long to keep)");
            said = serde_json::to_vec(&less)?;
        }
        let mut daemon = UnixStream::connect(socket.unwrap_or_default())?;
        daemon.set_write_timeout(Some(TELL))?;
        daemon.write_all(number.unwrap_or_default().as_encoded_bytes())?;
        daemon.write_all(b"\n")?;
        daemon.write_all(&said)
    };
    let _ = told();
}

/// The session's threads, which the hooks keep up to date from a thread of their own.
pub(crate) struct Desk {
    threads: Arc<Mutex<Vec<Thread>>>,
    /// Readable once a hook has told something.
    news: UnixStream,
}

impl Desk {
    /// Listens at `socket`.
    pub(crate) fn open(socket: &Path) -> std::io::Result<Desk> {
        let _ = std::fs::remove_file(socket);
        let listener = UnixListener::bind(socket)?;
        std::fs::set_permissions(socket, Permissions::from_mode(0o600))?;
        let (news, bell) = UnixStream::pair()?;
        news.set_nonblocking(true)?;
        bell.set_nonblocking(true)?;
        let threads = Arc::<Mutex<Vec<Thread>>>::default();
        let heard = Arc::clone(&threads);
        std::thread::spawn(move || {
            // One after the other, as they came: a step ends after it began.
            loop {
                let hook = next(|| {
                    // macOS hangs up on one that it has no file descriptor for, so one is seen to be free first.
                    drop(listener.try_clone()?);
                    Ok(listener.accept()?.0)
                });
                if let Some((number, said)) = said(&hook) {
                    hear(number, said, &heard);
                    let _ = (&bell).write(&[0]);
                }
            }
        });
        Ok(Desk { threads, news })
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

/// What `accept` gives, asked again after a while when it fails, as when no file descriptor is left.
fn next(mut accept: impl FnMut() -> std::io::Result<UnixStream>) -> UnixStream {
    let mut failing = false;
    loop {
        match accept() {
            Ok(hook) => return hook,
            Err(e) if !failing => log(format_args!("cannot hear a hook, trying again: {e}")),
            Err(_) => {}
        }
        failing = true;
        std::thread::sleep(ACCEPT_AGAIN);
    }
}

/// What a hook says until a given time, however it comes.
struct Until<'a>(&'a UnixStream, Instant);

impl Read for Until<'_> {
    fn read(&mut self, into: &mut [u8]) -> std::io::Result<usize> {
        let left = self.1.saturating_duration_since(Instant::now());
        let left = Timespec::try_from(left).unwrap_or_default();
        if poll(&mut [PollFd::new(self.0, PollFlags::IN)], Some(&left))? == 0 {
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        self.0.read(into)
    }
}

/// The number of the terminal a hook speaks of, and what it says, whole; nothing if it is not JSON.
fn said(hook: &UnixStream) -> Option<(usize, Value)> {
    let mut said = String::new();
    // The number and the end of its line come first.
    (Until(hook, Instant::now() + TELL).take(SAID_MAX + 64))
        .read_to_string(&mut said)
        .ok()?;
    let (number, said) = said.split_once('\n')?;
    Some((number.parse().ok()?, serde_json::from_str(said).ok()?))
}

/// Hands what a hook said to the thread whose agent runs in the terminal `number`.
fn hear(number: usize, said: Value, threads: &Mutex<Vec<Thread>>) {
    let mut threads = lock(threads);
    let Some(thread) = (threads.iter_mut()).find(|t| t.number == number && t.terminal.is_some())
    else {
        return;
    };
    let Some(heard) = thread.agent.hear(said) else {
        return;
    };
    // A new one has no id until its first hook, which tells of its prompt, gives it.
    if thread.id.is_empty() {
        thread.id.clone_from(&heard.session);
    }
    thread.hear(heard);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hook_that_cannot_be_accepted_is_not_asked_for_without_a_rest() {
        let (began, mut tries) = (Instant::now(), 0);
        next(|| {
            tries += 1;
            if tries < 4 {
                return Err(std::io::ErrorKind::Other.into());
            }
            Ok(UnixStream::pair()?.0)
        });
        assert!(began.elapsed() >= 3 * ACCEPT_AGAIN);
    }

    #[test]
    fn a_hook_that_goes_on_and_on_holds_up_no_other_for_long() {
        let (hook, mut other) = UnixStream::pair().unwrap();
        std::thread::spawn(move || {
            while other.write_all(b"1").is_ok() {
                std::thread::sleep(TELL / 5);
            }
        });
        let (heard, began) = (std::sync::mpsc::channel(), Instant::now());
        std::thread::spawn(move || heard.0.send(said(&hook).is_none()));
        assert_eq!(heard.1.recv_timeout(3 * TELL), Ok(true));
        assert!(began.elapsed() >= TELL);
    }
}
