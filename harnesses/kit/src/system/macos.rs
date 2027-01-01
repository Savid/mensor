//! macOS: the daemon is a launchd job of its own, as macOS lets no parent keep hold of what a child's children start.
//! Everything a job starts is in its *coalition*, which only root can leave, so its keeper, outside, finds and ends it
//! all: see `coalition`. The job is of the user's login at the screen, and there is no daemon without one.
//!
//! launchd starts the daemon with nothing of its client's, and what is in a process's arguments and environment as it
//! starts, any process of the user can read. So the keeper and the daemon are each started with neither, and are handed
//! both: the keeper by its client on standard input, the daemon by its keeper over a socket in the job's folder. The
//! daemon says there that it is ready, and with what status it ends.

use std::ffi::OsString;
use std::fs::File;
use std::io::{self, BufRead as _, BufReader, ErrorKind, IoSlice, IoSliceMut, Write as _};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd as _, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use coalition::{Job, Orphan};
use nix::sys::event::{EvFlags, EventFilter, FilterFlag, KEvent, Kqueue};
use nix::sys::socket::{getsockopt, sockopt::LocalPeerPid};
use rustix::cmsg_space;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::Mode;
use rustix::net::{
    RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags, recvmsg, sendmsg,
};
use rustix::process::{Pid, Resource, Rlimit, getrlimit, getsid, setrlimit, umask};
use serde::{Deserialize, Serialize};

use super::Found;
use crate::cli::Args;
use crate::daemon::{Paths, log};
use crate::session::{Left, Record, SESSION_WAIT, Settled};

/// What the kit's jobs are labelled with. Short, as the path of the socket in a job's folder has to fit.
const LABEL: &str = "harness";
/// The command that takes the rest from whoever started it: from standard input, or from a job's folder.
const HANDED: &str = "handed";
/// What comes before it, and the session's directory: elsewhere the word is a request's.
const DIR: &str = "--dir";
/// The socket in a job's folder.
const SOCKET: &str = "s";
/// How long a job may take to come for what it is handed.
const COMING: Duration = Duration::from_secs(5);

/// What may keep a daemon from starting, for whoever waits.
pub(crate) const MAY_ASK: &str = "; if macOS asks at its screen whether this program may use something, answer that and try again";

/// What a process of the harness's is handed as it starts.
#[derive(Serialize, Deserialize)]
struct Handed {
    args: Vec<String>,
    environment: Vec<(OsString, OsString)>,
    directory: PathBuf,
    umask: u16,
    /// The soft and hard limits of each of [`LIMITS`].
    limits: Vec<(Option<u64>, Option<u64>)>,
    /// The pid of whoever hands it over.
    from: u32,
}

/// The limits a process has from whoever starts it, which for a job is launchd.
const LIMITS: [Resource; 9] = [
    Resource::As,
    Resource::Core,
    Resource::Cpu,
    Resource::Data,
    Resource::Fsize,
    Resource::Memlock,
    Resource::Nofile,
    Resource::Nproc,
    Resource::Stack,
];

impl Handed {
    /// This process's own environment, working directory, umask and limits, for `command` in the session of `args`.
    fn new(args: &Args, command: &str) -> io::Result<Handed> {
        let mut all = shown(args)?;
        if let Some(policy) = &args.policy {
            all.extend(["--policy".to_owned(), policy.to_string()]);
        }
        all.push(command.to_owned());
        // It can only be read by setting it. Nothing makes a file meanwhile: this is before the process has threads.
        let mask = umask(Mode::empty());
        umask(mask);
        Ok(Handed {
            args: all,
            environment: std::env::vars_os().collect(),
            directory: std::env::current_dir()?,
            umask: mask.bits(),
            limits: LIMITS.map(getrlimit).map(|l| (l.current, l.maximum)).into(),
            from: std::process::id(),
        })
    }

    fn write(&self, to: &mut impl io::Write) -> io::Result<()> {
        serde_json::to_writer(&mut *to, self)?;
        to.write_all(b"\n")
    }
}

/// The arguments that others may read, which say whose process it is.
fn shown(args: &Args) -> io::Result<Vec<String>> {
    // The daemon outlives this client's working directory, so it gets the session's real path.
    let dir = args.dir.canonicalize()?.into_os_string().into_string();
    let dir = dir.map_err(|_| io::Error::other("the session directory's path is not UTF-8"))?;
    Ok(vec![DIR.to_owned(), dir])
}

/// The daemon's end of the socket to its keeper, and what it was handed there.
struct Keeper {
    socket: UnixStream,
    /// The job's folder, whose name ends in the session's nonce.
    folder: PathBuf,
    pid: u32,
}

static KEEPER: OnceLock<Keeper> = OnceLock::new();
/// The daemon's own job, once its keeper has gone.
static ORPHAN: OnceLock<Orphan> = OnceLock::new();

/// Does what a harness's process does before anything else, and gives its arguments: those it is handed, if that is what
/// it is started for, with the environment, working directory, umask and limits.
pub(crate) fn enter(args: Vec<String>) -> io::Result<Vec<String>> {
    let handed: Handed = match args.as_slice() {
        [dir, _, command] if dir == DIR && command == HANDED => {
            serde_json::from_reader(io::stdin().lock())?
        }
        [dir, _, command, folder] if dir == DIR && command == HANDED => take(Path::new(folder))?,
        _ => return Ok(args),
    };
    coalition::set_environment(handed.environment)?;
    umask(Mode::from_bits_truncate(handed.umask));
    for (of, (current, maximum)) in LIMITS.into_iter().zip(handed.limits) {
        // One above launchd's own hard limit stays at that.
        let _ = setrlimit(of, Rlimit { current, maximum });
    }
    std::env::set_current_dir(&handed.directory)
        .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", handed.directory.display())))?;
    Ok(handed.args)
}

/// Takes what the keeper hands its daemon, and standard output and error with it.
fn take(folder: &Path) -> io::Result<Handed> {
    let socket = UnixStream::connect(folder.join(SOCKET))?;
    let mut space = [MaybeUninit::uninit(); cmsg_space!(ScmRights(1))];
    let mut ancillary = RecvAncillaryBuffer::new(&mut space);
    let mut byte = [0];
    let mut into = [IoSliceMut::new(&mut byte)];
    recvmsg(&socket, &mut into, &mut ancillary, RecvFlags::empty())?;
    let errors = ancillary.drain().find_map(|message| match message {
        RecvAncillaryMessage::ScmRights(mut fds) => fds.next(),
        _ => None,
    });
    rustix::stdio::dup2_stderr(errors.ok_or(ErrorKind::UnexpectedEof)?)?;
    rustix::stdio::dup2_stdout(&socket)?;
    let mut line = String::new();
    BufReader::new(&socket).read_line(&mut line)?;
    let handed: Handed = serde_json::from_str(&line)?;
    let _ = KEEPER.set(Keeper {
        socket,
        folder: folder.to_owned(),
        pid: handed.from,
    });
    Ok(handed)
}

/// Starts the keeper of a daemon for `args`, with this process's environment.
pub(crate) fn spawn_keeper(args: &Args, stdout: Stdio, stderr: Stdio) -> io::Result<Child> {
    let mut child = Command::new(std::env::current_exe()?)
        .args(shown(args)?)
        .arg(HANDED)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(stdout)
        .stderr(stderr)
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        // One that has already ended says itself why.
        let _ = Handed::new(args, "serve")?.write(&mut stdin);
    }
    Ok(child)
}

/// The daemon, as its keeper has it.
pub(crate) struct Daemon {
    job: Job,
    socket: BufReader<UnixStream>,
}

impl Daemon {
    /// Starts the daemon for `args`, with this process's environment, output and errors.
    pub(crate) fn start(args: &Args) -> io::Result<Daemon> {
        let jobs = coalition::jobs()?;
        let exe = std::env::current_exe()?.into_os_string().into_string();
        let exe = exe.map_err(|_| io::Error::other("this program's path is not UTF-8"))?;
        let shown = shown(args)?;
        let mut listener = None;
        let job = Job::start(&jobs, LABEL, |folder| {
            listener = Some(UnixListener::bind(folder.join(SOCKET))?);
            let folder = folder.to_string_lossy().into_owned();
            Ok([vec![exe], shown, vec![HANDED.to_owned(), folder]].concat())
        })?;
        let listener = listener.ok_or(ErrorKind::NotConnected)?;
        let until = Instant::now() + COMING;
        // Whoever else connects gets nothing.
        let mut socket = loop {
            let left = until.saturating_duration_since(Instant::now());
            if !ready(&[listener.as_fd()], Some(left))? {
                return Err(io::Error::other(format!(
                    "the job did not come for its orders{MAY_ASK}"
                )));
            }
            let (socket, _) = listener.accept()?;
            let peer = getsockopt(&socket, LocalPeerPid).map_err(io::Error::from);
            if let Ok(Some(peer)) = peer.and_then(coalition::look)
                && peer.coalition() == job.coalition()
            {
                break socket;
            }
        };
        let errors = io::stderr();
        let errors = [errors.as_fd()];
        let mut space = [MaybeUninit::uninit(); cmsg_space!(ScmRights(1))];
        let mut ancillary = SendAncillaryBuffer::new(&mut space);
        ancillary.push(SendAncillaryMessage::ScmRights(&errors));
        let flags = SendFlags::empty();
        sendmsg(&socket, &[IoSlice::new(&[0])], &mut ancillary, flags)?;
        Handed::new(args, "daemon")?.write(&mut socket)?;
        // Beside the daemon, so that a start does not wait for it.
        std::thread::spawn(move || {
            if let Err(e) = coalition::clear(&jobs, LABEL) {
                log(format_args!(
                    "what another session left when its keeper was killed may still run: {e}"
                ));
            }
        });
        Ok(Daemon {
            job,
            socket: BufReader::new(socket),
        })
    }

    /// Passes on what it says to the client, until it has ended: its exit status, 1 if a signal ended it.
    pub(crate) fn wait(&mut self) -> io::Result<i32> {
        let mut code = 1;
        let mut line = Vec::new();
        while self.socket.read_until(b'\n', &mut line)? > 0 {
            let said = line.strip_prefix(EXIT).and_then(|c| str::from_utf8(c).ok());
            if let Some(told) = said.and_then(|c| c.trim_end().parse().ok()) {
                code = told;
            } else {
                // The client may wait no more.
                let mut client = io::stdout();
                let _ = client.write_all(&line).and_then(|()| client.flush());
            }
            line.clear();
        }
        Ok(code)
    }

    /// Leaves what it started to run on.
    pub(crate) fn leave(&mut self) -> io::Result<()> {
        self.job.leave()
    }

    /// Kills everything it started, once `last_act` has passed or none is left: those that do not die. Its job is there
    /// until this is dropped, so a session outside this one gives its keeper time until then.
    ///
    /// It fails if it cannot be told what is left.
    pub(crate) fn end(&mut self, last_act: Duration) -> io::Result<Vec<Left>> {
        let coalition = self.job.coalition();
        let until = Instant::now() + last_act;
        let is_empty = || coalition::processes(Some(coalition)).is_ok_and(|all| all.is_empty());
        while Instant::now() < until && !is_empty() {
            std::thread::sleep(Duration::from_millis(10));
        }
        left_by(self.job.end().map(|()| true)).map(|settled| settled.left)
    }
}

/// What an end of a job came to, which gives whether there was one: what is left, by name, or why that cannot be told.
fn left_by(ended: io::Result<bool>) -> io::Result<Settled> {
    let error = match ended {
        Ok(ended) => {
            return Ok(Settled {
                ended,
                left: Vec::new(),
            });
        }
        Err(error) => error,
    };
    let left: Vec<Left> = coalition::left(&error).iter().map(left_of).collect();
    if left.is_empty() {
        return Err(error);
    }
    Ok(Settled { ended: true, left })
}

/// What the daemon says before its exit status.
const EXIT: &[u8] = b"exit ";

fn left_of(process: &coalition::Process) -> Left {
    Left {
        pid: process.pid().unsigned_abs(),
        start: process.version().into(),
        name: process.name(),
        coalition: Some(process.coalition()),
    }
}

/// Names this boot, and no other.
pub(crate) fn boot() -> io::Result<String> {
    coalition::boot()
}

/// What of `left`, or of what it has started since, still runs, in this boot: all that is in the same coalitions. If
/// that cannot be told, all of it.
pub(crate) fn still(left: Vec<Left>) -> Vec<Left> {
    let marked = |id| left.iter().any(|one| one.coalition == Some(id));
    match coalition::processes(None) {
        Ok(all) if !left.is_empty() => (all.iter())
            .filter(|process| marked(process.coalition()))
            .map(left_of)
            .collect(),
        _ => left,
    }
}

/// Leaves what this daemon, whose keeper is gone, started to run on.
pub(crate) fn leave() -> io::Result<()> {
    ORPHAN.get().map_or(Ok(()), Orphan::leave)
}

/// Makes this process the daemon, which it is already: it leads a process group of its own, in launchd's session, which
/// has no terminal.
pub(crate) fn become_daemon() {}

/// The nonce of this daemon's session, and its keeper's pid. The nonce is the job's.
pub(crate) fn mine() -> (String, u32) {
    let nonce = |keeper: &Keeper| {
        let name = keeper.folder.file_name()?.to_str()?;
        Some(name.rsplit_once('.')?.1.to_owned())
    };
    let keeper = KEEPER.get();
    (
        keeper.and_then(nonce).unwrap_or_else(crate::session::nonce),
        keeper.map_or(0, |keeper| keeper.pid),
    )
}

/// Tells the keeper how the daemon ends.
pub(crate) fn ending(code: i32) {
    if let Some(keeper) = KEEPER.get() {
        let _ = (&keeper.socket).write_all(&[EXIT, format!("{code}\n").as_bytes()].concat());
    }
}

/// Where the folder that is open as `folder` is by now.
pub(crate) fn path_of(folder: &File) -> io::Result<PathBuf> {
    let path = rustix::fs::getpath(folder)?;
    let path = path.into_string().map_err(io::Error::other)?;
    Ok(PathBuf::from(path))
}

/// Whether one of `fds` is ready to be read within `most`, or ever.
fn ready(fds: &[std::os::fd::BorrowedFd<'_>], most: Option<Duration>) -> io::Result<bool> {
    let most = most.and_then(|most| Timespec::try_from(most).ok());
    let mut fds: Vec<_> = (fds.iter().map(|fd| PollFd::new(fd, PollFlags::IN))).collect();
    Ok(poll(&mut fds, most.as_ref())? > 0)
}

/// Changes what `queue` tells of `ident`, and with what.
fn change(
    queue: &Kqueue,
    ident: usize,
    filter: EventFilter,
    flags: EvFlags,
    of: FilterFlag,
    with: isize,
) -> io::Result<()> {
    let change = KEvent::new(ident, filter, flags, of, 0, with);
    queue.kevent(&[change], &mut [], None)?;
    Ok(())
}

fn number(fd: &impl std::os::fd::AsRawFd) -> usize {
    usize::try_from(fd.as_raw_fd()).unwrap_or(usize::MAX)
}

const NOW: nix::libc::timespec = nix::libc::timespec {
    tv_sec: 0,
    tv_nsec: 0,
};

/// Takes the next event of `queue`, waiting for `most` at most, or for as long as it takes.
fn next(queue: &Kqueue, most: Option<nix::libc::timespec>) -> io::Result<Option<KEvent>> {
    let (user, none) = (EventFilter::EVFILT_USER, FilterFlag::empty());
    let mut events = [KEvent::new(0, user, EvFlags::empty(), none, 0, 0)];
    let found = queue.kevent(&[], &mut events, most)?;
    Ok((found > 0).then_some(events[0]))
}

/// What a daemon outlives by no more than it takes to end.
pub(crate) struct Watch {
    queue: Kqueue,
    _folder: File,
}

impl Watch {
    /// Watches the session directory `dir` and this daemon's keeper.
    pub(crate) fn new(dir: &Path) -> io::Result<Watch> {
        let folder = File::open(dir)?;
        let queue = Kqueue::new()?;
        // A write to a folder is a change of what is in it.
        change(
            &queue,
            number(&folder),
            EventFilter::EVFILT_VNODE,
            EvFlags::EV_ADD | EvFlags::EV_CLEAR,
            FilterFlag::NOTE_DELETE | FilterFlag::NOTE_WRITE,
            0,
        )?;
        Ok(Watch {
            queue,
            _folder: folder,
        })
    }

    /// Blocks until something in the directory, or the directory, is changed, or the keeper has gone: whether that has.
    pub(crate) fn wait(&mut self) -> io::Result<bool> {
        let queue = self.queue.as_fd();
        let mut fds = vec![PollFd::new(&queue, PollFlags::IN)];
        // The keeper says nothing more, so there is only its end to read.
        let keeper = KEEPER.get().map(|keeper| &keeper.socket);
        fds.extend(keeper.map(|socket| PollFd::new(socket, PollFlags::IN)));
        let _ = poll(&mut fds, None);
        if fds.get(1).is_some_and(|fd| !fd.revents().is_empty()) {
            // At once, so that no other session's keeper ends this daemon while it takes its leave.
            if let Some(Ok(orphan)) = KEEPER.get().map(|k| Orphan::adopt(&k.folder)) {
                let _ = ORPHAN.set(orphan);
            }
            return Ok(true);
        }
        next(&self.queue, Some(NOW))?;
        Ok(false)
    }
}

/// What the daemon waits on for whoever asked. It serves one request at a time, so there is one.
pub(crate) struct Callers {
    /// Readable once the caller of the request being served has gone.
    pub(crate) gone: Arc<Kqueue>,
    /// Readable then too, and once a `stop` waits.
    pub(crate) over: Arc<Kqueue>,
    /// Where the kernel tells of that caller. It tells of more than that it has gone, such as that it reads, so a
    /// thread waits here for that alone.
    told: Arc<Kqueue>,
    /// The number of the request being served, if one is: what is told late says nothing of the next.
    serving: Arc<Mutex<Option<isize>>>,
}

/// What `gone` and `over` tell of, and what only `over` does.
const GONE: usize = 0;
const STOPPING: usize = 1;

impl Callers {
    pub(crate) fn new() -> io::Result<Callers> {
        let queue = || io::Result::Ok(Arc::new(Kqueue::new()?));
        let callers = Callers {
            gone: queue()?,
            over: queue()?,
            told: queue()?,
            serving: Arc::default(),
        };
        for (queue, event) in [
            (&callers.gone, GONE),
            (&callers.over, GONE),
            (&callers.over, STOPPING),
        ] {
            own(queue, event, EvFlags::EV_ADD, FilterFlag::empty())?;
        }
        let tell = [callers.gone.clone(), callers.over.clone()];
        let (told, serving) = (callers.told.clone(), callers.serving.clone());
        std::thread::Builder::new().spawn(move || {
            loop {
                if let Ok(Some(event)) = next(&told, None)
                    && event.flags().contains(EvFlags::EV_EOF)
                {
                    let serving = serving.lock().unwrap_or_else(PoisonError::into_inner);
                    if *serving == Some(event.udata()) {
                        let _ = trigger(&tell, GONE);
                    }
                }
            }
        })?;
        Ok(callers)
    }

    /// Watches the caller at the other end of `stream`. One that only writes no more has not gone.
    pub(crate) fn watch(&self, stream: &UnixStream) -> io::Result<()> {
        static REQUESTS: AtomicIsize = AtomicIsize::new(0);
        let request = REQUESTS.fetch_add(1, Ordering::Relaxed);
        *self.serving() = Some(request);
        // It can be written to, which is told at once, and with it whether it has gone already.
        writable(&self.gone, stream, EvFlags::EV_ADD | EvFlags::EV_ONESHOT, 0)?;
        if next(&self.gone, Some(NOW))?.is_some_and(|event| event.flags().contains(EvFlags::EV_EOF))
        {
            return trigger(&[&self.gone, &self.over], GONE);
        }
        writable(
            &self.told,
            stream,
            EvFlags::EV_ADD | EvFlags::EV_CLEAR,
            request,
        )
    }

    pub(crate) fn unwatch(&self, stream: &UnixStream) -> io::Result<()> {
        *self.serving() = None;
        // One that had gone already is not watched.
        let _ = writable(&self.told, stream, EvFlags::EV_DELETE, 0);
        for queue in [&self.gone, &self.over] {
            own(queue, GONE, EvFlags::EV_DELETE, FilterFlag::empty())?;
            own(queue, GONE, EvFlags::EV_ADD, FilterFlag::empty())?;
        }
        Ok(())
    }

    /// Says from now on that a `stop` waits.
    pub(crate) fn stopping(&self) -> io::Result<()> {
        trigger(&[&self.over], STOPPING)
    }

    fn serving(&self) -> MutexGuard<'_, Option<isize>> {
        self.serving.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Changes one of a queue's events that this process triggers itself.
fn own(queue: &Kqueue, event: usize, flags: EvFlags, of: FilterFlag) -> io::Result<()> {
    change(queue, event, EventFilter::EVFILT_USER, flags, of, 0)
}

fn trigger(queues: &[impl AsRef<Kqueue>], event: usize) -> io::Result<()> {
    queues.iter().try_for_each(|queue| {
        let flags = EvFlags::empty();
        own(queue.as_ref(), event, flags, FilterFlag::NOTE_TRIGGER)
    })
}

/// Changes whether `queue` tells, with `request`, that `stream` can be written to or its other end has gone.
fn writable(
    queue: &Kqueue,
    stream: &impl std::os::fd::AsRawFd,
    flags: EvFlags,
    request: isize,
) -> io::Result<()> {
    let (write, none) = (EventFilter::EVFILT_WRITE, FilterFlag::empty());
    change(queue, number(stream), write, flags, none, request)
}

/// A descriptor that is readable once this process's child `pid` has exited.
pub fn exit_of(pid: Pid) -> Option<OwnedFd> {
    let queue = Kqueue::new().ok()?;
    let watched = change(
        &queue,
        usize::try_from(pid.as_raw_nonzero().get()).ok()?,
        EventFilter::EVFILT_PROC,
        EvFlags::EV_ADD,
        FilterFlag::NOTE_EXIT,
        0,
    );
    match watched {
        Ok(()) => Some(queue.into()),
        // It has exited: a pipe that nobody has open to write is as readable.
        Err(_) => std::io::pipe().ok().map(|(closed, _)| closed.into()),
    }
}

/// What there is of `pid`. What tells its process from another's is the pid's version.
pub(crate) fn look(pid: u32) -> Found {
    match i32::try_from(pid).map(coalition::look) {
        Ok(Ok(Some(process))) => Found::Runs(process.version().into()),
        Ok(Err(_)) => Found::Hidden,
        _ => Found::Nothing,
    }
}

/// Kills `pid`, if it is still the process with the version `start`: the kernel compares them.
pub(crate) fn kill(pid: u32, start: u64) -> io::Result<()> {
    let process = i32::try_from(pid).map(coalition::look);
    if let Some(process) = process.map_err(io::Error::other)??
        && u64::from(process.version()) == start
    {
        process.kill()?;
    }
    Ok(())
}

/// Kills every process in `session`, a shell's background jobs in groups of their own included, and waits for them to
/// be gone, looking again for what started meanwhile. Only while its leader is unreaped, so its id cannot name another.
pub fn kill_session(session: Pid) {
    let until = Instant::now() + SESSION_WAIT;
    while Instant::now() < until {
        // One look that fails says nothing of what is left.
        if let Ok(mut left) = coalition::processes(None) {
            left.retain(|p| Pid::from_raw(p.pid()).is_some_and(|p| getsid(Some(p)) == Ok(session)));
            if left.is_empty() {
                return;
            }
            for process in left {
                let _ = process.kill();
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Ends everything left of the session of `record`, whose keeper was killed: whether there was anything, and what is
/// left.
///
/// It fails if that cannot be told.
pub(crate) fn end_marked(record: &Record) -> io::Result<Settled> {
    left_by(if record.pid == std::process::id() {
        let orphan = ORPHAN.get().ok_or_else(|| {
            io::Error::other("another process ends the job this daemon is, or its keeper is there")
        });
        orphan.and_then(|orphan| orphan.end_others().map(|()| true))
    } else {
        coalition::clear_job(&coalition::jobs()?, &format!("{LABEL}.{}", record.nonce))
    })
}

/// Listens on the session's socket, whose file is not there.
pub(crate) fn listen(paths: &Paths) -> io::Result<UnixListener> {
    UnixListener::bind(&paths.socket)
}

/// Whether to serve the client at the other end of `stream`: the socket file's mode has said so.
pub(crate) fn serves(_: &UnixStream) -> bool {
    true
}

/// Waits for `most` at most until `stream` can be read, which is so too once its other end has gone. It gives false if
/// before that nobody has this process's standard output open to read any more: one that only reads late has.
///
/// `poll` tells of a pipe's reader only to whoever asks whether it can be written to, which it nearly always can. So
/// kqueue is asked that, and tells it once until something is read.
pub(crate) fn answered(stream: &UnixStream, most: Duration) -> io::Result<bool> {
    const OUTPUT: isize = 0;
    const REPLY: isize = 1;
    let until = Instant::now() + most;
    let queue = Kqueue::new()?;
    // What cannot be watched, such as `/dev/null`, has no other end.
    let _ = writable(
        &queue,
        &io::stdout(),
        EvFlags::EV_ADD | EvFlags::EV_CLEAR,
        OUTPUT,
    );
    let (read, none) = (EventFilter::EVFILT_READ, FilterFlag::empty());
    change(&queue, number(stream), read, EvFlags::EV_ADD, none, REPLY)?;
    loop {
        let left = until.saturating_duration_since(Instant::now());
        let left = nix::libc::timespec {
            tv_sec: left.as_secs().try_into().unwrap_or(nix::libc::time_t::MAX),
            tv_nsec: left.subsec_nanos().into(),
        };
        match next(&queue, Some(left)) {
            Ok(None) => return Err(ErrorKind::TimedOut.into()),
            Ok(Some(event)) if event.udata() == REPLY => return Ok(true),
            Ok(Some(event)) if event.flags().contains(EvFlags::EV_EOF) => return Ok(false),
            Ok(Some(_)) => {}
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

/// Connects to the daemon's socket.
pub(crate) fn dial(paths: &Paths) -> io::Result<UnixStream> {
    UnixStream::connect(&paths.socket)
}
