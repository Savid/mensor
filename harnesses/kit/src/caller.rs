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

/// Readable once the caller of the request being served has gone, or a `stop` waits. The daemon serves one request at
/// a time, so there is one.
static GONE: OnceLock<OwnedFd> = OnceLock::new();

/// A descriptor to wait on beside an action's own: readable once [`gone`] is true. `None` outside the daemon, as in a
/// harness's own tests.
pub fn fd() -> Option<BorrowedFd<'static>> {
    GONE.get().map(AsFd::as_fd)
}

/// Whether the caller has gone, or a `stop` waits: nobody is left to act for. An action that only waits ends then; one
/// that would otherwise hand something out for good, such as an answer told once, keeps it for the next request.
pub fn gone() -> bool {
    wait(Duration::ZERO)
}

/// Sleeps for `most`, or until [`gone`], and says whether it is.
pub fn wait(most: Duration) -> bool {
    let Some(fd) = fd() else {
        std::thread::sleep(most);
        return false;
    };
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

/// Makes the descriptor, as the daemon starts.
pub(crate) fn open() -> io::Result<()> {
    let _ = GONE.set(epoll::create(CreateFlags::CLOEXEC)?);
    Ok(())
}

/// Watches the caller at the other end of `stream`, until [`unwatch`]. One that only writes no more has not gone.
pub(crate) fn watch(stream: &UnixStream) {
    add(stream, EventFlags::empty());
}

pub(crate) fn unwatch(stream: &UnixStream) {
    if let Some(gone) = fd() {
        let _ = epoll::delete(gone, stream);
    }
}

/// Says from now on that a `stop` waits, at the other end of `stream`: it can be written to, which is always so.
pub(crate) fn stopping(stream: &UnixStream) {
    add(stream, EventFlags::OUT);
}

fn add(stream: &UnixStream, flags: EventFlags) {
    if let Some(gone) = fd() {
        let _ = epoll::add(gone, stream, EventData::new_u64(0), flags);
    }
}
