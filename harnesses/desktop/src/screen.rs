//! The lock is either in one request or waiting for the next request, never both.
use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use harness_kit::Args;

type Slot = Arc<Mutex<Option<(File, Instant)>>>;

pub(super) struct Screen {
    path: PathBuf,
    idle: Duration,
    slot: Slot,
    wake: mpsc::SyncSender<()>,
}

impl Screen {
    pub(super) fn new(policy: &Args) -> Result<Self, String> {
        let path = policy
            .text("screen_lock")
            .map(PathBuf::from)
            .or_else(|| {
                let runtime = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
                // On a Mac this is a folder of the user's own.
                let own = || cfg!(target_os = "macos").then(std::env::temp_dir);
                Some(runtime.or_else(own)?.join("desktop.lock"))
            })
            .filter(|p| p.is_absolute())
            .ok_or("set an absolute screen_lock or XDG_RUNTIME_DIR")?;
        let idle = Duration::from_millis(policy.int("screen_idle_ms").unwrap_or(60_000));
        let slot: Slot = Arc::default();
        let timer = Arc::clone(&slot);
        let (wake, rx) = mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("desktop-idle".into())
            .spawn(move || {
                loop {
                    let wait = {
                        let mut entry = timer
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        if entry
                            .as_ref()
                            .is_some_and(|(_, end)| *end <= Instant::now())
                        {
                            entry.take();
                        }
                        entry
                            .as_ref()
                            .map(|(_, end)| end.saturating_duration_since(Instant::now()))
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
            path,
            idle,
            slot,
            wake,
        })
    }

    pub(super) fn acquire(&self) -> io::Result<Option<(File, bool)>> {
        if let Some((file, end)) = self
            .slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            return Ok(Some((file, Instant::now() >= end)));
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&self.path)?;
        match file.try_lock() {
            Ok(()) => Ok(Some((file, true))),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(e)) => Err(e),
        }
    }

    pub(super) fn hold(&self, file: File) {
        *self
            .slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some((file, Instant::now() + self.idle));
        let _ = self.wake.try_send(());
    }

    pub(super) fn release(&self) {
        self.slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
    }
}
