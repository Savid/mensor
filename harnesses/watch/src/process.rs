//! One run of a source's command: started in a session of its own, read until it has exited, and ended with everything
//! it left running in that session.

use std::ffi::OsStr;
use std::io::{ErrorKind, PipeReader, Read};
use std::os::fd::OwnedFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use harness_kit::session::kill_session;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::{Errno, ioctl_fionbio, ioctl_fionread};
use rustix::process::{Pid, PidfdFlags, Signal, kill_process, kill_process_group, pidfd_open};

/// How long what is asked to end is given before it is killed.
pub(crate) const GRACE: Duration = Duration::from_secs(2);
/// How long output that ends in no newline must be quiet to be taken as a line, as a prompt is.
const QUIET: Duration = Duration::from_millis(500);
/// How often it is looked whether what a command left has ended, and how often what will not die is killed.
const LOOK: Duration = Duration::from_millis(20);
const KILLS: usize = 50;
/// Most bytes read once everything a command started is dead: more than a pipe holds.
const DRAIN_MAX: usize = 2 * 1024 * 1024;
/// Bytes read at a time: as many as a pipe holds, so that one read takes all there is.
const CHUNK: usize = 64 * 1024;

/// How a run ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Exit {
    Code(i32),
    Signal(i32),
    /// It ran for longer than this, and was ended.
    Late(Duration),
}

impl Exit {
    pub(crate) fn ok(self) -> bool {
        self == Exit::Code(0)
    }

    /// Its status as a shell gives it, if it ended by itself or by a signal.
    pub(crate) fn status(self) -> Option<i32> {
        match self {
            Exit::Code(code) => Some(code),
            Exit::Signal(signal) => Some(128 + signal),
            Exit::Late(_) => None,
        }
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
            Exit::Late(limit) => write!(f, "did not end within {} s", limit.as_secs()),
        }
    }
}

/// The program `name` runs, as `execvp` finds it: a path as it is, or the first of its name on `PATH`.
fn find(name: &str) -> Option<PathBuf> {
    let runs = |path: &Path| {
        path.metadata()
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    };
    if name.contains('/') {
        return Some(PathBuf::from(name)).filter(|p| runs(p));
    }
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(OsStr::new(name)))
        .find(|p| runs(p))
}

/// Kills the command `pid`, which is not reaped, and every process in its session.
pub(crate) fn kill(pid: Pid) {
    kill_session(pid);
    let _ = kill_process(pid, Signal::KILL);
}

/// Whether a process other than its leader is alive in `session`.
fn peopled(session: Pid) -> bool {
    let id = session.as_raw_nonzero().get();
    let all = std::fs::read_dir("/proc").into_iter().flatten().flatten();
    all.filter_map(|entry| {
        let pid: i32 = entry.file_name().to_str()?.parse().ok()?;
        let stat = std::fs::read_to_string(entry.path().join("stat")).ok()?;
        // Past its name, which may hold anything: its state, parent, group and session.
        let mut fields = stat.get(stat.rfind(')')? + 1..)?.split_whitespace();
        let state = fields.next()?;
        Some(pid != id && state != "Z" && fields.nth(2)?.parse() == Ok(id))
    })
    .any(|other| other)
}

/// What a run's follower shares with the rest: the end of its output, which a wait asks whether it has all been read.
pub(crate) struct Out {
    pid: Pid,
    /// Whether the command was asked to end. It is asked once: a second signal would hit what cleans up after the first.
    asked: AtomicBool,
    pipe: PipeReader,
    /// Whether the follower holds output that is not in the timeline yet, and how many times it has read.
    busy: AtomicBool,
    reads: AtomicU64,
}

impl Out {
    /// Asks the command, which must not be reaped, to end, and its process group once it leads one.
    pub(crate) fn terminate(&self) {
        if !self.asked.swap(true, Ordering::SeqCst)
            && kill_process_group(self.pid, Signal::TERM).is_err()
        {
            let _ = kill_process(self.pid, Signal::TERM);
        }
    }

    /// Whether everything printed until now is in the timeline.
    pub(crate) fn taken(&self) -> bool {
        // In this order: what leaves the pipe does so while the follower is busy.
        ioctl_fionread(&self.pipe).is_ok_and(|n| n == 0) && !self.busy.load(Ordering::SeqCst)
    }

    /// How many reads there will have been once everything printed until now is in the timeline, however much more is
    /// printed: the one that may be under way, and one begun after it.
    pub(crate) fn soon(&self) -> u64 {
        self.reads.load(Ordering::SeqCst) + 2
    }

    pub(crate) fn reads(&self) -> u64 {
        self.reads.load(Ordering::SeqCst)
    }
}

/// A command that runs, or has exited and is not reaped yet, so its pid, which is its session's id, is still its own.
pub(crate) struct Running {
    child: Child,
    pub(crate) pid: Pid,
    /// Readable once the command has exited.
    pidfd: OwnedFd,
    pub(crate) out: Arc<Out>,
    /// How long it ran past, if it was ended for that.
    late: Option<Duration>,
    reaped: bool,
}

/// A run nobody follows to its end is killed, not left.
impl Drop for Running {
    fn drop(&mut self) {
        if !self.reaped {
            kill(self.pid);
            self.reap();
        }
    }
}

impl Running {
    /// Starts `argv` with no input, and its output and errors in one pipe, so they keep their order.
    ///
    /// It leads a session of its own, through the `setsid` program: harness-kit's `stop` kills the sessions a wedged
    /// daemon's children lead. Through `setpriv` it is killed when the thread that started it ends, as when the daemon
    /// is killed. Safe Rust has no other way to do either.
    pub(crate) fn start(argv: &[String]) -> Result<Running, String> {
        let (program, rest) = argv.split_first().ok_or("no command to start")?;
        if find(program).is_none() {
            return Err(format!("there is no program {program:?} to run"));
        }
        for needed in ["setpriv", "setsid"] {
            if find(needed).is_none() {
                return Err(format!(
                    "a source needs the {needed} program (util-linux), and there is none"
                ));
            }
        }
        let pipe = |e: std::io::Error| format!("cannot make a pipe: {e}");
        let (out, end) = std::io::pipe().map_err(pipe)?;
        ioctl_fionbio(&out, true).map_err(|e| pipe(e.into()))?;
        let mut child = Command::new("setpriv")
            .args(["--pdeathsig", "KILL", "--", "setsid", "--", program])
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
                out: Arc::new(Out {
                    pid,
                    asked: AtomicBool::new(false),
                    pipe: out,
                    busy: AtomicBool::new(false),
                    reads: AtomicU64::new(0),
                }),
                late: None,
                reaped: false,
            }),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                Err(format!("cannot wait for {program} to exit: {e}"))
            }
        }
    }

    /// Hands `take` what the command prints as it comes, and `None` once it has been quiet for a while, until it has
    /// exited and nothing in its session can print more. One that runs past `limit` is ended.
    pub(crate) fn follow(&mut self, limit: Option<Duration>, take: &mut dyn FnMut(Option<&[u8]>)) {
        let mut buf = vec![0; CHUNK];
        let mut open = true;
        let mut quiet: Option<Instant> = None;
        // When it is next asked to end, and then killed.
        let mut ends = limit.map(|limit| Instant::now() + limit);
        loop {
            let mut fds = vec![PollFd::new(&self.pidfd, PollFlags::IN)];
            if open {
                fds.push(PollFd::new(&self.out.pipe, PollFlags::IN));
            }
            let until = quiet.into_iter().chain(ends).min();
            match poll(&mut fds, until.map(left).as_ref()) {
                Err(Errno::INTR) => continue,
                Err(_) => break,
                Ok(_) => {}
            }
            let ready = |fd: Option<&PollFd<'_>>| fd.is_some_and(|fd| !fd.revents().is_empty());
            let (exited, printed) = (ready(fds.first()), ready(fds.get(1)));
            if printed {
                open = self.read(&mut buf, take).is_some();
                quiet = open.then(|| Instant::now() + QUIET);
            }
            if exited {
                break;
            }
            let now = Instant::now();
            if quiet.is_some_and(|at| now >= at) {
                quiet = None;
                take(None);
            }
            if ends.is_some_and(|at| now >= at) {
                if self.late.is_none() {
                    self.late = limit;
                    self.out.terminate();
                    ends = Some(now + GRACE);
                } else {
                    kill(self.pid);
                    ends = None;
                }
            }
        }
        // What it left running is asked to end, and killed after a grace.
        self.out.terminate();
        let until = Instant::now() + GRACE;
        while peopled(self.pid) && Instant::now() < until {
            if open {
                let mut fds = [PollFd::new(&self.out.pipe, PollFlags::IN)];
                let _ = poll(&mut fds, Some(&left(Instant::now() + LOOK)));
                open = self.read(&mut buf, take).is_some();
            } else {
                std::thread::sleep(LOOK);
            }
        }
        // More than once, as one that forks meanwhile can slip past.
        for _ in 0..KILLS {
            if !peopled(self.pid) {
                break;
            }
            kill(self.pid);
            std::thread::sleep(LOOK);
        }
        let mut drained = 0;
        while open && drained < DRAIN_MAX {
            match self.read(&mut buf, take) {
                Some(n) if n > 0 => drained += n,
                _ => break,
            }
        }
    }

    /// Reads what is there: how much, 0 if there is nothing yet, or `None` once every end that prints is closed.
    fn read(&self, buf: &mut [u8], take: &mut dyn FnMut(Option<&[u8]>)) -> Option<usize> {
        self.out.busy.store(true, Ordering::SeqCst);
        let read = match (&self.out.pipe).read(buf) {
            Ok(0) => None,
            Ok(n) => {
                take(buf.get(..n));
                Some(n)
            }
            Err(e) if matches!(e.kind(), ErrorKind::Interrupted | ErrorKind::WouldBlock) => Some(0),
            Err(_) => None,
        };
        self.out.reads.fetch_add(1, Ordering::SeqCst);
        self.out.busy.store(false, Ordering::SeqCst);
        read
    }

    /// Reaps the command, which has exited: how it ended. Its pid may be another's from here on.
    pub(crate) fn reap(&mut self) -> Exit {
        self.reaped = true;
        let exit = self.child.wait().map_or(Exit::Signal(0), Exit::from);
        self.late.map_or(exit, Exit::Late)
    }
}

/// The time left until `until`, as `poll` takes it.
fn left(until: Instant) -> Timespec {
    Timespec::try_from(until.saturating_duration_since(Instant::now())).unwrap_or_default()
}
