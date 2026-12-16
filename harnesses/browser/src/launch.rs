//! Starting the browser the harness owns, with CDP on a pipe and no port.
//!
//! The browser reads CDP on fd 3 and writes it on fd 4 (`--remote-debugging-pipe`). Giving a child more than its
//! three standard descriptors takes `unsafe` code in Rust, which this crate does not have, so the harness gives the
//! pipes to `sh` as its standard input and output, and `sh` moves them to fds 3 and 4, points 0 and 1 at
//! `/dev/null`, and becomes the browser. Paths and arguments reach `sh` as its positional parameters, never inside
//! its script.

use std::io::Read;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rustix::process::{Pid, Signal, WaitId, WaitIdOptions, kill_process_group, waitid};

use crate::cdp::{self, Client, lock};

/// The script `sh` runs: the browser and its arguments are `$0` and `$@`.
const SCRIPT: &str = r#"exec "$0" "$@" 3<&0 4>&1 </dev/null >/dev/null"#;

/// The last bytes of the browser's standard error kept, to say why it exited.
const STDERR_KEPT: usize = 4 * 1024;

/// How long the browser's last words may take to arrive after it exits.
const LAST_WORDS: Duration = Duration::from_millis(200);

/// The browser this harness started. Dropping it kills the browser's process group.
///
/// The browser is not reaped until its group has been killed: while it is unreaped its pid, the group's id, cannot be
/// reused, so the signal cannot reach another group.
pub(crate) struct Owned {
    group: u32,
    /// Says the browser has exited, once.
    exited: Receiver<()>,
    done: bool,
    /// Dropped once the group has been killed, which lets the watching thread reap the browser.
    reap: Option<Sender<()>>,
}

impl Owned {
    /// Waits up to `wait` for the browser to exit by itself. True if it has.
    pub(crate) fn wait_exit(&mut self, wait: Duration) -> bool {
        if !self.done {
            self.done = self.exited.recv_timeout(wait).is_ok();
        }
        self.done
    }

    /// Kills the browser and every process it started.
    pub(crate) fn kill(&mut self) {
        // The process group outlives its leader while any member runs, so it is killed whether or not the
        // browser itself has exited; but only once, before the browser may be reaped.
        if let Some(reap) = self.reap.take() {
            if let Some(group) = i32::try_from(self.group).ok().and_then(Pid::from_raw) {
                let _ = kill_process_group(group, Signal::KILL);
            }
            drop(reap);
        }
        self.wait_exit(Duration::from_secs(2));
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        self.kill();
    }
}

/// What to start.
pub(crate) struct Launch<'a> {
    pub(crate) bin: &'a Path,
    pub(crate) profile: &'a Path,
    /// Arguments that hold what the browser connects to.
    pub(crate) held: &'a [String],
}

/// Whether the browser gets the environment variable `name`: only what a browser needs to run and draw text, never
/// the harness's own secrets.
fn passed(name: &str) -> bool {
    matches!(
        name,
        "PATH" | "HOME" | "USER" | "LOGNAME" | "LANG" | "LANGUAGE" | "TZ" | "TMPDIR"
    ) || ["LC_", "XDG_", "FONTCONFIG_"]
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

/// The arguments the browser always gets.
fn arguments(launch: &Launch<'_>) -> Vec<String> {
    let mut args: Vec<String> = [
        "--headless=new",
        "--remote-debugging-pipe",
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
        // A scroll is done when its input is: no animation to wait out.
        "--disable-smooth-scrolling",
        // Connections the browser only expects to need are not made.
        "--dns-prefetch-disable",
    ]
    .iter()
    .map(|&a| a.to_owned())
    .collect();
    args.push(format!("--user-data-dir={}", launch.profile.display()));
    args.extend(launch.held.iter().cloned());
    args.push("about:blank".to_owned());
    args
}

/// Starts a browser that speaks CDP to `client`, its requests from `requests`.
pub(crate) fn launch(
    launch: &Launch<'_>,
    client: &Client,
    requests: Receiver<Vec<u8>>,
) -> Result<Owned, String> {
    unpredicting(launch.profile)?;
    let mut command = Command::new("sh");
    command
        .arg("-c")
        .arg(SCRIPT)
        .arg(launch.bin)
        .args(arguments(launch))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    command.env_clear();
    for (name, value) in std::env::vars_os() {
        if name.to_str().is_some_and(passed) {
            command.env(name, value);
        }
    }
    if let Some(dir) = launch.profile.parent() {
        command.current_dir(dir);
    }
    let mut child = command
        .spawn()
        .map_err(|e| format!("{} could not start: {e}", launch.bin.display()))?;
    let group = child.id();
    let (Some(to), Some(from), Some(stderr)) =
        (child.stdin.take(), child.stdout.take(), child.stderr.take())
    else {
        let _ = child.kill();
        return Err("the browser's pipes could not be made".to_owned());
    };
    let (tell, exited) = mpsc::channel();
    let (reap, killed) = mpsc::channel();
    let owned = Owned {
        group,
        exited,
        done: false,
        reap: Some(reap),
    };
    cdp::over_pipe(client, requests, to, from)?;
    watch_exit(child, stderr, client.clone(), tell, killed)?;
    Ok(owned)
}

/// Waits until `pid` has exited, leaving it unreaped.
fn exit_of(pid: u32) -> std::io::Result<ExitStatus> {
    let pid = i32::try_from(pid)
        .ok()
        .and_then(Pid::from_raw)
        .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    loop {
        match waitid(
            WaitId::Pid(pid),
            WaitIdOptions::EXITED | WaitIdOptions::NOWAIT,
        ) {
            // A wait status as `wait` gives it: the code in the second byte, or the signal and 0x80 for a core.
            Ok(Some(status)) => {
                return Ok(ExitStatus::from_raw(match status.exit_status() {
                    Some(code) => code << 8,
                    None => {
                        status.terminating_signal().unwrap_or_default()
                            | if status.dumped() { 0x80 } else { 0 }
                    }
                }));
            }
            Ok(None) | Err(rustix::io::Errno::INTR) => {}
            Err(e) => return Err(e.into()),
        }
    }
}

/// Waits for the browser to exit, in a thread of its own, then fails the client with why; reaps it once `killed`
/// says its group has been killed, or its owner is gone.
fn watch_exit(
    mut child: Child,
    mut stderr: std::process::ChildStderr,
    client: Client,
    tell: Sender<()>,
    killed: Receiver<()>,
) -> Result<(), String> {
    let said = Arc::new(Mutex::new(Vec::<u8>::new()));
    let (heard, last) = mpsc::channel::<()>();
    let into = Arc::clone(&said);
    std::thread::Builder::new()
        .name("browser-stderr".to_owned())
        .spawn(move || {
            let mut buffer = [0u8; 4096];
            loop {
                match stderr.read(&mut buffer) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let mut kept = lock(&into);
                        kept.extend_from_slice(buffer.get(..n).unwrap_or_default());
                        let over = kept.len().saturating_sub(STDERR_KEPT);
                        kept.drain(..over);
                    }
                }
            }
            let _ = heard.send(());
        })
        .map_err(|e| format!("no thread to watch the browser: {e}"))?;
    std::thread::Builder::new()
        .name("browser-exit".to_owned())
        .spawn(move || {
            let status = exit_of(child.id());
            // Its last words, if they come soon: a process it started may hold its standard error open.
            let _ = last.recv_timeout(LAST_WORDS);
            let text = String::from_utf8_lossy(&lock(&said)).into_owned();
            let line = text
                .lines()
                .rev()
                .find(|l| !l.trim().is_empty())
                .unwrap_or_default()
                .trim()
                .to_owned();
            let how = match status {
                Ok(status) => status.to_string(),
                Err(e) => e.to_string(),
            };
            client.close(&if line.is_empty() {
                format!("the browser exited ({how})")
            } else {
                format!("the browser exited ({how}): {}", crate::field(&line, 300))
            });
            let _ = tell.send(());
            let _ = killed.recv();
            let _ = child.wait();
        })
        .map_err(|e| format!("no thread to watch the browser: {e}"))?;
    Ok(())
}

/// Turns off the browser's network prediction in `profile`: with it, the browser opens connections to hosts it
/// expects a page to load from, frames it will refuse included, before it is asked for the request.
pub(crate) fn unpredicting(profile: &Path) -> Result<(), String> {
    let default = profile.join("Default");
    std::fs::create_dir_all(&default)
        .map_err(|e| format!("{} could not be made: {e}", default.display()))?;
    let path = default.join("Preferences");
    let mut preferences = match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice::<serde_json::Value>(&bytes)
            .ok()
            .filter(serde_json::Value::is_object)
            .ok_or_else(|| format!("{} is not a browser's preferences", path.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => serde_json::json!({}),
        Err(e) => return Err(format!("{} could not be read: {e}", path.display())),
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
        .map_err(|e| format!("{} could not be written: {e}", path.display()))
}

/// A directory only this user can open, made new: whatever was there, from a browser before, is removed.
pub(crate) fn fresh_dir(dir: &Path) -> Result<(), String> {
    use std::os::unix::fs::DirBuilderExt;
    match std::fs::symlink_metadata(dir) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
            std::fs::remove_file(dir)
                .map_err(|e| format!("{} could not be removed: {e}", dir.display()))?;
        }
        // `remove_dir_all` follows no link inside it.
        Ok(_) => std::fs::remove_dir_all(dir)
            .map_err(|e| format!("{} could not be removed: {e}", dir.display()))?,
        Err(_) => {}
    }
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(dir)
        .map_err(|e| format!("{} could not be made: {e}", dir.display()))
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
    use crate::testdir::TestDir;

    #[test]
    fn prediction_is_turned_off_and_the_rest_of_a_profile_kept() {
        let profile = TestDir::new("profile");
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
            "CALLER_TOKEN",
            "OPENAI_API_KEY",
            "AWS_SECRET_ACCESS_KEY",
            "GITHUB_TOKEN",
            "SSH_AUTH_SOCK",
            "LD_PRELOAD",
        ] {
            assert!(!passed(name), "{name}");
        }
    }

    #[test]
    fn a_fresh_directory_replaces_what_was_there_and_follows_no_link() {
        use std::os::unix::fs::PermissionsExt;
        let root = TestDir::new("fresh");
        let dir = root.path().join("browser");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("Cookies"), "old").unwrap();
        fresh_dir(&dir).unwrap();
        assert!(!dir.join("Cookies").exists());
        assert_eq!(
            std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let target = root.path().join("target");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("keep"), "x").unwrap();
        std::fs::remove_dir(&dir).unwrap();
        std::os::unix::fs::symlink(&target, &dir).unwrap();
        fresh_dir(&dir).unwrap();
        assert!(target.join("keep").exists());
        assert!(std::fs::symlink_metadata(&dir).unwrap().is_dir());
    }

    #[test]
    fn the_script_takes_its_paths_as_parameters() {
        let args = arguments(&Launch {
            bin: Path::new("/bin/chromium"),
            profile: Path::new("/x/$(touch y)/profile"),
            held: &["--proxy-server=http://255.255.255.255:9".to_owned()],
        });
        assert!(!SCRIPT.contains("profile"));
        assert_eq!(args.last().map(String::as_str), Some("about:blank"));
        assert!(args.contains(&"--user-data-dir=/x/$(touch y)/profile".to_owned()));
    }
}
