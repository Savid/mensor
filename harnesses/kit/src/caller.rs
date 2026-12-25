//! Whether anyone still waits for the reply to the request being served. A long action asks, so that it does not hold
//! the session for a caller that has gone, or keep a `stop` waiting until it kills.

use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use rustix::event::epoll::{self, CreateFlags, EventData, EventFlags};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::Errno;

/// What the daemon waits on for whoever asked. It serves one request at a time, so there is one.
struct Callers {
    /// Readable once the caller of the request being served has gone.
    gone: OwnedFd,
    /// Readable then too, and once a `stop` waits.
    over: OwnedFd,
}

static CALLERS: OnceLock<Callers> = OnceLock::new();

/// Waits for `most` at most, until the caller has gone or a `stop` waits, and says whether one is so: an action that
/// only waits ends then. Outside the daemon, as in a harness's own tests, neither is.
pub fn wait(most: Duration) -> bool {
    let Some(callers) = CALLERS.get() else {
        std::thread::sleep(most);
        return false;
    };
    readable(callers.over.as_fd(), most)
}

/// Waits until the caller has gone, a `stop` waits, or `other` is readable or its other end closed: for a thread that
/// wakes an action which waits for something else, and which holds that other end.
pub fn wait_or(other: impl AsFd) {
    let callers = CALLERS.get().map(|c| c.over.as_fd());
    let mut fds: Vec<PollFd<'_>> = std::iter::once(other.as_fd())
        .chain(callers)
        .map(|fd| PollFd::from_borrowed_fd(fd, PollFlags::IN))
        .collect();
    while matches!(poll(&mut fds, None), Err(Errno::INTR)) {}
}

/// Whether the caller has gone, so nobody takes the reply: what it would hand out once is kept for the next request. A
/// caller that a `stop` overtakes is still there, and there may be no next request.
pub fn gone() -> bool {
    (CALLERS.get()).is_some_and(|c| readable(c.gone.as_fd(), Duration::ZERO))
}

fn readable(fd: BorrowedFd<'_>, most: Duration) -> bool {
    let until = Instant::now() + most;
    loop {
        let left = until.saturating_duration_since(Instant::now());
        let left = Timespec::try_from(left).unwrap_or_default();
        match poll(&mut [PollFd::new(&fd, PollFlags::IN)], Some(&left)) {
            Err(Errno::INTR) => {}
            found => return found.is_ok_and(|n| n > 0),
        }
    }
}

/// Makes the descriptors, as the daemon starts.
pub(crate) fn open() -> io::Result<()> {
    let gone = epoll::create(CreateFlags::CLOEXEC)?;
    let over = epoll::create(CreateFlags::CLOEXEC)?;
    epoll::add(&over, &gone, EventData::new_u64(0), EventFlags::IN)?;
    let _ = CALLERS.set(Callers { gone, over });
    Ok(())
}

/// Watches the caller at the other end of `stream`, until [`unwatch`]. One that only writes no more has not gone.
pub(crate) fn watch(stream: &UnixStream) {
    if let Some(c) = CALLERS.get() {
        let _ = epoll::add(&c.gone, stream, EventData::new_u64(0), EventFlags::empty());
    }
}

pub(crate) fn unwatch(stream: &UnixStream) {
    if let Some(c) = CALLERS.get() {
        let _ = epoll::delete(&c.gone, stream);
    }
}

/// Says from now on that a `stop` waits, at the other end of `stream`: it can be written to, which is always so.
pub(crate) fn stopping(stream: &UnixStream) {
    if let Some(c) = CALLERS.get() {
        let _ = epoll::add(&c.over, stream, EventData::new_u64(0), EventFlags::OUT);
    }
}
