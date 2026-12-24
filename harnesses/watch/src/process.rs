//! One run of a source's command: started in a session of its own, read until it has exited, and ended with everything
//! it left running in that session.

use std::ffi::OsStr;
use std::io::{ErrorKind, PipeReader, Read};
use std::os::fd::OwnedFd;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::{Errno, ioctl_fionbio, ioctl_fionread};
use rustix::process::{
    Pid, PidfdFlags, Signal, WaitId, WaitIdOptions, WaitIdStatus, kill_process, kill_process_group,
    pidfd_open, waitid,
};

/// How long what is asked to end is given before it is killed.
pub(crate) const GRACE: Duration = Duration::from_secs(2);
/// How long a line may be without its end before it is taken as it is, as a prompt is.
const UNENDED: Duration = Duration::from_millis(500);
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
    /// It could not be started.
    Unstarted,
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
            Exit::Late(_) | Exit::Unstarted => None,
        }
    }
}

impl std::fmt::Display for Exit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Exit::Code(code) => write!(f, "exited {code}"),
            Exit::Signal(signal) => write!(f, "was killed by signal {signal}"),
            Exit::Late(limit) => write!(f, "did not end within {} s", limit.as_secs()),
            Exit::Unstarted => f.write_str("could not be started"),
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

/// Whether `setpriv` and `setsid` are util-linux's: others, such as busybox's, lack what is needed here.
static ABLE: OnceLock<()> = OnceLock::new();

/// Why no source can be started with `program`, if so.
pub(crate) fn unknown(program: &str) -> Option<String> {
    if find(program).is_none() {
        return Some(format!("there is no program {program:?} to run"));
    }
    let able = || {
        let mut command = Command::new("setpriv");
        command.args(["--pdeathsig", "KILL", "--", "setsid", "--", "true"]);
        let command = command.stdin(Stdio::null()).stdout(Stdio::null());
        command
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    };
    // Only that they are there is remembered: they may be installed yet.
    if ABLE.get().is_none() {
        if !able() {
            return Some("a source needs the setpriv and setsid programs of util-linux".to_owned());
        }
        let _ = ABLE.set(());
    }
    None
}

/// Kills the command `pid`, which is not reaped, and every process in its session.
pub(crate) fn kill(pid: Pid) {
    // Its own group at once, so that none of it slips past by forking.
    let _ = kill_process_group(pid, Signal::KILL);
    for (other, group) in others(pid) {
        let _ = kill_process_group(group, Signal::KILL);
        let _ = kill_process(other, Signal::KILL);
    }
    let _ = kill_process(pid, Signal::KILL);
}

/// The processes of `session` that are alive, but for its leader, each with its group.
fn others(session: Pid) -> Vec<(Pid, Pid)> {
    let all = std::fs::read_dir("/proc").into_iter().flatten().flatten();
    all.filter_map(|entry| {
        let pid = Pid::from_raw(entry.file_name().to_str()?.parse().ok()?)?;
        let group = member(&entry.path(), session)?;
        (pid != session).then_some((pid, group))
    })
    .collect()
}

/// The group of the process whose folder in `/proc` this is, if it is of `session` and has a thread that has not ended.
fn member(process: &Path, session: Pid) -> Option<Pid> {
    // Its name is of any bytes, and may be cut within a character.
    let stat = std::fs::read(process.join("stat")).ok()?;
    let stat = String::from_utf8_lossy(&stat);
    // Past its name, which may hold anything: its state, parent, group and session.
    let mut fields = stat.get(stat.rfind(')')? + 1..)?.split_whitespace();
    let state = fields.next()?;
    let group = fields.nth(1)?.parse().ok().and_then(Pid::from_raw)?;
    if fields.next()? != session.as_raw_nonzero().to_string() {
        return None;
    }
    // One whose first thread has ended is a zombie while the others run.
    let threads = || std::fs::read_dir(process.join("task")).map_or(0, Iterator::count);
    (!matches!(state, "Z" | "X") || threads() > 1).then_some(group)
}

/// What a run's follower shares with the rest: the end of its output, which a wait asks whether it has all been read.
pub(crate) struct Out {
    pid: Pid,
    /// Whether the command was asked to end. It is asked once: a second signal would hit what cleans up after the first.
    asked: AtomicBool,
    /// Readable once the command has exited.
    pidfd: OwnedFd,
    pipe: PipeReader,
    /// Whether the follower holds output that is not in the timeline yet, and how many bytes are in it.
    busy: AtomicBool,
    passed: AtomicU64,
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
        self.waiting() == 0 && !self.busy.load(Ordering::SeqCst)
    }

    /// How many bytes wait in the pipe, whose size the command may change.
    fn waiting(&self) -> u64 {
        ioctl_fionread(&self.pipe).unwrap_or(0)
    }

    /// Whether the command has exited.
    pub(crate) fn exited(&self) -> bool {
        let mut fds = [PollFd::new(&self.pidfd, PollFlags::IN)];
        poll(&mut fds, Some(&Timespec::default())).is_ok_and(|n| n > 0)
    }

    /// How many bytes will have passed at the latest once everything printed until now is in the timeline, however much
    /// more is printed: with those that wait, those the follower may hold.
    pub(crate) fn soon(&self) -> u64 {
        let waiting = self.waiting();
        self.passed() + waiting + CHUNK as u64
    }

    pub(crate) fn passed(&self) -> u64 {
        self.passed.load(Ordering::SeqCst)
    }
}

/// What a follower is told of a run.
pub(crate) enum Printed<'a> {
    Bytes(&'a [u8]),
    /// The line begun is taken as it is.
    Unended,
    Exited(Exit),
}

/// Takes what a run prints, and answers since when a line is without its end, if one is.
type Take<'a> = dyn FnMut(Printed<'_>) -> Option<Instant> + 'a;

/// A command that runs, or has exited and is not reaped yet, so its pid, which is its session's id, is still its own.
pub(crate) struct Running {
    child: Child,
    pub(crate) pid: Pid,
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
        if let Some(why) = unknown(program) {
            return Err(why);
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
                out: Arc::new(Out {
                    pid,
                    asked: AtomicBool::new(false),
                    pidfd,
                    pipe: out,
                    busy: AtomicBool::new(false),
                    passed: AtomicU64::new(0),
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

    /// Tells `take` what the command prints as it comes, and that it exited, until nothing in its session can print
    /// more. One that runs past `limit` is ended. `take` answers since when a line is without its end, if one is. What it
    /// left that could not be killed is returned.
    pub(crate) fn follow(&mut self, limit: Option<Duration>, take: &mut Take<'_>) -> Vec<Pid> {
        let mut buf = vec![0; CHUNK];
        let mut open = true;
        let mut unended: Option<Instant> = None;
        // When it is next asked to end, and then killed.
        let mut ends = limit.map(|limit| Instant::now() + limit);
        loop {
            let mut fds = vec![PollFd::new(&self.out.pidfd, PollFlags::IN)];
            if open {
                fds.push(PollFd::new(&self.out.pipe, PollFlags::IN));
            }
            let cut = unended.map(|since| since + UNENDED);
            let until = cut.into_iter().chain(ends).min();
            match poll(&mut fds, until.map(time_to).as_ref()) {
                Err(Errno::INTR) => continue,
                Err(_) => break,
                Ok(_) => {}
            }
            let ready = |fd: Option<&PollFd<'_>>| fd.is_some_and(|fd| !fd.revents().is_empty());
            let (exited, printed) = (ready(fds.first()), ready(fds.get(1)));
            if exited {
                break;
            }
            if printed {
                open = self.read(&mut buf, &mut unended, take).is_some();
            }
            let now = Instant::now();
            // Only once there is no more of it to read.
            if !printed && cut.is_some_and(|at| now >= at) {
                unended = take(Printed::Unended);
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
        open = open && self.drain(&mut buf, &mut unended, take);
        take(Printed::Exited(self.exit()));
        // What it left running is asked to end, and killed after a grace.
        let mut left = others(self.pid);
        if !left.is_empty() {
            self.out.terminate();
        }
        let until = Instant::now() + GRACE;
        while !left.is_empty() && Instant::now() < until {
            if open {
                let mut fds = [PollFd::new(&self.out.pipe, PollFlags::IN)];
                let _ = poll(&mut fds, Some(&time_to(Instant::now() + LOOK)));
                open = self.read(&mut buf, &mut unended, take).is_some();
            } else {
                std::thread::sleep(LOOK);
            }
            left = others(self.pid);
        }
        // In any case: what forks all the while can slip past a look, but not out of its group.
        let _ = kill_process_group(self.pid, Signal::KILL);
        for _ in 0..KILLS {
            if left.is_empty() {
                break;
            }
            kill(self.pid);
            std::thread::sleep(LOOK);
            left = others(self.pid);
        }
        if open {
            self.drain(&mut buf, &mut unended, take);
        }
        take(Printed::Unended);
        left.into_iter().map(|(pid, _)| pid).collect()
    }

    /// Reads what is there, without waiting for more: whether more can come.
    fn drain(&self, buf: &mut [u8], unended: &mut Option<Instant>, take: &mut Take<'_>) -> bool {
        let mut drained = 0;
        while drained < DRAIN_MAX {
            match self.read(buf, unended, take) {
                None => return false,
                Some(0) => return true,
                Some(n) => drained += n,
            }
        }
        true
    }

    /// Reads what is there: how much, 0 if there is nothing yet, or `None` once every end that prints is closed.
    fn read(
        &self,
        buf: &mut [u8],
        unended: &mut Option<Instant>,
        take: &mut Take<'_>,
    ) -> Option<usize> {
        self.out.busy.store(true, Ordering::SeqCst);
        let read = match (&self.out.pipe).read(buf) {
            Ok(0) => None,
            Ok(n) => {
                *unended = take(Printed::Bytes(buf.get(..n).unwrap_or_default()));
                self.out.passed.fetch_add(n as u64, Ordering::SeqCst);
                Some(n)
            }
            Err(e) if matches!(e.kind(), ErrorKind::Interrupted | ErrorKind::WouldBlock) => Some(0),
            Err(_) => None,
        };
        self.out.busy.store(false, Ordering::SeqCst);
        read
    }

    /// How the command, which has exited, did. It is not reaped yet.
    fn exit(&self) -> Exit {
        let flags = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
        let status = waitid(WaitId::Pid(self.pid), flags).ok().flatten();
        let code = status
            .as_ref()
            .and_then(WaitIdStatus::exit_status)
            .map(Exit::Code);
        let signal = status
            .and_then(|s| s.terminating_signal())
            .map(Exit::Signal);
        let exit = code.or(signal).unwrap_or(Exit::Signal(0));
        self.late.map_or(exit, Exit::Late)
    }

    /// Reaps the command, which has exited. Its pid may be another's from here on.
    pub(crate) fn reap(&mut self) {
        self.reaped = true;
        let _ = self.child.wait();
    }
}

/// The time left until `until`, as `poll` takes it.
fn time_to(until: Instant) -> Timespec {
    Timespec::try_from(until.saturating_duration_since(Instant::now())).unwrap_or_default()
}
