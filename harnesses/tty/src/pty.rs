//! One program in a pseudo-terminal: spawned as the leader of its own session with the terminal as its controlling
//! terminal, read and written through the master side, and ended with its whole session.
//!
//! Two things are done in the child between fork and exec, the crate's one `unsafe`, as no safe API does them: it takes
//! the terminal as its controlling one, and it sets the terminal's signals back to their defaults. A signal ignored at
//! exec stays ignored, and a shell cannot trap it back, so a harness started where ^C is ignored (under `nohup`, or as a
//! background job of a script) would hand that on to every program it runs.

use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, PipeReader, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use harness_kit::session::{exit_of, kill_session};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::ioctl_fionbio;
use rustix::process::{
    Pid, Signal, WaitId, WaitIdOptions, ioctl_tiocsctty, kill_process_group, setsid, waitid,
};
use rustix::pty::{grantpt, ptsname, unlockpt};
use rustix::termios::{LocalModes, Winsize, tcgetattr, tcgetpgrp, tcsetwinsize};
use serde::Serialize;

/// Longest a program is given to end after SIGHUP before its group is killed.
const HANGUP_GRACE: Duration = Duration::from_millis(300);

/// Longest the program is waited for once its terminal has closed.
const EXIT_GRACE: Duration = Duration::from_millis(500);

/// The signals a program in a terminal expects at their defaults: a hangup, ^C, ^\, ^Z, background reads and writes,
/// and a closed pipe.
const TERMINAL_SIGNALS: [libc::c_int; 7] = [
    libc::SIGHUP,
    libc::SIGINT,
    libc::SIGQUIT,
    libc::SIGTSTP,
    libc::SIGTTIN,
    libc::SIGTTOU,
    libc::SIGPIPE,
];

/// The calls a program that takes keys as they are typed sleeps in until one comes. The older of them are gone from
/// newer architectures.
#[cfg(target_os = "linux")]
const POLLS: &[libc::c_long] = &[
    libc::SYS_pselect6,
    libc::SYS_ppoll,
    libc::SYS_epoll_pwait,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_select,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_poll,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_epoll_wait,
];

/// What a program in the foreground waits for its user to type.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Input {
    /// A line, shown as it is typed.
    Line,
    /// A line that is not shown, as a password is not.
    Hidden,
    /// Keys, each taken as it is typed: an editor, a menu, a line editor.
    Keys,
}

/// Whether the program in the foreground waits for its user.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Waits {
    /// The system does not show it.
    Unknown,
    /// It waits for this.
    #[serde(untagged)]
    For(Input),
    /// It works on.
    #[serde(untagged)]
    No,
}

/// Has the child lead a session of its own, with its standard input as the controlling terminal, and set
/// [`TERMINAL_SIGNALS`] to their defaults before it execs, whatever it inherited.
#[expect(
    unsafe_code,
    reason = "a session is made and a disposition reset between fork and exec only through pre_exec, which is unsafe"
)]
fn in_its_own_session(command: &mut Command) {
    // SAFETY: after fork the closure only calls signal(2), setsid(2) and ioctl(2), which are async-signal-safe or bare
    // system calls, with constant arguments: it allocates nothing and takes no lock.
    unsafe {
        command.pre_exec(|| {
            for signal in TERMINAL_SIGNALS {
                libc::signal(signal, libc::SIG_DFL);
            }
            setsid()?;
            ioctl_tiocsctty(rustix::stdio::stdin())?;
            Ok(())
        });
    }
}

/// What a read of the terminal found.
#[derive(Debug, PartialEq, Eq)]
pub enum Got {
    /// This many bytes, now in the buffer.
    Bytes(usize),
    /// Nothing arrived before the deadline.
    Nothing,
    /// The terminal closed: every process holding it has gone.
    Closed,
    /// The program has exited; something it started may still hold the terminal.
    Exited,
}

/// A program in a pseudo-terminal: the master side, the child, and its exit.
pub struct Pty {
    master: File,
    /// The terminal's path, which the program has open.
    #[cfg(target_os = "linux")]
    name: String,
    child: Child,
    /// Readable once the program has exited, so its end is waited for, not polled. None before Linux 5.3.
    exit: Option<OwnedFd>,
    status: Option<i32>,
    /// Whether the program has been reaped. Until then its pid, which is its group's id, cannot be reused, so the
    /// group is signalled only before.
    reaped: bool,
}

impl Pty {
    /// Starts `argv` in a new terminal of `rows` by `cols`, in `cwd` if given, with `env` added to the environment.
    pub fn spawn(
        argv: &[String],
        rows: u16,
        cols: u16,
        cwd: Option<&Path>,
        env: &[(&str, String)],
    ) -> Result<Pty, String> {
        let (program, rest) = argv.split_first().ok_or("no program to start")?;
        if let Some(cwd) = cwd.filter(|cwd| !cwd.is_dir()) {
            return Err(format!("{} is not a directory to start in", cwd.display()));
        }
        // What `posix_openpt` opens. That takes no close-on-exec flag on macOS, and std always sets it.
        let terminal = |path: &str| {
            OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(rustix::fs::OFlags::NOCTTY.bits().cast_signed())
                .open(path)
        };
        let master =
            terminal("/dev/ptmx").map_err(|e| format!("cannot open a pseudo-terminal: {e}"))?;
        grantpt(&master).map_err(|e| format!("grantpt: {e}"))?;
        unlockpt(&master).map_err(|e| format!("unlockpt: {e}"))?;
        let name = ptsname(&master, Vec::new()).map_err(|e| format!("ptsname: {e}"))?;
        let name = name
            .to_str()
            .map_err(|_| "the terminal's name is not UTF-8".to_owned())?
            .to_owned();
        let size = Winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // A program that reads nothing leaves no room for more keys: a write then waits by a deadline, not for ever.
        ioctl_fionbio(&master, true).map_err(|e| format!("cannot unblock the terminal: {e}"))?;
        let slave = terminal(&name).map_err(|e| format!("cannot open {name}: {e}"))?;
        tcsetwinsize(&slave, size).map_err(|e| format!("cannot size the terminal: {e}"))?;
        let stdio = || -> Result<Stdio, String> {
            slave
                .try_clone()
                .map(Stdio::from)
                .map_err(|e| format!("cannot share the terminal: {e}"))
        };
        let mut command = Command::new(program);
        command
            .args(rest)
            .stdin(stdio()?)
            .stdout(stdio()?)
            .stderr(stdio()?)
            .env("TERM", "xterm")
            // This is not the terminal that the harness may have been started in.
            .env_remove("TERM_PROGRAM");
        for (k, v) in env {
            command.env(k, v);
        }
        in_its_own_session(&mut command);
        if let Some(cwd) = cwd {
            command.current_dir(cwd);
        }
        let child = command
            .spawn()
            .map_err(|e| format!("cannot start {program}: {e}"))?;
        drop(slave);
        let exit = exit_of(Pid::from_child(&child));
        Ok(Pty {
            master,
            #[cfg(target_os = "linux")]
            name,
            child,
            exit,
            status: None,
            reaped: false,
        })
    }

    /// The program's process ID.
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// The program's exit status once it has ended: its code, or 128 and the signal that ended it. It is left
    /// unreaped, so its group's id stays its own until [`Pty::end`].
    pub fn status(&mut self) -> Option<i32> {
        if self.status.is_none()
            && !self.reaped
            && let Some(pid) = Pid::from_raw(i32::try_from(self.child.id()).unwrap_or(0))
            && let Ok(Some(status)) = waitid(
                WaitId::Pid(pid),
                WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT,
            )
        {
            self.status = status
                .exit_status()
                .or_else(|| status.terminating_signal().map(|s| 128 + s));
        }
        self.status
    }

    /// What the program in the foreground takes when it reads its terminal, whether or not it does now.
    pub fn takes(&self) -> Option<Input> {
        let modes = tcgetattr(&self.master).ok()?.local_modes;
        Some(
            match (
                modes.contains(LocalModes::ICANON),
                modes.contains(LocalModes::ECHO),
            ) {
                (false, _) => Input::Keys,
                (true, false) => Input::Hidden,
                (true, true) => Input::Line,
            },
        )
    }

    /// What the program in the foreground is seen to wait for. One that cannot be seen, as another user's, is taken to
    /// wait for a password while the terminal hides a line.
    pub fn waiting(&self) -> Waits {
        let Some(input) = self.takes() else {
            return Waits::No;
        };
        match self.reads(input) {
            Some(true) => Waits::For(input),
            Some(false) => Waits::No,
            None if input == Input::Hidden => Waits::For(input),
            None => Waits::Unknown,
        }
    }

    /// Whether the program in the foreground sleeps until `input` is typed. macOS shows nobody but root what a process
    /// sleeps in.
    #[cfg(not(target_os = "linux"))]
    #[expect(clippy::unused_self, reason = "on Linux it is seen")]
    fn reads(&self, _: Input) -> Option<bool> {
        None
    }

    /// Whether the program in the foreground sleeps until `input` is typed, or `None` when that cannot be seen of one of
    /// its processes, and no other does.
    #[cfg(target_os = "linux")]
    fn reads(&self, input: Input) -> Option<bool> {
        let group = tcgetpgrp(&self.master).ok()?.as_raw_nonzero().to_string();
        let asks = std::fs::read_dir("/proc")
            .ok()?
            .flatten()
            .filter(|entry| in_group(&entry.path(), &group).unwrap_or(false))
            .flat_map(|process| {
                // Any thread may be the one that reads: a Go or Java program's first seldom is.
                let threads = std::fs::read_dir(process.path().join("task"));
                threads.into_iter().flatten().flatten().map(move |thread| {
                    let first = thread.file_name() == process.file_name();
                    self.asks(&thread.path(), first, input)
                })
            });
        let mut seen = Some(false);
        for asks in asks {
            match asks {
                Some(true) => return Some(true),
                Some(false) => {}
                None => seen = None,
            }
        }
        seen
    }

    /// Whether the program itself is in the foreground, and not one that it started in a group of its own.
    pub fn foreground(&self) -> bool {
        tcgetpgrp(&self.master)
            .is_ok_and(|group| group.as_raw_nonzero().get().unsigned_abs() == self.pid())
    }

    /// Whether the thread at `proc` sleeps until something is typed: in a read or a splice of the terminal, or, but for
    /// a line it would see typed, in a call that waits on several files. Only the `first` of a process counts there, as
    /// others wait for work in such calls. `None` when that cannot be seen.
    #[cfg(target_os = "linux")]
    fn asks(&self, proc: &Path, first: bool, input: Input) -> Option<bool> {
        let call = match std::fs::read_to_string(proc.join("syscall")) {
            Err(e) if e.kind() == ErrorKind::PermissionDenied => return None,
            // It ended meanwhile.
            Err(_) => return Some(false),
            Ok(call) => call,
        };
        let mut call = call.split_whitespace();
        // One that does not sleep is "running".
        let Ok(number) = call.next()?.parse::<libc::c_long>() else {
            return Some(false);
        };
        // The first argument of either is what it reads from. `cat` of coreutils 9.12 splices.
        if ![libc::SYS_read, libc::SYS_splice].contains(&number) {
            return Some(first && input != Input::Line && POLLS.contains(&number));
        }
        let fd = u32::from_str_radix(call.next()?.strip_prefix("0x")?, 16).ok()?;
        let file = std::fs::read_link(proc.join("fd").join(fd.to_string())).ok()?;
        Some(file == Path::new(&self.name) || file == Path::new("/dev/tty"))
    }

    /// Writes `bytes` to the program as it makes room for them, until `until` at the latest: how many went.
    pub fn write(&mut self, bytes: &[u8], until: Instant) -> Result<usize, String> {
        let mut sent = 0;
        while let Some(rest) = bytes.get(sent..).filter(|rest| !rest.is_empty()) {
            match self.master.write(rest) {
                Ok(n) => sent += n,
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    if Instant::now() >= until {
                        break;
                    }
                    let mut fds = [PollFd::new(&self.master, PollFlags::OUT)];
                    match poll(&mut fds, Some(&timeout(until))) {
                        Ok(_) | Err(rustix::io::Errno::INTR) => {}
                        Err(e) => return Err(format!("cannot wait on the terminal: {e}")),
                    }
                }
                Err(e) => return Err(format!("cannot write to the terminal: {e}")),
            }
        }
        Ok(sent)
    }

    /// Reads what the program wrote into `buf`, waiting until `until` at the latest for something to arrive or for
    /// the program to exit.
    pub fn read(&mut self, buf: &mut [u8], until: Instant) -> Result<Got, String> {
        let timeout = timeout(until);
        let (output, exited) = {
            let mut fds = vec![PollFd::new(&self.master, PollFlags::IN)];
            if let Some(exit) = self.exit.as_ref().filter(|_| self.status.is_none()) {
                fds.push(PollFd::new(exit, PollFlags::IN));
            }
            loop {
                match poll(&mut fds, Some(&timeout)) {
                    Ok(_) => break,
                    Err(rustix::io::Errno::INTR) => {}
                    Err(e) => return Err(format!("cannot wait on the terminal: {e}")),
                }
            }
            let ready = |fd: Option<&PollFd<'_>>| fd.is_some_and(|fd| !fd.revents().is_empty());
            (ready(fds.first()), ready(fds.get(1)))
        };
        if !output {
            if exited {
                // macOS tells of it a moment before it can be reaped.
                self.wait_exit(Instant::now() + EXIT_GRACE);
                return Ok(Got::Exited);
            }
            return Ok(Got::Nothing);
        }
        let got = match self.master.read(buf) {
            Ok(0) => Got::Closed,
            Ok(n) => Got::Bytes(n),
            // Linux answers EIO, and macOS an end, once the last process holding the terminal has closed it.
            Err(e) if e.raw_os_error() == Some(rustix::io::Errno::IO.raw_os_error()) => Got::Closed,
            Err(e) if matches!(e.kind(), ErrorKind::Interrupted | ErrorKind::WouldBlock) => {
                Got::Nothing
            }
            Err(e) => return Err(format!("cannot read the terminal: {e}")),
        };
        if got == Got::Closed {
            // The terminal can hang up a moment before its last holder can be reaped.
            self.wait_exit(Instant::now() + EXIT_GRACE);
        }
        Ok(got)
    }

    /// Waits until there is output to read, or `stop` has closed: whether there is output. Once the terminal has closed
    /// there is none.
    pub fn output_before(&self, stop: &PipeReader) -> bool {
        let mut fds = [
            PollFd::new(&self.master, PollFlags::IN),
            PollFd::new(stop, PollFlags::IN),
        ];
        loop {
            match poll(&mut fds, None) {
                Ok(_) => break,
                Err(rustix::io::Errno::INTR) => {}
                Err(_) => return false,
            }
        }
        fds[1].revents().is_empty() && fds[0].revents().contains(PollFlags::IN)
    }

    /// Waits until the program has exited, or until `until`; then its status, if it has.
    pub fn wait_exit(&mut self, until: Instant) -> Option<i32> {
        while self.status().is_none() && Instant::now() < until {
            match &self.exit {
                Some(exit) => {
                    let mut fds = [PollFd::new(exit, PollFlags::IN)];
                    if poll(&mut fds, Some(&timeout(until))).is_err() {
                        break;
                    }
                }
                // Before Linux 5.3 there is no descriptor to wait on, only a short bounded retry.
                None => std::thread::sleep(Duration::from_millis(5)),
            }
        }
        self.status
    }

    /// Ends the program's session: SIGHUP to its process group, then SIGKILL, after a short grace, to every group in
    /// its session, the background jobs a shell put in groups of their own included; then reaps the program. The
    /// session is signalled only while the program, its leader, is unreaped, so its id cannot name another.
    pub fn end(&mut self) {
        if self.reaped {
            return;
        }
        let Some(pid) = Pid::from_raw(i32::try_from(self.child.id()).unwrap_or(0)) else {
            return;
        };
        if self.status().is_none() {
            let _ = kill_process_group(pid, Signal::HUP);
            self.wait_exit(Instant::now() + HANGUP_GRACE);
        }
        // Whatever else the session started may outlive its leader.
        kill_session(pid);
        let _ = kill_process_group(pid, Signal::KILL);
        let waited = self.child.wait();
        self.reaped = true;
        if self.status.is_none()
            && let Ok(status) = waited
        {
            self.status = status.code().or_else(|| status.signal().map(|s| 128 + s));
        }
    }
}

/// Whether the process at `proc` is in `group`.
#[cfg(target_os = "linux")]
fn in_group(proc: &Path, group: &str) -> Option<bool> {
    let stat = std::fs::read_to_string(proc.join("stat")).ok()?;
    // The name, which may hold anything, is in parentheses; the state, parent and group follow.
    Some(stat.rsplit_once(") ")?.1.split(' ').nth(2)? == group)
}

/// The time left until `until`, as `poll` takes it.
fn timeout(until: Instant) -> Timespec {
    Timespec::try_from(until.saturating_duration_since(Instant::now())).unwrap_or(Timespec {
        tv_sec: i64::MAX,
        tv_nsec: 0,
    })
}

impl Drop for Pty {
    fn drop(&mut self) {
        self.end();
    }
}
