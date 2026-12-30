//! What the tests that start the binaries share.

use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

/// A process a test started, stopped and waited for when the test ends,
/// however it ends.
pub(crate) struct Running(pub(crate) Child);

impl Running {
    /// Asks the process to stop with `signal`, and waits up to `within` for
    /// it to end.
    fn ask(&mut self, signal: &str, within: Duration) -> Option<ExitStatus> {
        if let Ok(Some(status)) = self.0.try_wait() {
            return Some(status);
        }
        // Not reaped, so its id is still its own.
        let pid = self.0.id().to_string();
        let _ = Command::new("kill").args([signal, &pid]).status();
        let deadline = Instant::now() + within;
        while Instant::now() < deadline {
            if let Ok(Some(status)) = self.0.try_wait() {
                return Some(status);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        None
    }

    /// Asks the process to stop, as a person or a service manager does, and
    /// waits for it to end.
    pub(crate) fn terminate(&mut self) -> ExitStatus {
        self.end("-TERM")
    }

    /// The same, as a terminal does when it is closed.
    #[allow(dead_code, reason = "not every test binary has a terminal to close")]
    pub(crate) fn hang_up(&mut self) -> ExitStatus {
        self.end("-HUP")
    }

    fn end(&mut self, signal: &str) -> ExitStatus {
        let ended = self.ask(signal, Duration::from_secs(10));
        ended.expect("the process stops when it is asked to")
    }
}

impl Drop for Running {
    /// Asks first, so that a hand ends what its commands left running, then
    /// kills.
    fn drop(&mut self) {
        if self.ask("-TERM", Duration::from_secs(2)).is_none() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

/// The binary `bin` with no environment but `PATH` and `vars`, its output
/// thrown away.
pub(crate) fn spawn(bin: &str, args: &[&str], vars: &[(&str, &str)]) -> Running {
    spawn_logging(bin, args, vars, Stdio::null())
}

/// Starts `bin` as [`spawn`] does, its log, on standard error, to `log`.
pub(crate) fn spawn_logging(
    bin: &str,
    args: &[&str],
    vars: &[(&str, &str)],
    log: impl Into<Stdio>,
) -> Running {
    let child = Command::new(bin)
        .args(args)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .envs(vars.iter().copied())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log)
        .spawn()
        .unwrap();
    Running(child)
}

/// A command that asks of the process that ran it: its id, then its
/// environment.
#[cfg(target_os = "linux")]
pub(crate) const PROBE: &str = "echo parent=$PPID; cat /proc/$PPID/environ";

/// A command that leaves a process running, and says its id.
pub(crate) const LEAVES: &str = "sleep 30 >/dev/null 2>&1 & echo leftover=$!";

/// The id of the process a [`LEAVES`] command said it left, in `text`,
/// which may hold the command itself too.
pub(crate) fn leftover(text: &str) -> u32 {
    text.split("leftover=")
        .skip(1)
        .find_map(|after| {
            let digits: String = after.chars().take_while(char::is_ascii_digit).collect();
            digits.parse().ok()
        })
        .expect("the command said what it left")
}

/// Whether the process `pid` has ended, reaped or not yet.
pub(crate) fn gone(pid: u32) -> bool {
    let pid = pid.to_string();
    let asked = Command::new("ps")
        .args(["-o", "stat=", "-p", &pid])
        .output();
    let stat = asked.unwrap().stdout;
    stat.is_empty() || stat.starts_with(b"Z")
}

/// Waits up to five seconds for the process `pid` to end.
pub(crate) fn ends(pid: u32) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !gone(pid) {
        assert!(Instant::now() < deadline, "{pid} lived on");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Refuses to run as root, who reads every process and file however it is
/// set, so a test that shows something is kept from a user would pass
/// without showing it. CI runs as a user.
#[cfg(target_os = "linux")]
pub(crate) fn not_root() {
    use std::os::unix::fs::MetadataExt;
    let root = std::fs::metadata("/proc/self").is_ok_and(|me| me.uid() == 0);
    assert!(
        !root,
        "run this test as a user: root reads what it is kept from"
    );
}
