//! Linux: the keeper is the daemon's parent and the subreaper of all it starts, a process whose parent dies becomes the
//! keeper's child, whatever process group or session it has moved to. So once the daemon is gone, however it went, the
//! keeper kills every process left and knows from `wait` when there is none. While the daemon runs, the keeper blocks in
//! `wait` and reaps the orphans it is given.

use std::collections::{HashMap, HashSet};
use std::ffi::CString;
use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind, Read as _, Write as _};
use std::os::fd::{AsFd as _, AsRawFd as _, OwnedFd};
use std::os::linux::net::SocketAddrExt as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::os::unix::net::{SocketAddr, UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use rustix::event::epoll::{self, CreateFlags, EventData, EventFlags};
use rustix::event::{EventfdFlags, PollFd, PollFlags, Timespec, eventfd, poll};
use rustix::fs::inotify;
use rustix::io::Errno;
use rustix::net::sockopt::socket_peercred;
use rustix::process::{
    DumpableBehavior, Pid, PidfdFlags, Signal, Uid, WaitOptions, geteuid, getpid, getppid, getsid,
    kill_process, kill_process_group, pidfd_open, set_child_subreaper, set_dumpable_behavior,
    set_parent_process_death_signal, setsid, test_kill_process, wait,
};

use super::Found;
use crate::cli::Args;
use crate::daemon::{Paths, log, serving};
use crate::session::{Left, Record, SESSION_WAIT, Settled, nonce};

/// The variable that marks what a session starts: the nonces of the sessions it is in, joined with `:`, the outermost
/// first and its own last.
const MARK: &str = "HARNESS_SESSION";

/// How long what the daemon left is killed for, before whoever does it gives up on what does not die, such as another
/// user's process: less than `stop` waits. A keeper among it is killed after half of that.
const SWEEP: Duration = Duration::from_secs(4);

/// What may keep a daemon from starting, for whoever waits.
pub(crate) const MAY_ASK: &str = "";

/// How often one look lists the processes, at most.
const LISTS: usize = 8;

/// The name a keeper gives itself.
const KEEPER: &str = "harness-keeper";

/// What comes first in the arguments of a keeper and a daemon, and the session's directory after it.
const DIR: &str = "--dir";

/// Does what a harness's process does before anything else, and gives its arguments.
///
/// It is closed to its user's others: a key in its environment is not theirs to read there. What it runs is not closed.
#[expect(clippy::unnecessary_wraps, reason = "on macOS it may fail")]
pub(crate) fn enter(mut args: Vec<String>) -> io::Result<Vec<String>> {
    let _ = set_dumpable_behavior(DumpableBehavior::NotDumpable);
    // The mark a keeper or daemon was given, for others to read. No command has such a name.
    if let [dir, _, mark, ..] = args.as_slice()
        && dir == DIR
        && mark.strip_prefix(MARK).is_some_and(|m| m.starts_with('='))
    {
        args.remove(2);
    }
    Ok(args)
}

/// The nonces of the sessions this process is in, as [`MARK`] has them; empty in none.
fn marks() -> String {
    std::env::var(MARK).unwrap_or_default()
}

/// Runs this program's `command` in the session of `args`, inside those of `marks`, under its policy, which goes in on
/// standard input: another user can read a process's arguments, and a policy may hold a password.
fn spawn(command: &mut Command, name: &str, args: &Args, marks: &str) -> io::Result<Child> {
    // The daemon outlives this client's working directory, so it gets the session's real path.
    command.arg(DIR).arg(args.dir.canonicalize()?);
    // Its environment is closed, so this is how the end of a session around it finds it.
    if !marks.is_empty() {
        command.arg(format!("{MARK}={marks}"));
    }
    let Some(policy) = &args.policy else {
        return command.stdin(Stdio::null()).arg(name).spawn();
    };
    let mut child = command
        .args(["--policy", "@/dev/stdin", name])
        .stdin(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        // One that has already ended says itself why.
        let _ = stdin.write_all(policy.to_string().as_bytes());
    }
    Ok(child)
}

/// Starts the keeper of a daemon for `args`, with this process's environment.
pub(crate) fn spawn_keeper(args: &Args, stdout: Stdio, stderr: Stdio) -> io::Result<Child> {
    let mut command = Command::new(std::env::current_exe()?);
    let command = command.stdout(stdout).stderr(stderr);
    spawn(command, "serve", args, &marks())
}

/// The daemon, as its keeper has it.
pub(crate) struct Daemon(Pid);

impl Daemon {
    /// Starts the daemon for `args`, with this process's environment, output and errors.
    pub(crate) fn start(args: &Args) -> io::Result<Daemon> {
        // Told from its daemon by name, so that `pkill` of the harness's name ends the daemon and leaves its keeper to
        // work.
        let _ = rustix::thread::set_name(&CString::new(KEEPER)?);
        set_child_subreaper(Some(getpid()))?;
        let mut command = Command::new(std::env::current_exe()?);
        // What it starts is marked with the record's nonce, and with those of the sessions around this one.
        let marks = match marks() {
            outer if outer.is_empty() => nonce(),
            outer => format!("{outer}:{}", nonce()),
        };
        let daemon = spawn(command.env(MARK, &marks), "daemon", args, &marks)?;
        Ok(Daemon(Pid::from_child(&daemon)))
    }

    /// Waits until it has ended: its exit status, 1 if a signal ended it.
    pub(crate) fn wait(&mut self) -> io::Result<i32> {
        loop {
            match wait(WaitOptions::empty()) {
                Ok(Some((ended, status))) if ended == self.0 => {
                    return Ok(status.exit_status().unwrap_or(1));
                }
                Ok(_) | Err(Errno::INTR) => {}
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// Leaves what it started to run on.
    #[expect(clippy::unused_self, reason = "on macOS there is something to do")]
    #[expect(clippy::unnecessary_wraps, reason = "on macOS it may fail")]
    pub(crate) fn leave(&mut self) -> io::Result<()> {
        Ok(())
    }

    /// Kills everything it started, once `last_act` has passed, until none is left: those that do not die. It does not
    /// return while there is one that `/proc` does not show (`hidepid`).
    /// Another session's keeper is given half the time to end by itself, once its daemon is killed: it has files to
    /// remove.
    #[expect(clippy::unused_self, reason = "on macOS it holds the job")]
    pub(crate) fn end(&mut self, last_act: Duration) -> io::Result<Vec<Left>> {
        let began = Instant::now();
        let mut pause = Duration::from_millis(1);
        loop {
            let keepers_too = began.elapsed() > SWEEP / 2;
            if began.elapsed() >= last_act {
                kill_all(
                    descendants()
                        .into_iter()
                        .filter(|p| keepers_too || p.name != KEEPER),
                );
            }
            loop {
                match wait(WaitOptions::NOHANG) {
                    Ok(Some(_)) | Err(Errno::INTR) => {}
                    Ok(None) => break,
                    Err(_) => return Ok(Vec::new()),
                }
            }
            if began.elapsed() >= SWEEP {
                let left = descendants().into_iter().filter_map(Process::left);
                let left = still(left.collect());
                if !left.is_empty() {
                    return Ok(left);
                }
                // Nothing could tell a later `stop` when these have gone, so the keeper stays, and holds the lock, until
                // then.
                log(format_args!(
                    "something the daemon started still runs, and /proc does not show it"
                ));
                let _ = wait(WaitOptions::empty());
            }
            std::thread::sleep(pause);
            pause = (pause * 2).min(Duration::from_millis(50));
        }
    }
}

/// Every process this one started, and all that those did.
fn descendants() -> Vec<Process> {
    let me = getpid().as_raw_nonzero().get();
    let mut children: HashMap<i32, Vec<Process>> = HashMap::new();
    for process in processes() {
        children.entry(process.parent).or_default().push(process);
    }
    let mut found = Vec::new();
    let mut parents = vec![me];
    while let Some(parent) = parents.pop() {
        for child in children.remove(&parent).into_iter().flatten() {
            parents.push(child.pid);
            found.push(child);
        }
    }
    found
}

/// Makes this process the daemon. Without its keeper there is no daemon, as nothing would end what it starts: see
/// [`Watch`], from which on it ends by itself.
pub(crate) fn become_daemon() {
    // A session of its own again, so that nothing sent to the daemon's group reaches the keeper.
    let _ = setsid();
    let _ = set_parent_process_death_signal(Some(Signal::KILL));
}

/// The nonce of this daemon's session, and its keeper's pid.
pub(crate) fn mine() -> (String, u32) {
    let nonce = match marks().rsplit(':').next() {
        None | Some("") => nonce(),
        Some(own) => own.to_owned(),
    };
    (nonce, std::os::unix::process::parent_id())
}

/// Tells the keeper how the daemon ends, which the exit status does.
pub(crate) fn ending(_: i32) {}

/// Where the folder that is open as `folder` is by now. The path of one that was removed leads nowhere.
pub(crate) fn path_of(folder: &File) -> io::Result<PathBuf> {
    std::fs::read_link(format!("/proc/self/fd/{}", folder.as_raw_fd()))
}

/// What a daemon outlives by no more than it takes to end.
pub(crate) struct Watch {
    folder: File,
    keeper: Option<OwnedFd>,
}

impl Watch {
    /// Watches the session directory `dir` and this daemon's keeper.
    pub(crate) fn new(dir: &Path) -> io::Result<Watch> {
        let folder = inotify::init(inotify::CreateFlags::CLOEXEC)?;
        // A directory something still works in is deleted only once that ends, so its files are watched too.
        inotify::add_watch(
            &folder,
            dir,
            inotify::WatchFlags::DELETE | inotify::WatchFlags::DELETE_SELF,
        )?;
        let keeper = getppid()
            .ok_or(Errno::SRCH)
            .and_then(|keeper| pidfd_open(keeper, PidfdFlags::empty()))
            .ok();
        // Before Linux 5.3 there is no such descriptor, and the daemon is killed with its keeper.
        if keeper.is_some() {
            set_parent_process_death_signal(None)?;
        }
        Ok(Watch {
            folder: File::from(folder),
            keeper,
        })
    }

    /// Blocks until something in the directory, or the directory, is removed, or the keeper has gone: whether that has.
    pub(crate) fn wait(&mut self) -> io::Result<bool> {
        let mut fds = vec![PollFd::new(&self.folder, PollFlags::IN)];
        fds.extend(self.keeper.iter().map(|fd| PollFd::new(fd, PollFlags::IN)));
        let _ = poll(&mut fds, None);
        if fds.get(1).is_some_and(|fd| !fd.revents().is_empty()) {
            return Ok(true);
        }
        if !fds[0].revents().is_empty() {
            match self.folder.read(&mut [0; 4096]) {
                Err(e) if e.kind() != ErrorKind::Interrupted => return Err(e),
                _ => {}
            }
        }
        Ok(false)
    }
}

/// What the daemon waits on for whoever asked. It serves one request at a time, so there is one.
pub(crate) struct Callers {
    /// Readable once the caller of the request being served has gone.
    pub(crate) gone: OwnedFd,
    /// Readable then too, and once a `stop` waits.
    pub(crate) over: OwnedFd,
    stop: OwnedFd,
}

impl Callers {
    pub(crate) fn new() -> io::Result<Callers> {
        let gone = epoll::create(CreateFlags::CLOEXEC)?;
        let over = epoll::create(CreateFlags::CLOEXEC)?;
        let stop = eventfd(0, EventfdFlags::CLOEXEC)?;
        for fd in [&gone, &stop] {
            epoll::add(&over, fd, EventData::new_u64(0), EventFlags::IN)?;
        }
        Ok(Callers { gone, over, stop })
    }

    /// Watches the caller at the other end of `stream`. One that only writes no more has not gone.
    pub(crate) fn watch(&self, stream: &UnixStream) -> io::Result<()> {
        let nothing = EventFlags::empty();
        Ok(epoll::add(
            &self.gone,
            stream,
            EventData::new_u64(0),
            nothing,
        )?)
    }

    pub(crate) fn unwatch(&self, stream: &UnixStream) -> io::Result<()> {
        Ok(epoll::delete(&self.gone, stream.as_fd())?)
    }

    /// Says from now on that a `stop` waits.
    pub(crate) fn stopping(&self) -> io::Result<()> {
        rustix::io::write(&self.stop, &1_u64.to_ne_bytes())?;
        Ok(())
    }
}

/// A descriptor that is readable once this process's child `pid` has exited, on Linux 5.3 and later.
pub fn exit_of(pid: Pid) -> Option<OwnedFd> {
    pidfd_open(pid, PidfdFlags::empty()).ok()
}

/// A process, from fields 1 and 3 to 6 of its `/proc/<pid>/stat`.
struct Process {
    pid: i32,
    /// Its name, at most 15 bytes.
    name: String,
    /// Whether it has ended and is not reaped yet.
    zombie: bool,
    /// Whether its first thread has ended, for which Linux shows it as a zombie, and others run.
    headless: bool,
    parent: i32,
    group: i32,
    session: i32,
}

impl Process {
    fn is_me(&self) -> bool {
        self.pid == Pid::as_raw(Some(getpid()))
    }

    /// Whether it is marked as started in the session whose record has `nonce`, or in one inside that.
    fn is_of(&self, nonce: &str) -> bool {
        let process = PathBuf::from(format!("/proc/{}", self.pid));
        let read = |what| {
            if !self.headless {
                return std::fs::read(process.join(what));
            }
            // Its first thread has nothing to show.
            let mut threads = std::fs::read_dir(process.join("task"))?.flatten();
            let of_another = threads.find_map(|thread| {
                let read = std::fs::read(thread.path().join(what));
                read.ok().filter(|all| !all.is_empty())
            });
            of_another.ok_or_else(|| ErrorKind::NotFound.into())
        };
        let is_marked = |all: Vec<u8>| {
            let marks = (all.split(|b| *b == 0))
                .filter_map(|one| one.strip_prefix(MARK.as_bytes())?.strip_prefix(b"="));
            let mut nonces = marks.flat_map(|marks| marks.split(|b| *b == b':'));
            nonces.any(|one| one == nonce.as_bytes())
        };
        // A keeper's and a daemon's environment is closed, but not their arguments. Nor are another user's, who could
        // have copied the mark from there.
        let is_mine = || Pid::from_raw(self.pid).is_some_and(|pid| test_kill_process(pid).is_ok());
        match read("environ") {
            Ok(all) => is_marked(all),
            Err(_) => read("cmdline").is_ok_and(is_marked) && is_mine(),
        }
    }

    fn left(self) -> Option<Left> {
        let pid = u32::try_from(self.pid).ok()?;
        let (_, start) = stat(pid)?;
        let name = self.name;
        Some(Left {
            pid,
            start,
            name,
            coalition: None,
        })
    }
}

/// `/proc/<pid>/stat`. A process's name in it is cut at 15 bytes, which may be inside a character.
fn stat_text(pid: impl std::fmt::Display) -> Option<String> {
    let bytes = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// Every process there is. They are listed again for those started meanwhile, once each is looked at: one that forks and
/// exits may be gone by then, and its child is in the next list, which is short.
fn processes() -> impl Iterator<Item = Process> {
    let mut listed = HashSet::new();
    let lists = (0..LISTS).map(move |_| {
        let all = std::fs::read_dir("/proc").into_iter().flatten().flatten();
        let pids = all.filter_map(|entry| entry.file_name().to_str()?.parse().ok());
        pids.filter(|pid: &i32| listed.insert(*pid)).collect()
    });
    let new = lists.take_while(|new: &Vec<i32>| !new.is_empty()).flatten();
    new.filter_map(|pid| {
        let text = stat_text(pid)?;
        // Its name may hold anything, a `)` too.
        let (name, rest) = text.rsplit_once(')')?;
        let name = name.split_once('(')?.1.to_owned();
        let mut fields = rest.split_whitespace();
        let first_ended = matches!(fields.next()?, "Z" | "X");
        let threads = || std::fs::read_dir(format!("/proc/{pid}/task")).map_or(0, Iterator::count);
        let headless = first_ended && threads() > 1;
        let mut next = || fields.next()?.parse().ok();
        Some(Process {
            pid,
            name,
            zombie: first_ended && !headless,
            headless,
            parent: next()?,
            group: next()?,
            session: next()?,
        })
    })
    // One that is being reaped is of no group, for which Linux says -1.
    .filter(|process| process.group >= 0)
}

/// Kills each of `found` with its whole process group, so that none starts another meanwhile. One in this process's own
/// session is killed alone: its group may hold this process, or one that is not its.
fn kill_all(found: impl IntoIterator<Item = Process>) {
    let mine = getsid(None).ok().map(|s| s.as_raw_nonzero().get());
    let mut groups = Vec::new();
    for process in found {
        if Some(process.session) != mine {
            groups.push(process.group);
        } else if let Some(pid) = Pid::from_raw(process.pid) {
            let _ = kill_process(pid, Signal::KILL);
        }
    }
    groups.sort_unstable();
    groups.dedup();
    for group in groups.into_iter().filter_map(Pid::from_raw) {
        let _ = kill_process_group(group, Signal::KILL);
    }
}

/// The processes in `session` that have not ended.
pub fn session_left(session: Pid) -> Vec<Pid> {
    let left = in_session(session);
    left.filter_map(|process| Pid::from_raw(process.pid))
        .collect()
}

fn in_session(session: Pid) -> impl Iterator<Item = Process> {
    processes().filter(move |p| p.session == session.as_raw_nonzero().get() && !p.zombie)
}

/// Kills what one look finds in `session`, as [`kill_session`] does, and waits for nothing: whether there was any.
pub fn kill_once(session: Pid) -> bool {
    let mut left = in_session(session).peekable();
    let is_any = left.peek().is_some();
    kill_all(left);
    is_any
}

/// Kills every process in `session`, a shell's background jobs in groups of their own included, and waits for them to
/// be gone, looking again for what started meanwhile. Only while its leader is unreaped, so its id cannot name another.
pub fn kill_session(session: Pid) {
    let until = Instant::now() + SESSION_WAIT;
    let mut pause = Duration::from_millis(1);
    while kill_once(session) && Instant::now() < until {
        std::thread::sleep(pause);
        pause = (pause * 2).min(Duration::from_millis(50));
    }
}

/// The state and start time of `pid`, from `/proc/<pid>/stat`.
fn stat(pid: u32) -> Option<(char, u64)> {
    let text = stat_text(pid)?;
    // The command name, field 2, is in parentheses and may hold anything; the fields after its last `)` start at 3.
    let rest = &text[text.rfind(')')? + 1..];
    let mut fields = rest.split_whitespace();
    let state = fields.next()?.chars().next()?;
    let start = fields.nth(18)?.parse().ok()?;
    Some((state, start))
}

/// What there is of `pid`. What tells its process from another's is when it started, in clock ticks since boot.
pub(crate) fn look(pid: u32) -> Found {
    let as_pid = || i32::try_from(pid).ok().and_then(Pid::from_raw);
    match stat(pid) {
        Some(('Z', _)) => Found::Nothing,
        Some((_, start)) => Found::Runs(start),
        // Where `/proc` hides what one may not trace (`hidepid`), it hides a daemon, which is closed so.
        None if as_pid().is_some_and(|pid| test_kill_process(pid).is_ok()) => Found::Hidden,
        None => Found::Nothing,
    }
}

/// Names this boot, and no other, or gives nothing where that is hidden, as from Android's shell user.
pub(crate) fn boot() -> io::Result<String> {
    match std::fs::read_to_string("/proc/sys/kernel/random/boot_id") {
        Ok(boot) => Ok(boot.trim().to_owned()),
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::PermissionDenied) => {
            Ok(String::new())
        }
        Err(e) => Err(e),
    }
}

/// What of `left` still runs, in this boot. What it started since is not found.
pub(crate) fn still(mut left: Vec<Left>) -> Vec<Left> {
    left.retain(|one| look(one.pid) == Found::Runs(one.start));
    left
}

/// Leaves what this daemon, whose keeper is gone, started to run on.
#[expect(clippy::unnecessary_wraps, reason = "on macOS it may fail")]
pub(crate) fn leave() -> io::Result<()> {
    Ok(())
}

/// Kills `pid`, which was just seen to be the process that started at `start`.
pub(crate) fn kill(pid: u32, _start: u64) -> io::Result<()> {
    let pid = i32::try_from(pid).ok().and_then(Pid::from_raw);
    match kill_process(pid.ok_or(ErrorKind::InvalidInput)?, Signal::KILL) {
        Ok(()) | Err(Errno::SRCH) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// Kills every process with the mark of the session of `record`, whose keeper was killed: whether there was any, and what
/// is left. One that has cleared its environment is not found. Sessions inside that one are marked too: their daemons are
/// killed, and their keepers given half the time to end the rest and remove their files.
///
/// It fails if the daemon does not end, or `/proc` does not show every process (`hidepid`), such as the keeper of a
/// session inside. Nothing is left once two looks in a row find nothing, as one that forks may have left a child the
/// first did not see.
pub(crate) fn end_marked(record: &Record) -> io::Result<Settled> {
    // The daemon itself does this when it outlives its keeper.
    let mine = record.pid == std::process::id();
    let began = Instant::now();
    let until = began + SWEEP;
    let mut ended = false;
    let mut empty = 0;
    loop {
        let marked = processes().filter(|p| !p.is_me() && p.is_of(&record.nonce));
        let marked: Vec<Process> = marked.collect();
        let runs = !mine && record.alive();
        let late = Instant::now() >= until;
        let none = marked.is_empty() && !runs;
        empty = if none { empty + 1 } else { 0 };
        // It is never this user's to hide.
        if empty == 2 && stat(1).is_none() {
            return Err(io::Error::other(
                "/proc does not show every process (hidepid, or systemd's ProtectProc), so one may be left; remove daemon.json once none is",
            ));
        }
        if empty == 2 || (late && !marked.is_empty()) {
            let left = marked.into_iter().filter_map(Process::left).collect();
            return Ok(Settled { ended, left });
        }
        if late && !none {
            let why = format!("process {} is still there", record.pid);
            return Err(io::Error::new(ErrorKind::TimedOut, why));
        }
        let keepers_too = began.elapsed() > SWEEP / 2;
        for process in marked {
            ended = true;
            if let Some(pid) = Pid::from_raw(process.pid)
                && (keepers_too || process.name != KEEPER)
            {
                let _ = kill_process(pid, Signal::KILL);
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The listener `bound` to the socket file. Where the system refuses that file but not others, as Android does to the
/// shell user, an abstract socket, whose name is written where the file would be.
fn or_abstract(paths: &Paths, bound: io::Result<UnixListener>) -> io::Result<UnixListener> {
    match bound {
        Err(e) if e.raw_os_error() == Some(Errno::ACCESS.raw_os_error()) => {}
        bound => return bound,
    }
    // Shared storage refuses the file too, and there others could change what the session keeps.
    let dir = paths.socket.with_file_name("");
    let of = dir.metadata()?;
    if of.uid() != geteuid().as_raw() || of.mode() & 0o022 != 0 {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            format!("others can write to {}; use another --dir", dir.display()),
        ));
    }
    let name = format!("harness-{}", nonce());
    let listener = UnixListener::bind_addr(&SocketAddr::from_abstract_name(&name)?)?;
    OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&paths.socket)?
        .write_all(name.as_bytes())?;
    Ok(listener)
}

/// Listens on the session's socket, whose file is not there.
pub(crate) fn listen(paths: &Paths) -> io::Result<UnixListener> {
    or_abstract(paths, UnixListener::bind(&paths.socket))
}

/// Whether to serve the client at the other end of `stream`. Any user can connect to an abstract socket, so there only
/// this user's; a file's mode guards the other.
pub(crate) fn serves(stream: &UnixStream) -> bool {
    serves_to(stream, geteuid())
}

fn serves_to(stream: &UnixStream, owner: Uid) -> bool {
    let has_file = stream
        .local_addr()
        .is_ok_and(|address| address.as_pathname().is_some());
    has_file || is(stream, owner)
}

/// Waits for `most` at most until `stream` can be read, which is so too once its other end has gone. It gives false if
/// before that nobody has this process's standard output open to read any more: one that only reads late has.
pub(crate) fn answered(stream: &UnixStream, most: Duration) -> io::Result<bool> {
    let until = Instant::now() + most;
    let output = io::stdout();
    loop {
        // Asked nothing of a descriptor, the kernel still tells that its other end has gone.
        let mut fds = [
            PollFd::new(stream, PollFlags::IN),
            PollFd::new(&output, PollFlags::empty()),
        ];
        let left = until.saturating_duration_since(Instant::now());
        match poll(
            &mut fds,
            Some(&Timespec::try_from(left).unwrap_or_default()),
        ) {
            Ok(0) => return Err(ErrorKind::TimedOut.into()),
            Ok(_) => return Ok(!fds[0].revents().is_empty()),
            Err(Errno::INTR) => {}
            Err(e) => return Err(e.into()),
        }
    }
}

/// Connects to the daemon's socket.
pub(crate) fn dial(paths: &Paths) -> io::Result<UnixStream> {
    dial_to(paths, geteuid())
}

/// Connects to the daemon's socket. One with an abstract name is the daemon's only if `owner` listens on it: once the
/// daemon has gone, anyone can take the name.
fn dial_to(paths: &Paths, owner: Uid) -> io::Result<UnixStream> {
    let refused = match UnixStream::connect(&paths.socket) {
        Err(e) if e.kind() == ErrorKind::ConnectionRefused => e,
        dialled => return dialled,
    };
    // Only what is no socket can be read.
    let Ok(address) = std::fs::read(&paths.socket).and_then(SocketAddr::from_abstract_name) else {
        return Err(refused);
    };
    let stream = UnixStream::connect_addr(&address)?;
    if is(&stream, owner) {
        Ok(stream)
    } else if serving(paths) {
        Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "it is another user's",
        ))
    } else {
        Err(refused)
    }
}

/// Whether `user` is at the other end of `stream`.
fn is(stream: &UnixStream, user: Uid) -> bool {
    socket_peercred(stream).is_ok_and(|peer| peer.uid == user)
}

#[cfg(test)]
mod tests {
    use std::fs::Permissions;
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;
    use crate::daemon::hold;

    #[test]
    fn without_a_socket_file_only_its_own_user_reaches_a_daemon() {
        let (me, other) = (geteuid(), Uid::from_raw(geteuid().as_raw() ^ 1));
        let denied = || Err(Errno::ACCESS.into());
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        let listener = or_abstract(&paths, denied()).unwrap();
        let mode = paths.socket.metadata().unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let kind = |owner| dial_to(&paths, owner).unwrap_err().kind();
        let held = hold(&paths).unwrap();
        assert_eq!(kind(other), ErrorKind::PermissionDenied);
        drop(held);
        // The daemon has gone and another user has its name: as if none answered.
        assert_eq!(kind(other), ErrorKind::ConnectionRefused);
        let served = |listener: &UnixListener, owner| {
            let _client = dial(&paths).unwrap();
            serves_to(&listener.accept().unwrap().0, owner)
        };
        assert!(served(&listener, me) && !served(&listener, other));
        drop(listener);
        assert_eq!(kind(me), ErrorKind::ConnectionRefused);

        // A file's mode guards it instead, so who else gets through, such as root, is served.
        std::fs::remove_file(&paths.socket).unwrap();
        assert!(served(&listen(&paths).unwrap(), other));
    }

    #[test]
    fn only_a_refused_file_in_a_private_directory_gives_an_abstract_socket() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        or_abstract(&paths, Err(Errno::PERM.into())).unwrap_err();
        std::fs::set_permissions(dir.path(), Permissions::from_mode(0o770)).unwrap();
        let e = or_abstract(&paths, Err(Errno::ACCESS.into())).unwrap_err();
        assert!(e.to_string().contains("others can write"), "{e}");
        assert!(!paths.socket.exists());
    }
}
