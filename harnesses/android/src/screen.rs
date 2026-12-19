//! Advisory ownership of one display. Only an idle file is ever in the timer's reach.
use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use harness_kit::{Reason, Reply};

type Reader = Option<Box<dyn crate::reader::Reader>>;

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
        .truncate(false)
        .write(true)
        .open(path)
}

impl Screen {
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

    /// Take the idle lease back for the entire request, including all steps and waits.
    /// A new lease invalidates observations made before another owner could have acted.
    pub(super) fn acquire(&self, device: &mut Reader) -> Result<(File, bool), Box<Reply>> {
        let held = self
            .slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(Idle {
            reader,
            file,
            end,
            reservation: false,
        }) = held
        {
            *device = reader;
            return Ok((file, end <= Instant::now()));
        }
        let failed = |e: io::Error| Reply::error(format!("screen lock failed: {e}"));
        let file = open(&self.path).map_err(failed)?;
        match file.try_lock() {
            Ok(()) => {
                // Observers can date a live lock without inferring ownership from file existence.
                // Renewals keep the original acquisition time.
                let _ = file.set_modified(std::time::SystemTime::now());
                if let Some(reservation) = held {
                    reservation.release();
                }
                Ok((file, true))
            }
            Err(TryLockError::WouldBlock) => {
                // Give a retry priority over another background session. Never queue an act
                // against a screen that may have changed by the time the lock is free.
                if !self.idle.is_zero() {
                    let intent = open(&self.path.with_added_extension("intent")).map_err(failed)?;
                    if intent.try_lock_shared().is_ok() {
                        let _ = intent.set_modified(std::time::SystemTime::now());
                        self.hold(intent, true, None);
                    }
                }
                Err(Box::new(Reply::refused(
                    "Screen locked by another session. No action ran. Wait for that session to release control, then look again.",
                )))
            }
            Err(TryLockError::Error(e)) => Err(Box::new(failed(e))),
        }
    }

    pub(super) fn finish(&self, file: File, reader: Reader, reason: Reason) {
        // A guard may need the owner's intervention immediately.
        if matches!(reason, Reason::Guard | Reason::Refused) {
            drop(reader);
            let _ = file.unlock();
        } else {
            self.hold(file, false, reader);
        }
    }

    fn hold(&self, file: File, reservation: bool, reader: Reader) {
        if self.idle.is_zero() {
            drop(reader);
            let _ = file.unlock();
        } else {
            let duration = if reservation {
                self.idle.min(Duration::from_secs(5))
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
    fn one_owner_across_requests_and_priority_for_a_retry() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("display");
        let first = Screen::new(&path, Duration::from_mins(1)).unwrap();
        let second = Screen::new(&path, Duration::from_mins(1)).unwrap();
        let (active, fresh) = first.acquire(&mut None).unwrap();
        assert!(fresh);
        assert!(second.acquire(&mut None).is_err());
        let gate = open(&path.with_added_extension("intent")).unwrap();
        assert!(gate.try_lock().is_err());
        let end = second.slot.lock().unwrap().as_ref().unwrap().end;
        assert!(end <= Instant::now() + Duration::from_secs(5));
        first.hold(active, false, None);
        assert!(second.acquire(&mut None).is_err());
        let (active, fresh) = first.acquire(&mut None).unwrap();
        assert!(!fresh);
        first.hold(active, false, None);
        drop(first);
        let (active, fresh) = second.acquire(&mut None).unwrap();
        assert!(fresh);
        gate.try_lock().unwrap();
        drop(active);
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
            open(&path).unwrap().try_lock().unwrap();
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
        std::thread::spawn(move || tx.send(other.lock()).unwrap());
        rx.recv_timeout(Duration::from_secs(2)).unwrap().unwrap();
        assert!(screen.acquire(&mut None).unwrap().1);
    }
}
