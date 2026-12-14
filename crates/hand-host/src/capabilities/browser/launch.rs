//! Starting a browser the hand owns, with CDP on a pipe and no port.
//!
//! The browser reads CDP on fd 3 and writes it on fd 4
//! (`--remote-debugging-pipe`). Giving a child more than its three standard
//! descriptors takes `unsafe` code in Rust, which this crate does not have,
//! so the hand makes two FIFOs in a directory only it can open, opens its
//! own ends, and starts the browser through `sh`, which opens the other ends
//! as fds 3 and 4 and then becomes the browser.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, PoisonError};

use nix::sys::signal::{Signal, killpg};
use nix::sys::stat::Mode;
use nix::unistd::Pid;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use super::cdp::{Client, over_pipe};
use crate::capabilities::capture::Capture;

/// A browser this hand started. Dropping it kills the browser and every
/// process it started, and removes its working directory.
pub(crate) struct Owned {
    group: Option<i32>,
    runtime: PathBuf,
    tasks: Vec<JoinHandle<()>>,
}

impl Drop for Owned {
    fn drop(&mut self) {
        if let Some(group) = self.group {
            let _ = killpg(Pid::from_raw(group), Signal::SIGKILL);
        }
        for task in &self.tasks {
            task.abort();
        }
        let _ = std::fs::remove_dir_all(&self.runtime);
    }
}

/// What to start.
pub(crate) struct Launch<'a> {
    pub(crate) bin: &'a Path,
    /// The profile directory, or `None` for a new one that goes with the
    /// browser.
    pub(crate) profile: Option<&'a Path>,
    /// More arguments, after mensor's own.
    pub(crate) args: &'a [String],
    /// Environment variables the browser does not get.
    pub(crate) hidden: &'a [String],
}

/// Starts a browser that speaks CDP to `client`.
pub(crate) fn launch(
    launch: &Launch<'_>,
    client: &Client,
    requests: mpsc::UnboundedReceiver<String>,
) -> Result<Owned, String> {
    let runtime = runtime_dir()?;
    // From here, dropping `owned` cleans up whatever was made.
    let mut owned = Owned {
        group: None,
        runtime: runtime.clone(),
        tasks: Vec::new(),
    };
    let to_browser = runtime.join("cdp-in");
    let from_browser = runtime.join("cdp-out");
    for fifo in [&to_browser, &from_browser] {
        nix::unistd::mkfifo(fifo, Mode::S_IRUSR | Mode::S_IWUSR)
            .map_err(|error| format!("a pipe for the browser could not be made: {error}"))?;
    }
    // Opened for reading and writing, each opens at once whether or not the
    // browser has its end yet, and the browser's opens never wait on ours.
    // The hand learns that the browser is gone from its exit, not from EOF.
    let sender = tokio::net::unix::pipe::OpenOptions::new()
        .read_write(true)
        .open_sender(&to_browser)
        .map_err(|error| format!("the pipe to the browser could not be opened: {error}"))?;
    let receiver = tokio::net::unix::pipe::OpenOptions::new()
        .read_write(true)
        .open_receiver(&from_browser)
        .map_err(|error| format!("the pipe from the browser could not be opened: {error}"))?;

    let profile = match launch.profile {
        Some(profile) => profile.to_path_buf(),
        None => runtime.join("profile"),
    };
    let mut command = Command::new("sh");
    command
        .arg("-c")
        .arg(r#"exec "$0" "$@" 3<"$MENSOR_CDP_IN" 4>"$MENSOR_CDP_OUT""#)
        .arg(launch.bin)
        .args([
            "--headless=new",
            "--remote-debugging-pipe",
            &format!("--user-data-dir={}", profile.display()),
            "--no-first-run",
            "--no-default-browser-check",
            "--disable-background-networking",
            "--disable-component-update",
            "--disable-default-apps",
            "--disable-sync",
            "--password-store=basic",
            "--mute-audio",
            "--hide-scrollbars",
            "--window-size=1280,800",
        ])
        .args(launch.args)
        .arg("about:blank")
        .env("MENSOR_CDP_IN", &to_browser)
        .env("MENSOR_CDP_OUT", &from_browser)
        .current_dir(&runtime)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true);
    for name in launch.hidden {
        command.env_remove(name);
    }
    let mut child = command
        .spawn()
        .map_err(|error| format!("{} could not start: {error}", launch.bin.display()))?;
    owned.group = child.id().and_then(|id| i32::try_from(id).ok());

    let stderr = Arc::new(Mutex::new(Capture::new(4 * 1024)));
    if let Some(mut pipe) = child.stderr.take() {
        let into = Arc::clone(&stderr);
        owned.tasks.push(tokio::spawn(async move {
            let mut buffer = vec![0u8; 4096];
            while let Ok(read) = pipe.read(&mut buffer).await {
                if read == 0 {
                    break;
                }
                into.lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(&buffer[..read]);
            }
        }));
    }
    owned
        .tasks
        .extend(over_pipe(client, requests, sender, receiver));
    let watching = client.clone();
    owned.tasks.push(tokio::spawn(async move {
        let status = child.wait().await;
        // Give its last words a moment to arrive.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let (said, _) = stderr.lock().unwrap_or_else(PoisonError::into_inner).text();
        let how = match status {
            Ok(status) => status.to_string(),
            Err(error) => error.to_string(),
        };
        let said = said.trim();
        watching.close(&if said.is_empty() {
            format!("the browser exited ({how})")
        } else {
            format!("the browser exited ({how}): {said}")
        });
    }));
    Ok(owned)
}

/// A new directory under the system's temporary one that only this user
/// can open.
fn runtime_dir() -> Result<PathBuf, String> {
    use std::os::unix::fs::DirBuilderExt;
    let mut random = [0u8; 8];
    getrandom::fill(&mut random).map_err(|error| format!("no randomness: {error}"))?;
    let code = random.iter().fold(String::new(), |mut code, byte| {
        let _ = write!(code, "{byte:02x}");
        code
    });
    let dir = std::env::temp_dir().join(format!("mensor-browser-{code}"));
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&dir)
        .map_err(|error| format!("{} could not be made: {error}", dir.display()))?;
    Ok(dir)
}

/// The first of the usual names of Chromium found on `PATH`.
pub(crate) fn find_browser() -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for name in [
        "chromium",
        "chromium-browser",
        "google-chrome-stable",
        "google-chrome",
        "chrome",
    ] {
        for dir in std::env::split_paths(&path) {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}
