//! One run of a source's command: started in a session of its own, read until it has exited and its output is drained,
//! and ended with everything it left running in that session.

use std::ffi::OsStr;
use std::io::{ErrorKind, PipeReader, Read};
use std::os::fd::OwnedFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use harness_kit::session::kill_session;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::{Errno, ioctl_fionbio};
use rustix::process::{Pid, PidfdFlags, Signal, kill_process_group, pidfd_open};

/// Where `setsid` may be when it is not on `PATH`.
const SETSID: [&str; 3] = ["/usr/bin/setsid", "/bin/setsid", "/system/bin/setsid"];
/// How long what a command left running may still print once the command has exited, before it is killed.
const LEFT_GRACE: Duration = Duration::from_secs(1);
/// Most bytes read once everything a command started is dead: more than a pipe holds.
const DRAIN_MAX: usize = 2 * 1024 * 1024;
/// Bytes read at a time.
const CHUNK: usize = 64 * 1024;

/// How a run ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Exit {
    Code(i32),
    Signal(i32),
}

impl Exit {
    pub(crate) fn ok(self) -> bool {
        self == Exit::Code(0)
    }
}

impl From<ExitStatus> for Exit {
    fn from(status: ExitStatus) -> Exit {
        status
            .code()
            .map_or_else(|| Exit::Signal(status.signal().unwrap_or(0)), Exit::Code)
    }
}

impl std::fmt::Display for Exit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Exit::Code(code) => write!(f, "exited {code}"),
            Exit::Signal(signal) => write!(f, "was killed by signal {signal}"),
        }
    }
}

/// The program `name` runs, as `execvp` finds it: a path as it is, or the first of its name on `PATH`.
fn find(name: &OsStr) -> Option<PathBuf> {
    let runs = |path: &Path| {
        path.metadata()
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    };
    if name.as_encoded_bytes().contains(&b'/') {
        return Some(PathBuf::from(name)).filter(|p| runs(p));
    }
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(name))
        .find(|p| runs(p))
}

/// A command that runs, or has exited and is not reaped yet, so its pid, which is its session's id, is still its own.
pub(crate) struct Running {
    child: Child,
    pub(crate) pid: Pid,
    /// Readable once the command has exited.
    pidfd: OwnedFd,
    out: PipeReader,
    reaped: bool,
}

/// A run nobody follows to its end is killed, not left.
impl Drop for Running {
    fn drop(&mut self) {
        if !self.reaped {
            kill_session(self.pid);
            self.reap();
        }
    }
}

impl Running {
    /// Starts `argv` with no input, and its output and errors in one pipe, so they keep their order.
    ///
    /// It leads a session of its own, through the `setsid` program: harness-kit's `stop` kills the sessions a wedged
    /// daemon's children lead, and safe Rust has no other way to make one.
    pub(crate) fn start(argv: &[String]) -> Result<Running, String> {
        let (program, rest) = argv.split_first().ok_or("no command to start")?;
        if find(OsStr::new(program)).is_none() {
            return Err(format!("there is no program {program:?} to run"));
        }
        let setsid = find(OsStr::new("setsid"))
            .or_else(|| SETSID.iter().map(PathBuf::from).find(|p| p.is_file()))
            .ok_or("a source needs the setsid program (util-linux), and there is none")?;
        let pipe = |e: std::io::Error| format!("cannot make a pipe: {e}");
        let (out, end) = std::io::pipe().map_err(pipe)?;
        ioctl_fionbio(&out, true).map_err(|e| pipe(e.into()))?;
        let mut child = Command::new(setsid)
            .arg(program)
            .args(rest)
            .stdin(Stdio::null())
            .stdout(end.try_clone().map_err(pipe)?)
            .stderr(end)
            .spawn()
            .map_err(|e| format!("cannot start {program}: {e}"))?;
        let opened = i32::try_from(child.id())
            .ok()
            .and_then(Pid::from_raw)
            .ok_or(Errno::SRCH)
            .and_then(|pid| Ok((pid, pidfd_open(pid, PidfdFlags::empty())?)));
        match opened {
            Ok((pid, pidfd)) => Ok(Running {
                child,
                pid,
                pidfd,
                out,
                reaped: false,
            }),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                Err(format!("cannot wait for {program} to exit: {e}"))
            }
        }
    }

    /// Hands `take` what the command prints as it comes, until it has exited and nothing it started can print more.
    ///
    /// What the command leaves running is asked to end, and killed once its output closes or a second has passed. A
    /// process that made a session of its own is not found: what it prints from then on is not read.
    pub(crate) fn follow(&mut self, take: &mut dyn FnMut(&[u8])) {
        let mut buf = vec![0; CHUNK];
        let mut open = true;
        let mut left: Option<Instant> = None;
        while left.is_none() || open {
            let mut fds = Vec::with_capacity(2);
            if open {
                fds.push(PollFd::new(&self.out, PollFlags::IN));
            }
            if left.is_none() {
                fds.push(PollFd::new(&self.pidfd, PollFlags::IN));
            }
            let wait = left.map(|until| {
                Timespec::try_from(until.saturating_duration_since(Instant::now()))
                    .unwrap_or_default()
            });
            match poll(&mut fds, wait.as_ref()) {
                Err(Errno::INTR) => continue,
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            let printed = open && fds.first().is_some_and(|fd| !fd.revents().is_empty());
            let exited = left.is_none() && fds.last().is_some_and(|fd| !fd.revents().is_empty());
            if exited {
                let _ = kill_process_group(self.pid, Signal::TERM);
                left = Some(Instant::now() + LEFT_GRACE);
            }
            if printed {
                open = self.read(&mut buf, take).is_some();
            }
            if left.is_some_and(|until| Instant::now() >= until) {
                break;
            }
        }
        kill_session(self.pid);
        let mut drained = 0;
        while open && drained < DRAIN_MAX {
            match self.read(&mut buf, take) {
                Some(n) if n > 0 => drained += n,
                _ => break,
            }
        }
    }

    /// Reads what is there: how much, 0 if there is nothing yet, or `None` once every end that prints is closed.
    fn read(&mut self, buf: &mut [u8], take: &mut dyn FnMut(&[u8])) -> Option<usize> {
        match self.out.read(buf) {
            Ok(0) => None,
            Ok(n) => {
                take(buf.get(..n).unwrap_or_default());
                Some(n)
            }
            Err(e) if matches!(e.kind(), ErrorKind::Interrupted | ErrorKind::WouldBlock) => Some(0),
            Err(_) => None,
        }
    }

    /// Reaps the command, which has exited: how it ended. Its pid may be another's from here on.
    pub(crate) fn reap(&mut self) -> Exit {
        self.reaped = true;
        self.child.wait().map_or(Exit::Signal(0), Exit::from)
    }
}
