//! The daemon: one thread that answers one JSON request line with one JSON reply line per connection, in order. It
//! holds the harness and all its memory, has no timers, and writes only its log, which is standard error, on errors.
//! Another thread blocks in `accept` on `<dir>/sock` and queues the requests, so that a `stop` is known of during an
//! action (see `caller`), and a third until the session directory is removed, and ends the daemon.

use std::cell::Cell;
use std::fs::{File, OpenOptions, Permissions};
use std::io::{ErrorKind, Read, Write};
use std::net::Shutdown;
use std::os::fd::OwnedFd;
use std::os::linux::net::SocketAddrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{SocketAddr, UnixListener, UnixStream};
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, poll};
use rustix::fs::inotify;
use rustix::net::sockopt::socket_peercred;
use rustix::process::{PidfdFlags, geteuid, getppid, pidfd_open, set_parent_process_death_signal};
use serde_json::{Map, Value};

use crate::session::{Record, STOP_TIMEOUT_MS, nonce};
use crate::spec::Spec;
use crate::{Args, Harness, Reply, caller, policy, specs};

/// Longest request line accepted, in bytes.
pub const REQUEST_MAX: usize = 65536;
/// Longest the daemon waits on one client to send its whole request, and again to take its whole reply.
const CLIENT_TIMEOUT: Duration = Duration::from_secs(2);

/// Most requests read ahead of their turn. A `stop` behind more is not known of during an action.
const QUEUE: usize = 64;

/// The paths of the socket, its lock, the start lock, the daemon's record and the log in a session directory.
pub struct Paths {
    /// The daemon's Unix socket, or a file that holds its abstract name; see `bind`.
    pub socket: PathBuf,
    /// The lock held by the keeper of the daemon that owns the socket, until all the daemon started has ended.
    pub socket_lock: PathBuf,
    /// The lock a client holds while it starts a daemon.
    pub lock: PathBuf,
    /// The daemon's record, `daemon.json`.
    pub record: PathBuf,
    /// The daemon's log.
    pub log: PathBuf,
}

impl Paths {
    /// The paths in session directory `dir`.
    pub fn new(dir: &Path) -> Paths {
        Paths {
            socket: dir.join("sock"),
            socket_lock: dir.join("sock.lock"),
            lock: dir.join("lock"),
            record: dir.join("daemon.json"),
            log: dir.join("log"),
        }
    }
}

/// What the daemon checks each request against: the commands, and the policy it started with.
pub struct Rules {
    /// The harness's commands, `stop` included.
    pub specs: Vec<Spec>,
    /// The startup policy's fields.
    pub policy_spec: Spec,
    /// The policy as given, which a request's `policy` must equal.
    pub policy: Value,
    /// The policy as checked.
    pub policy_args: Args,
}

impl Rules {
    /// The rules for harness `H` under `policy`, which must pass its policy spec.
    pub fn new<H: Harness>(policy: Value) -> Result<Rules, String> {
        let policy_spec = H::policy_spec();
        let policy_args = policy::check(&policy_spec, &policy)?;
        Ok(Rules {
            specs: specs::<H>(),
            policy_spec,
            policy,
            policy_args,
        })
    }
}

/// Serves `H` in the session directory `dir`, whose socket's lock its keeper holds, with the startup `policy`, until a
/// `stop`. Writes `ready` and a newline to `ready` once listening.
pub fn serve<H: Harness>(dir: &Path, policy: Value, ready: &mut dyn Write) -> std::io::Result<()> {
    let rules = Rules::new::<H>(policy).map_err(std::io::Error::other)?;
    let paths = Paths::new(dir);
    let listener = bind(&paths)?;
    caller::open()?;
    let record = Record::mine()?;
    record.write(&paths).map_err(|e| {
        std::io::Error::new(
            e.kind(),
            format!("cannot write {}: {e}", paths.record.display()),
        )
    })?;
    match end_with(dir, &paths, &listener, record) {
        Err(e) if e.kind() != ErrorKind::NotFound => log(format_args!(
            "cannot watch {}, so the daemon would outlive it: {e}",
            dir.display()
        )),
        watched => watched?,
    }
    let mut harness = H::open(dir, &rules.policy_args).map_err(std::io::Error::other)?;
    ready.write_all(b"ready\n").and_then(|()| ready.flush())?;
    let (queue, asked) = sync_channel(QUEUE);
    std::thread::Builder::new().spawn(move || accept(&listener, &rules, &queue))?;
    let mut out = Vec::with_capacity(64 * 1024);
    while let Ok(asked) = asked.recv() {
        if answer(asked, &mut harness, &mut out) {
            return Ok(());
        }
    }
    // The socket was shut: see `end_with`.
    let _ = guarded(|| harness.stop());
    Ok(())
}

/// Ends the daemon once its session directory is removed, as no `stop` finds it any more, or its keeper is killed, as
/// nothing would end what it starts, from a thread that blocks until then. No request is taken from then on, so the
/// session ends as on `stop`, unless a request holds it for longer than `stop` would wait: then the daemon is killed as
/// `stop` kills it.
fn end_with(
    dir: &Path,
    paths: &Paths,
    listener: &UnixListener,
    record: Record,
) -> std::io::Result<()> {
    let watch = inotify::init(inotify::CreateFlags::CLOEXEC)?;
    // A directory something still works in is deleted only once that ends, so its files are watched too.
    inotify::add_watch(
        &watch,
        dir,
        inotify::WatchFlags::DELETE | inotify::WatchFlags::DELETE_SELF,
    )?;
    let mut watch = File::from(watch);
    // Shutting a listening socket ends its `accept`; std shuts down only a stream.
    let listener = UnixStream::from(OwnedFd::from(listener.try_clone()?));
    let held = paths.socket_lock.clone();
    let file = |path: &Path| {
        let found = path.symlink_metadata().ok()?;
        Some((found.dev(), found.ino()))
    };
    let mine = file(&held);
    let keeper = getppid()
        .ok_or(rustix::io::Errno::SRCH)
        .and_then(|keeper| pidfd_open(keeper, PidfdFlags::empty()));
    // Before Linux 5.3 there is no such descriptor, and the daemon is killed with its keeper.
    if keeper.is_ok() {
        set_parent_process_death_signal(None)?;
    }
    // One that had gone before had let go of the lock.
    if !serving(paths) {
        return Err(ErrorKind::NotFound.into());
    }
    std::thread::Builder::new().spawn(move || {
        let mut events = [0u8; 4096];
        // The lock its keeper holds is removed by nobody else while it runs. Another at its path is another daemon's,
        // in a directory made since.
        let mut keeper_gone = false;
        while mine.is_some() && file(&held) == mine {
            let mut fds = vec![PollFd::new(&watch, PollFlags::IN)];
            fds.extend(keeper.iter().map(|fd| PollFd::new(fd, PollFlags::IN)));
            let _ = poll(&mut fds, None);
            keeper_gone = fds.get(1).is_some_and(|fd| !fd.revents().is_empty());
            if keeper_gone {
                break;
            }
            if fds[0].revents().is_empty() {
                continue;
            }
            match watch.read(&mut events) {
                Err(e) if e.kind() != ErrorKind::Interrupted => {
                    return log(format_args!("cannot watch the session directory: {e}"));
                }
                _ => {}
            }
        }
        let _ = listener.shutdown(Shutdown::Both);
        caller::stopping(&listener);
        std::thread::sleep(Duration::from_millis(STOP_TIMEOUT_MS));
        if keeper_gone {
            record.end_marked();
        }
        if let Err(why) = record.kill() {
            log(format_args!("{why}"));
        }
    })?;
    Ok(())
}

/// A client's request, checked, or why it is refused.
struct Asked {
    stream: UnixStream,
    request: Result<(String, Args), String>,
}

/// How long until a client is accepted again when one could not be, as when no file descriptor is left for it.
const ACCEPT_AGAIN: Duration = Duration::from_millis(50);

/// Takes each client's request and queues it, until the socket is shut.
fn accept(listener: &UnixListener, rules: &Rules, queue: &SyncSender<Asked>) {
    // Any user can connect to an abstract socket.
    let has_file = listener
        .local_addr()
        .is_ok_and(|address| address.as_pathname().is_some());
    let mut failing = false;
    loop {
        let stream = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(e) if e.kind() == ErrorKind::InvalidInput => return,
            Err(e) => {
                if !failing {
                    log(format_args!("cannot accept a client, trying again: {e}"));
                }
                failing = true;
                std::thread::sleep(ACCEPT_AGAIN);
                continue;
            }
        };
        failing = false;
        if !has_file && !ours(&stream) {
            continue;
        }
        let request = match read_line(&stream) {
            // A connection that sends nothing, such as a liveness probe, gets no reply.
            Ok(line) if line.is_empty() => continue,
            Ok(line) => parse(&line, rules),
            Err(e) => Err(format!("cannot read the request: {e}")),
        };
        if request.as_ref().is_ok_and(|(name, _)| name == "stop") {
            caller::stopping(&stream);
        }
        if queue.send(Asked { stream, request }).is_err() {
            return;
        }
    }
}

/// Answers one request; true when the daemon is to exit.
fn answer<H: Harness>(asked: Asked, harness: &mut H, out: &mut Vec<u8>) -> bool {
    let Asked { stream, request } = asked;
    let mut stopped = false;
    let reply = match request {
        Ok((name, _)) if name == "stop" => {
            stopped = true;
            guarded(|| harness.stop())
        }
        Ok((name, args)) => {
            caller::watch(&stream);
            let reply = if caller::wait(Duration::ZERO) {
                Reply::refused("nothing was done: the session is being stopped")
            } else {
                guarded(|| harness.handle(&name, &args))
            };
            caller::unwatch(&stream);
            reply
        }
        Err(why) => Reply::refused(why),
    };
    out.clear();
    if let Err(e) = serde_json::to_writer(&mut *out, &reply) {
        log(format_args!("cannot encode a reply: {e}"));
        return stopped;
    }
    out.push(b'\n');
    if let Err(e) = write_all(&stream, out) {
        log(format_args!("cannot write a reply: {e}"));
    }
    stopped
}

/// Decodes one request line, checks its policy, if it has one, is the daemon's, and checks it against its command's
/// spec. `stop` goes through with any policy, so a caller with a new one can end the old daemon.
pub fn parse(line: &[u8], rules: &Rules) -> Result<(String, Args), String> {
    let end = line.iter().position(|&b| b == b'\n').unwrap_or(line.len());
    if end >= REQUEST_MAX {
        return Err(format!("a request line takes at most {REQUEST_MAX} bytes"));
    }
    let mut value: Value = serde_json::from_slice(line[..end].trim_ascii_end())
        .map_err(|e| format!("invalid request: {e}"))?;
    let given = value.as_object_mut().and_then(|o| o.remove("policy"));
    let (name, args) = request(value, &rules.specs)?;
    if name == "stop" {
        return Ok((name, args));
    }
    if given.is_some_and(|given| given != rules.policy) {
        return Err(policy::MISMATCH.to_owned());
    }
    Ok((name, args))
}

/// Checks a request object against its command's spec.
pub fn request(value: Value, specs: &[Spec]) -> Result<(String, Args), String> {
    let Value::Object(mut input) = value else {
        return Err("a request is a JSON object".to_owned());
    };
    let Some(Value::String(name)) = input.remove("cmd") else {
        return Err("a request needs \"cmd\", a command's name".to_owned());
    };
    let spec = specs.iter().find(|s| s.name == name).ok_or_else(|| {
        let names: Vec<&str> = specs.iter().map(|s| s.name).collect();
        format!("no command {name:?}; the commands are {}", names.join(", "))
    })?;
    let args = spec.check(input)?;
    Ok((name, args))
}

/// The request object for a command and its input.
pub fn request_object(name: &str, mut input: Map<String, Value>) -> Value {
    input.insert("cmd".to_owned(), Value::String(name.to_owned()));
    Value::Object(input)
}

thread_local! {
    /// This thread's last panic's message and place, as the panic hook records it: a panic in another thread, such as
    /// a harness's reader, is not the cause of the request this thread answers.
    static PANICKED: Cell<Option<String>> = const { Cell::new(None) };
}

/// Records each panic's message and place for `guarded`, in the panicking thread, and in the log.
pub fn panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let place = info
            .location()
            .map(|l| format!(" at {}:{}", l.file(), l.line()))
            .unwrap_or_default();
        let message = info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| (*s).to_owned())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "panicked".to_owned());
        let text = format!("{message}{place}");
        log(format_args!("panic: {text}"));
        let _ = PANICKED.try_with(|last| last.set(Some(text)));
    }));
}

/// Runs `answer`, turning a panic in it into an error reply that names the panic, so the client gets an answer and
/// the daemon serves on.
fn guarded(answer: impl FnOnce() -> Reply) -> Reply {
    PANICKED.set(None);
    if let Ok(reply) = std::panic::catch_unwind(AssertUnwindSafe(answer)) {
        reply
    } else {
        let why = PANICKED.take().unwrap_or_else(|| "panicked".to_owned());
        Reply::error(format!("the harness failed: {why}"))
    }
}

/// The time left before `deadline`, or a timeout error once it has passed.
fn left(deadline: Instant) -> std::io::Result<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|left| !left.is_zero())
        .ok_or_else(|| ErrorKind::TimedOut.into())
}

/// Reads one request line within `CLIENT_TIMEOUT` in all; empty for a connection that sent nothing. A line over
/// `REQUEST_MAX` bytes is cut there.
fn read_line(mut stream: &UnixStream) -> std::io::Result<Vec<u8>> {
    let deadline = Instant::now() + CLIENT_TIMEOUT;
    let mut line = Vec::with_capacity(1024);
    let mut chunk = [0u8; 4096];
    while !line.contains(&b'\n') && line.len() <= REQUEST_MAX {
        stream.set_read_timeout(Some(left(deadline)?))?;
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => line.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) if e.kind() == ErrorKind::WouldBlock => return Err(ErrorKind::TimedOut.into()),
            Err(e) => return Err(e),
        }
    }
    Ok(line)
}

/// Writes all of `out` to `stream` within `CLIENT_TIMEOUT` in all.
fn write_all(mut stream: &UnixStream, mut out: &[u8]) -> std::io::Result<()> {
    let deadline = Instant::now() + CLIENT_TIMEOUT;
    while !out.is_empty() {
        stream.set_write_timeout(Some(left(deadline)?))?;
        match stream.write(out) {
            Ok(0) => return Err(ErrorKind::WriteZero.into()),
            Ok(n) => out = &out[n..],
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Writes one line to the log, which is standard error.
pub fn log(message: std::fmt::Arguments) {
    let _ = writeln!(std::io::stderr(), "harness: {message}");
}

/// Whether a daemon's keeper holds the socket's lock: the daemon serves, or what it started has not all ended.
pub fn serving(paths: &Paths) -> bool {
    OpenOptions::new()
        .write(true)
        .open(&paths.socket_lock)
        .is_ok_and(|file| file.try_lock().is_err())
}

/// Takes the socket's lock, for as long as the file returned is open. While another holds it, `AddrInUse`.
pub(crate) fn hold(paths: &Paths) -> std::io::Result<File> {
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&paths.socket_lock)?;
    if lock.try_lock().is_err() {
        return Err(std::io::Error::new(
            ErrorKind::AddrInUse,
            format!("a daemon already answers on {}", paths.socket.display()),
        ));
    }
    Ok(lock)
}

/// Binds the listening socket, readable and writable by its owner only, in place of a stale one: the keeper holds the
/// socket's lock, so it is no other daemon's. Where the system refuses a socket file but not others, the socket gets an
/// abstract name.
fn bind(paths: &Paths) -> std::io::Result<UnixListener> {
    match std::fs::remove_file(&paths.socket) {
        Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let listener = match UnixListener::bind(&paths.socket) {
        Err(e) if e.kind() == ErrorKind::PermissionDenied => return bind_abstract(paths),
        bound => bound?,
    };
    std::fs::set_permissions(&paths.socket, Permissions::from_mode(0o600))?;
    Ok(listener)
}

/// Binds an abstract socket, and writes its name where the socket file would be.
fn bind_abstract(paths: &Paths) -> std::io::Result<UnixListener> {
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

/// Connects to the daemon's socket. One with an abstract name is the daemon's only if this user listens on it: once the
/// daemon has gone, anyone can take the name.
pub(crate) fn dial(paths: &Paths) -> std::io::Result<UnixStream> {
    let refused = match UnixStream::connect(&paths.socket) {
        Err(e) if e.kind() == ErrorKind::ConnectionRefused => e,
        dialled => return dialled,
    };
    // Only what is no socket can be read.
    let Ok(name) = std::fs::read(&paths.socket) else {
        return Err(refused);
    };
    let stream = UnixStream::connect_addr(&SocketAddr::from_abstract_name(name)?)?;
    if ours(&stream) {
        Ok(stream)
    } else {
        Err(refused)
    }
}

/// Whether this user is at the other end of `stream`.
fn ours(stream: &UnixStream) -> bool {
    socket_peercred(stream).is_ok_and(|peer| peer.uid == geteuid())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::Field;

    fn rules(policy: Value) -> Rules {
        let policy_spec = Spec::new("policy", "Policy.").field(Field::int("ms", "Longest.", 1, 10));
        Rules {
            specs: vec![
                Spec::new("look", "Look."),
                Spec::new("wait", "Wait.").field(Field::int("ms", "How long.", 1, 10).required()),
                crate::stop_spec("Stop."),
            ],
            policy_args: crate::policy::check(&policy_spec, &policy).unwrap(),
            policy_spec,
            policy,
        }
    }

    #[test]
    fn a_daemon_without_a_socket_file_is_reached_by_the_name_in_its_place() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        let listener = bind_abstract(&paths).unwrap();
        let mode = paths.socket.metadata().unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let mut client = dial(&paths).unwrap();
        client.write_all(b"{\"cmd\":\"look\"}\n").unwrap();
        let shut = UnixStream::from(OwnedFd::from(listener.try_clone().unwrap()));
        let (queue, asked) = sync_channel(QUEUE);
        let accepting = std::thread::spawn(move || accept(&listener, &rules(json!({})), &queue));
        assert_eq!(asked.recv().unwrap().request.unwrap().0, "look");
        shut.shutdown(Shutdown::Both).unwrap();
        accepting.join().unwrap();
        drop(shut);
        // A client then starts another daemon, which replaces the file.
        let gone = dial(&paths).unwrap_err();
        assert_eq!(gone.kind(), ErrorKind::ConnectionRefused);
        drop(bind(&paths).unwrap());
        let stale = dial(&paths).unwrap_err();
        assert_eq!(stale.kind(), ErrorKind::ConnectionRefused);
    }

    #[test]
    fn requests_decode_and_are_checked() {
        let (name, args) = parse(
            b"{\"cmd\":\"wait\",\"ms\":3}\n{\"cmd\":\"stop\"}\n",
            &rules(json!({})),
        )
        .unwrap();
        assert_eq!((name.as_str(), args.int("ms")), ("wait", Some(3)));
        let bad = |line: &str| parse(line.as_bytes(), &rules(json!({}))).unwrap_err();
        assert!(bad("").contains("invalid request"));
        assert!(bad("[1]").contains("JSON object"));
        assert!(bad("{\"ms\":1}").contains("needs \"cmd\""));
        assert!(bad("{\"cmd\":\"dance\"}").contains("the commands are look, wait, stop"));
        assert!(bad("{\"cmd\":\"wait\",\"ms\":11}").contains("1 to 10"));
        assert!(bad("{\"cmd\":\"look\",\"ms\":1}").contains("takes no input"));
        let long = format!("{{\"cmd\":\"look\",\"x\":\"{}\"}}", "a".repeat(REQUEST_MAX));
        assert!(bad(&long).contains("at most"));
        assert_eq!(
            request_object(
                "wait",
                json!({"ms": 2}).as_object().cloned().unwrap_or_default()
            ),
            json!({"cmd": "wait", "ms": 2})
        );
    }

    #[test]
    fn a_request_holds_to_the_daemons_policy() {
        let rules = rules(json!({"ms": 5}));
        let parse = |line: &str| parse(line.as_bytes(), &rules);
        assert_eq!(
            parse(r#"{"cmd":"wait","ms":4}"#).unwrap().1.int("ms"),
            Some(4)
        );
        assert_eq!(
            parse(r#"{"cmd":"wait","ms":5,"policy":{"ms":5}}"#)
                .unwrap()
                .1
                .int("ms"),
            Some(5)
        );
        assert_eq!(
            parse(r#"{"cmd":"look","policy":{"ms":6}}"#).unwrap_err(),
            crate::policy::MISMATCH
        );
        assert_eq!(
            parse(r#"{"cmd":"look","policy":{}}"#).unwrap_err(),
            crate::policy::MISMATCH
        );
        assert_eq!(
            parse(r#"{"cmd":"stop","policy":{"ms":1}}"#).unwrap().0,
            "stop"
        );
    }

    #[test]
    fn a_panic_in_another_thread_is_not_named_as_the_requests() {
        struct Other;
        impl Drop for Other {
            fn drop(&mut self) {
                let _ = std::thread::spawn(|| panic!("a reader thread")).join();
            }
        }
        panic_hook();
        // The other thread panics after the request's panic, while it unwinds.
        let reply = guarded(|| {
            let _other = Other;
            panic!("an unexpected screen")
        });
        assert!(
            reply.stopped.detail.contains("an unexpected screen"),
            "{}",
            reply.stopped.detail
        );
    }
}
