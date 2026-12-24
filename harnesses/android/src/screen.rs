//! Advisory ownership of one display. Only an idle file is ever in the timer's reach.
use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use harness_kit::{Reason, Reply};

type Reader = Option<Box<dyn crate::reader::Reader>>;

const RETRY: Duration = Duration::from_secs(5);

struct Idle {
    // Android allows only one UiAutomation connection. Drop the helper before
    // releasing the file so another session can connect immediately.
    reader: Reader,
    file: File,
    end: Instant,
    reservation: bool,
}

impl Idle {
    fn release(self) {
        // Close the automation connection first. Explicit unlock also handles a
        // simultaneous fork that has yet to exec and close its copied descriptor.
        drop(self.reader);
        let _ = self.file.unlock();
    }
}

type Slot = Arc<Mutex<Option<Idle>>>;

pub(super) struct Screen {
    path: PathBuf,
    idle: Duration,
    slot: Slot,
    wake: mpsc::SyncSender<()>,
}

fn open(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .create(true)
        .mode(0o600)
        .truncate(false)
        .write(true)
        .open(path)
}

// A lease owner briefly probes the gate exclusively at request boundaries.
// Give that probe one chance to clear. A shared reservation still blocks
// both attempts and is never joined or displaced by a new session.
fn take_gate(gate: &File) -> Result<(), TryLockError> {
    match gate.try_lock() {
        Err(TryLockError::WouldBlock) => {
            std::thread::yield_now();
            gate.try_lock()
        }
        result => result,
    }
}

impl Screen {
    pub(super) fn release_after_request(&self) -> bool {
        self.idle.is_zero()
    }

    pub(super) fn new(path: &Path, idle: Duration) -> Result<Self, String> {
        if !path.is_absolute() {
            return Err("screen_lock needs an absolute path".into());
        }
        let slot: Slot = Arc::default();
        let timer = Arc::clone(&slot);
        let (wake, rx) = mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("screen".into())
            .spawn(move || {
                loop {
                    let wait = {
                        let mut held = timer
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        if held
                            .as_ref()
                            .is_some_and(|lease| lease.end <= Instant::now())
                            && let Some(expired) = held.take()
                        {
                            expired.release();
                        }
                        held.as_ref()
                            .map(|lease| lease.end.saturating_duration_since(Instant::now()))
                    };
                    match wait {
                        Some(d)
                            if rx.recv_timeout(d) == Err(mpsc::RecvTimeoutError::Disconnected) =>
                        {
                            break;
                        }
                        None if rx.recv().is_err() => break,
                        _ => {}
                    }
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(Self {
            path: path.to_owned(),
            idle,
            slot,
            wake,
        })
    }

    /// A shared intent is a retry reservation. An exclusive intent is another
    /// participant checking availability and must not interrupt an idle owner.
    fn retry_pending(&self) -> io::Result<bool> {
        let gate = open(&self.path.with_added_extension("intent"))?;
        let pending = match gate.try_lock() {
            Ok(()) => Ok(false),
            Err(TryLockError::WouldBlock) => match gate.try_lock_shared() {
                Ok(()) => Ok(true),
                Err(TryLockError::WouldBlock) => Ok(false),
                Err(TryLockError::Error(e)) => Err(e),
            },
            Err(TryLockError::Error(e)) => Err(e),
        };
        // As in `Idle::release`: a fork under way would keep the lock past the close.
        let _ = gate.unlock();
        pending
    }

    /// Take the idle lease back for the entire request, including all steps and waits.
    /// A new lease invalidates observations made before another owner could have acted.
    pub(super) fn acquire(&self, device: &mut Reader) -> Result<(File, bool), Box<Reply>> {
        let failed = |e: io::Error| Reply::error(format!("screen lock failed: {e}"));
        let busy = || {
            Box::new(Reply::refused(
                "Screen locked by another session. No action ran. Wait for that session to release control, then look again.",
            ))
        };
        let held = self
            .slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let reservation = match held {
            Some(lease) if lease.end <= Instant::now() => {
                lease.release();
                None
            }
            Some(lease) if !lease.reservation => {
                if self.retry_pending().map_err(failed)? {
                    lease.release();
                    return Err(busy());
                }
                *device = lease.reader;
                return Ok((lease.file, false));
            }
            other => other,
        };

        // Hold the gate through acquisition so a new owner cannot jump ahead
        // of a reserved retry. Never wait or replay an act for a busy screen.
        let (gate, reserved) = if let Some(retry) = reservation {
            (retry.file, true)
        } else {
            let gate = open(&self.path.with_added_extension("intent")).map_err(failed)?;
            match take_gate(&gate) {
                Ok(()) => (gate, false),
                Err(TryLockError::WouldBlock) => return Err(busy()),
                Err(TryLockError::Error(e)) => return Err(Box::new(failed(e))),
            }
        };
        let file = open(&self.path).map_err(failed)?;
        match file.try_lock() {
            Ok(()) => {
                // Renewals keep the original acquisition time.
                let _ = file.set_modified(std::time::SystemTime::now());
                let _ = gate.unlock();
                Ok((file, true))
            }
            Err(TryLockError::WouldBlock) => {
                if !reserved {
                    gate.unlock().map_err(failed)?;
                    match gate.try_lock_shared() {
                        Ok(()) => {}
                        Err(TryLockError::WouldBlock) => return Err(busy()),
                        Err(TryLockError::Error(e)) => return Err(Box::new(failed(e))),
                    }
                }
                let _ = gate.set_modified(std::time::SystemTime::now());
                self.hold(gate, true, None);
                Err(busy())
            }
            Err(TryLockError::Error(e)) => Err(Box::new(failed(e))),
        }
    }

    pub(super) fn finish(&self, file: File, reader: Reader, reason: Reason) {
        // A guard may need the owner's intervention immediately.
        if self.idle.is_zero()
            || matches!(reason, Reason::Guard | Reason::Refused)
            || self.retry_pending().unwrap_or(true)
        {
            drop(reader);
            let _ = file.unlock();
        } else {
            self.hold(file, false, reader);
        }
    }

    fn hold(&self, file: File, reservation: bool, reader: Reader) {
        // Zero idle means no ownership between commands. Even such a session
        // needs time to retry when another session owns the display.
        let duration = if reservation && (self.idle.is_zero() || self.idle > RETRY) {
            RETRY
        } else {
            self.idle
        };
        *self
            .slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Idle {
            reader,
            file,
            end: Instant::now() + duration,
            reservation,
        });
        // A queued wake will also read the new deadline.
        let _ = self.wake.try_send(());
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        if let Some(held) = self
            .slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            held.release();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reserved_retry_wins_over_renewal_and_new_sessions() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("display");
        let session = || Screen::new(&path, Duration::from_mins(1)).unwrap();
        let first = session();
        let second = session();
        let third = session();
        let (active, fresh) = first.acquire(&mut None).unwrap();
        assert!(fresh);
        first.finish(active, None, Reason::Done);
        let (active, fresh) = first.acquire(&mut None).unwrap();
        assert!(!fresh);
        first.finish(active, None, Reason::Done);
        assert!(second.acquire(&mut None).is_err());
        assert!(first.acquire(&mut None).is_err());
        // The old owner has yielded, but a third session must still respect the gate.
        assert!(third.acquire(&mut None).is_err());
        let (active, fresh) = second.acquire(&mut None).unwrap();
        assert!(fresh);
        open(&path.with_added_extension("intent"))
            .unwrap()
            .try_lock()
            .unwrap();
        drop(active);
    }

    #[test]
    fn a_zero_idle_session_reserves_a_retry_but_never_keeps_the_display() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("display");
        let owner = Screen::new(&path, Duration::from_mins(1)).unwrap();
        let next = Screen::new(&path, Duration::ZERO).unwrap();
        let (active, _) = owner.acquire(&mut None).unwrap();
        owner.finish(active, None, Reason::Done);
        assert!(next.acquire(&mut None).is_err());
        // The old session yields instead of renewing, and cannot reacquire
        // the now-free display ahead of the waiting request.
        assert!(owner.acquire(&mut None).is_err());
        assert!(owner.acquire(&mut None).is_err());
        let (active, fresh) = next.acquire(&mut None).unwrap();
        assert!(fresh);
        next.finish(active, None, Reason::Done);
        assert!(owner.acquire(&mut None).unwrap().1);
    }

    #[test]
    fn a_request_finishes_before_yielding_to_a_retry() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("display");
        let owner = Screen::new(&path, Duration::from_mins(1)).unwrap();
        let next = Screen::new(&path, Duration::from_mins(1)).unwrap();
        let (active, _) = owner.acquire(&mut None).unwrap();
        assert!(next.acquire(&mut None).is_err());
        assert!(next.acquire(&mut None).is_err());
        owner.finish(active, None, Reason::Done);
        assert!(next.acquire(&mut None).unwrap().1);
    }

    #[test]
    fn a_probe_does_not_break_an_idle_lease() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("display");
        let owner = Screen::new(&path, Duration::from_mins(1)).unwrap();
        let (active, _) = owner.acquire(&mut None).unwrap();
        let probe = open(&path.with_added_extension("intent")).unwrap();
        probe.try_lock().unwrap();
        owner.finish(active, None, Reason::Done);
        assert!(!owner.acquire(&mut None).unwrap().1);
    }

    #[test]
    fn newly_created_lock_files_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("display");
        let owner = Screen::new(&path, Duration::ZERO).unwrap();
        let (_active, _) = owner.acquire(&mut None).unwrap();
        for file in [&path, &path.with_added_extension("intent")] {
            assert_eq!(file.metadata().unwrap().permissions().mode() & 0o077, 0);
        }
    }

    #[test]
    fn guard_and_refusal_release_the_display_for_manual_control() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("display");
        let screen = Screen::new(&path, Duration::from_mins(2)).unwrap();
        for reason in [Reason::Guard, Reason::Refused] {
            let (file, fresh) = screen.acquire(&mut None).unwrap();
            assert!(fresh);
            screen.finish(file, None, reason);
            let other = open(&path).unwrap();
            other.try_lock().unwrap();
            other.unlock().unwrap();
        }
    }

    #[test]
    fn timer_releases_only_after_a_request_returns() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("display");
        let screen = Screen::new(&path, Duration::from_millis(20)).unwrap();
        let other = open(&path).unwrap();
        let (active, _) = screen.acquire(&mut None).unwrap();
        std::thread::sleep(Duration::from_millis(50));
        assert!(other.try_lock().is_err());
        screen.hold(active, false, None);
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let locked = other.lock();
            // Notify only once the competing lock is let go. Otherwise the
            // next acquisition races the thread returning.
            let _ = other.unlock();
            let _ = tx.send(locked);
        });
        rx.recv_timeout(Duration::from_secs(2)).unwrap().unwrap();
        assert!(screen.acquire(&mut None).unwrap().1);
    }
}
