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
    /// Arguments that hold what the browser connects to, after the
    /// operator's own so they cannot undo them.
    pub(crate) held: &'a [String],
}

/// Gives the browser only the variables [`passed`] lets through, and the
/// paths of its pipes.
fn environment(command: &mut Command, to_browser: &Path, from_browser: &Path) {
    command.env_clear();
    for (name, value) in std::env::vars_os() {
        if name.to_str().is_some_and(passed) {
            command.env(name, value);
        }
    }
    command
        .env("MENSOR_CDP_IN", to_browser)
        .env("MENSOR_CDP_OUT", from_browser);
}

/// Whether the browser gets the environment variable `name`: only what a
/// browser needs to run and draw text, never the hand's own secrets.
fn passed(name: &str) -> bool {
    matches!(
        name,
        "PATH" | "HOME" | "USER" | "LOGNAME" | "LANG" | "LANGUAGE" | "TZ" | "TMPDIR"
    ) || ["LC_", "XDG_", "FONTCONFIG_"]
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

/// Starts a browser that speaks CDP to `client`.
pub(crate) fn launch(
    launch: &Launch<'_>,
    client: &Client,
    requests: mpsc::UnboundedReceiver<String>,
) -> Result<Owned, String> {
    sweep();
    let runtime = runtime_dir()?;
    // From here, dropping `owned` cleans up whatever was made.
    let mut owned = Owned {
        group: None,
        runtime: runtime.clone(),
        tasks: Vec::new(),
    };
    // Which process owns the directory, so a later hand knows when it is
    // gone; see `sweep`.
    if let Some(me) = start_of(std::process::id()) {
        std::fs::write(runtime.join(OWNER), format!("{} {me}", std::process::id()))
            .map_err(|error| format!("{} could not be written: {error}", runtime.display()))?;
    }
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
    unpredicting(&profile)?;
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
            // Connections the browser only expects to need are not made.
            "--dns-prefetch-disable",
        ])
        .args(launch.args)
        // After the operator's own arguments, so they cannot undo it.
        .args(launch.held)
        .arg("about:blank")
        .current_dir(&runtime)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true);
    environment(&mut command, &to_browser, &from_browser);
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

/// Turns off the browser's network prediction in `profile`: with it, the
/// browser opens connections to hosts it expects a page to load from, frames
/// it will refuse included, before it is asked for the request.
fn unpredicting(profile: &Path) -> Result<(), String> {
    let default = profile.join("Default");
    std::fs::create_dir_all(&default)
        .map_err(|error| format!("{} could not be made: {error}", default.display()))?;
    let path = default.join("Preferences");
    let mut preferences = match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice::<serde_json::Value>(&bytes)
            .ok()
            .filter(serde_json::Value::is_object)
            .ok_or_else(|| format!("{} is not a browser's preferences", path.display()))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => serde_json::json!({}),
        Err(error) => return Err(format!("{} could not be read: {error}", path.display())),
    };
    if preferences["net"].as_object().is_none() {
        preferences["net"] = serde_json::json!({});
    }
    // 2 is never.
    if preferences["net"]["network_prediction_options"] == 2 {
        return Ok(());
    }
    preferences["net"]["network_prediction_options"] = serde_json::json!(2);
    std::fs::write(&path, preferences.to_string())
        .map_err(|error| format!("{} could not be written: {error}", path.display()))
}

/// The file in a browser's directory naming the process that owns it: its
/// pid and when it started.
const OWNER: &str = "owner";

/// How long a browser's directory with no owner is left alone: it may be
/// being made.
const UNOWNED: std::time::Duration = std::time::Duration::from_hours(1);

/// When process `pid` started, in clock ticks since boot, if it runs.
fn start_of(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The name, in brackets, may hold spaces: the fields follow the last.
    let (_, after) = stat.rsplit_once(')')?;
    after.split_whitespace().nth(19)?.parse().ok()
}

/// Removes the directories of browsers whose hands are gone, which a hand
/// killed outright leaves behind with their profiles: only this user's, only
/// directories, never through a link.
fn sweep() {
    use std::os::unix::fs::MetadataExt;
    let Ok(me) = std::fs::metadata("/proc/self").map(|metadata| metadata.uid()) else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        if !entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with("mensor-browser-"))
        {
            continue;
        }
        let path = entry.path();
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !metadata.file_type().is_dir() || metadata.uid() != me || owned(&path, &metadata) {
            continue;
        }
        // `remove_dir_all` follows no link inside it.
        let _ = std::fs::remove_dir_all(&path);
    }
}

/// Whether the browser's directory `dir` still has a hand: its owner runs,
/// or it has none yet and is new.
fn owned(dir: &Path, metadata: &std::fs::Metadata) -> bool {
    match std::fs::read_to_string(dir.join(OWNER)) {
        Ok(owner) => {
            let mut parts = owner.split_whitespace();
            let pid = parts.next().and_then(|pid| pid.parse::<u32>().ok());
            let start = parts.next().and_then(|start| start.parse::<u64>().ok());
            match (pid, start) {
                (Some(pid), Some(start)) => start_of(pid) == Some(start),
                _ => false,
            }
        }
        Err(_) => metadata
            .modified()
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_none_or(|age| age < UNOWNED),
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_directory_whose_hand_is_gone_is_swept_and_others_are_kept() {
        let mine = runtime_dir().unwrap();
        let me = start_of(std::process::id()).unwrap();
        std::fs::write(mine.join(OWNER), format!("{} {me}", std::process::id())).unwrap();
        let gone = runtime_dir().unwrap();
        std::fs::write(
            gone.join(OWNER),
            format!("{} {}", std::process::id(), me + 1),
        )
        .unwrap();
        std::fs::write(gone.join("Cookies"), "secret").unwrap();
        let new = runtime_dir().unwrap();
        // A link named like one is never followed, nor removed.
        let target = tempfile::tempdir().unwrap();
        std::fs::write(target.path().join("keep"), "x").unwrap();
        let link = std::env::temp_dir().join(format!("mensor-browser-link-{}", std::process::id()));
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(target.path(), &link).unwrap();

        sweep();
        assert!(mine.exists(), "a live hand's directory was swept");
        assert!(!gone.exists(), "a dead hand's directory was kept");
        assert!(new.exists(), "a directory being made was swept");
        assert!(target.path().join("keep").exists());
        std::fs::remove_file(&link).unwrap();
        std::fs::remove_dir_all(mine).unwrap();
        std::fs::remove_dir_all(new).unwrap();
    }

    #[test]
    fn prediction_is_turned_off_and_the_rest_of_a_profile_kept() {
        let profile = tempfile::tempdir().unwrap();
        unpredicting(profile.path()).unwrap();
        let path = profile.path().join("Default/Preferences");
        let read = || -> serde_json::Value {
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap()
        };
        assert_eq!(read()["net"]["network_prediction_options"], 2);
        std::fs::write(
            &path,
            r#"{"net":{"network_prediction_options":0,"x":1},"y":2}"#,
        )
        .unwrap();
        unpredicting(profile.path()).unwrap();
        let kept = read();
        assert_eq!(kept["net"]["network_prediction_options"], 2);
        assert_eq!(kept["net"]["x"], 1);
        assert_eq!(kept["y"], 2);
    }

    #[test]
    fn the_browser_gets_no_secret_from_the_environment() {
        for name in [
            "PATH",
            "HOME",
            "LANG",
            "LC_ALL",
            "XDG_RUNTIME_DIR",
            "FONTCONFIG_PATH",
            "TZ",
        ] {
            assert!(passed(name), "{name}");
        }
        for name in [
            "MENSOR_TOKEN",
            "OPENAI_API_KEY",
            "AWS_SECRET_ACCESS_KEY",
            "GITHUB_TOKEN",
            "SSH_AUTH_SOCK",
            "LD_PRELOAD",
        ] {
            assert!(!passed(name), "{name}");
        }
    }
}
