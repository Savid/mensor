//! The command line every harness shares: `<harness> [--dir D] [--json] [--policy JSON|@FILE] COMMAND ...`, where
//! COMMAND is one of the harness's commands with its `--field value` options and operands, `request JSON`, `schema`,
//! `stop` or `serve`.
//!
//! `--policy` is the startup policy. A daemon started on demand gets it and keeps it; each request carries it, and a
//! daemon running with another refuses the request. Without it, a client takes whatever policy the daemon runs with.
//!
//! A client command connects to `<dir>/sock`, sends one request line, prints the reply's view (or, with `--json`, the
//! reply object) and exits with its code. When nothing answers it takes `flock(<dir>/lock)`, checks again, and starts
//! `serve` detached, in its own session and process group, with its log at `<dir>/log`, waiting for the daemon's
//! `ready` line. `serve` is the daemon's keeper (see `keeper`), which runs `daemon`. `stop` ends the daemon, killing it
//! if it must (see `session`).

use std::fs::{DirBuilder, File, OpenOptions};
use std::io::{BufRead, BufReader, ErrorKind, Read, Seek, SeekFrom, Write};
use std::os::fd::OwnedFd;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command as Process, Stdio};
use std::time::{Duration, Instant};

use rustix::process::{
    DumpableBehavior, Signal, set_dumpable_behavior, set_parent_process_death_signal, setsid,
};
use serde_json::Value;

use crate::daemon::{Paths, REQUEST_MAX, dial, request, request_object, serve, serving};
use crate::reply::{REPLY_MAX, Reason, Reply, UNPRINTED, UNREACHED};
use crate::session::{self, Record};
use crate::spec::from_command_line;
use crate::{ACTION_MAX_MS, Harness, keeper, policy, schema, specs};

/// Longest a client waits for a daemon it started, or for a busy one to accept it.
const START_TIMEOUT: Duration = Duration::from_secs(10);
/// Longest a client waits for its reply: the longest any action may run, with room to spare.
const REPLY_TIMEOUT: Duration = Duration::from_millis(ACTION_MAX_MS + 30_000);
/// Most bytes of the daemon log's end a client's failure quotes.
const LOG_TAIL: u64 = 2048;

/// A parsed command line.
#[derive(Clone, Debug, PartialEq)]
pub struct Args {
    /// The session directory.
    pub dir: PathBuf,
    /// Whether to print the reply as JSON rather than as text.
    pub json: bool,
    /// The startup policy, checked against the harness's policy spec.
    pub policy: Option<Value>,
    /// What the command line asks for.
    pub what: What,
}

/// What a command line asks for.
#[derive(Clone, Debug, PartialEq)]
pub enum What {
    /// A request for the daemon: a command's request object.
    Request(Value),
    /// The schema of every command and the policy.
    Schema,
    /// Run the daemon, and end what it started once it has gone.
    Serve,
    /// Run as the daemon, for its keeper.
    Daemon,
}

fn usage_line<H: Harness>() -> String {
    let names: Vec<&str> = specs::<H>().iter().map(|s| s.name).collect();
    format!(
        "usage: {} [--dir D] [--json] [--policy JSON|@FILE] {} [--FIELD VALUE]... [OPERAND]... | request JSON|- | schema | serve",
        H::NAME,
        names.join("|")
    )
}

/// Parses the arguments after the program name.
pub fn parse<H: Harness>(args: &[String]) -> Result<Args, String> {
    let mut dir = PathBuf::from(format!(".{}", H::NAME));
    let mut json = false;
    let mut policy = None;
    let mut rest = args.iter();
    let command = loop {
        match rest.next().map(String::as_str) {
            Some("--dir") => {
                dir = rest
                    .next()
                    .map(PathBuf::from)
                    .ok_or("--dir needs a directory")?;
            }
            Some("--json") => json = true,
            Some("--policy") => {
                policy = Some(rest.next().ok_or("--policy needs a JSON object or @FILE")?);
            }
            Some(option) if option.starts_with("--") => return Err(format!("no option {option}")),
            Some(command) => break command,
            None => return Err("no command".to_owned()),
        }
    };
    let operands: Vec<String> = rest.cloned().collect();
    let what = match command {
        "schema" | "serve" | "daemon" if !operands.is_empty() => {
            return Err(format!("{command} takes no arguments"));
        }
        "schema" => What::Schema,
        "serve" => What::Serve,
        "daemon" => What::Daemon,
        "request" => match operands.as_slice() {
            [object] => {
                let object = match object.as_str() {
                    "-" => &read_request()?,
                    object => object,
                };
                let value: Value = serde_json::from_str(object)
                    .map_err(|e| format!("request takes a JSON object: {e}"))?;
                if value.get("policy").is_some() {
                    return Err("give the policy with --policy, not in the request".to_owned());
                }
                request(value.clone(), &specs::<H>())?;
                What::Request(value)
            }
            _ => return Err("request takes one JSON object".to_owned()),
        },
        name => {
            let all = specs::<H>();
            let spec = all
                .iter()
                .find(|s| s.name == name)
                .ok_or_else(|| format!("no command {name:?}"))?;
            let input = from_command_line(spec, &operands)?;
            let value = request_object(name, input);
            request(value.clone(), &all)?;
            What::Request(value)
        }
    };
    // `stop` ends a daemon whatever the policy, so one that is not valid does not keep it from that.
    let policy = match policy {
        Some(text) if !stops(&what) => {
            let value = policy::read(text)?;
            policy::check(&H::policy_spec(), &value)?;
            Some(value)
        }
        _ => None,
    };
    if let What::Request(request) = &what
        && line(request, policy.as_ref()).len() > REQUEST_MAX
    {
        return Err(format!("a request line takes at most {REQUEST_MAX} bytes"));
    }
    Ok(Args {
        dir,
        json,
        policy,
        what,
    })
}

/// The request on standard input, for one that must not be read in this process's arguments.
fn read_request() -> Result<String, String> {
    let mut request = String::new();
    let most = REQUEST_MAX as u64 + 1;
    std::io::stdin()
        .take(most)
        .read_to_string(&mut request)
        .map_err(|e| format!("cannot read the request: {e}"))?;
    Ok(request)
}

/// Whether it asks for the daemon's end.
fn stops(what: &What) -> bool {
    matches!(what, What::Request(request) if request["cmd"] == "stop")
}

/// The whole program for harness `H`: parses `std::env::args`, runs, and returns the exit code.
pub fn main<H: Harness>() -> i32 {
    // First of all, this process is closed to its user's others: a key in its environment is not theirs to read there.
    // What it runs is not closed.
    let _ = set_dumpable_behavior(DumpableBehavior::NotDumpable);
    let mut args = Vec::new();
    for arg in std::env::args_os().skip(1) {
        match arg.into_string() {
            Ok(arg) => args.push(arg),
            Err(_) => {
                return usage::<H>(&args, "arguments must be UTF-8");
            }
        }
    }
    match parse::<H>(&args) {
        Ok(args) => run::<H>(&args),
        Err(why) => usage::<H>(&args, &why),
    }
}

/// Whether the options among `args`, which did not parse, ask for JSON.
fn json_asked(args: &[String]) -> bool {
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--json" => return true,
            "--dir" | "--policy" => drop(args.next()),
            option if option.starts_with("--") => {}
            _ => return false,
        }
    }
    false
}

/// Refuses a command line: how the harness is used, for a person, and with `--json` the refusal as a reply too.
fn usage<H: Harness>(args: &[String], why: &str) -> i32 {
    if json_asked(args) {
        print_reply(&Reply::refused(why));
    }
    let _ = writeln!(
        std::io::stderr(),
        "{}: {why}\n{}",
        H::NAME,
        usage_line::<H>()
    );
    Reason::Refused.code()
}

/// Does what `args` asks, and returns the exit status.
pub fn run<H: Harness>(args: &Args) -> i32 {
    match &args.what {
        What::Schema => {
            // The policy was checked when parsed; without one, sessions are judged under the empty policy.
            let policy = args
                .policy
                .as_ref()
                .and_then(|p| policy::check(&H::policy_spec(), p).ok())
                .unwrap_or_default();
            let schema = match schema::<H>(&policy) {
                Ok(schema) => schema,
                Err(why) => {
                    if args.json {
                        print_reply(&Reply::refused(&*why));
                    }
                    fail::<H>(format_args!("{why}"));
                    return Reason::Refused.code();
                }
            };
            let text = format!("{schema:#}\n");
            match write_out(&mut std::io::stdout().lock(), text.as_bytes()) {
                Ok(()) => 0,
                Err(_) => UNPRINTED,
            }
        }
        What::Serve => {
            // Its own session and process group, with no controlling terminal. A process that already leads a group,
            // such as a shell's job, cannot, and stays the leader it is.
            let _ = setsid();
            if let Err(e) = private_dir(&args.dir) {
                let why = format!("cannot make {}: {e}", args.dir.display());
                return unstarted::<H>(&mut std::io::stdout(), &why);
            }
            match keeper::keep::<H>(args) {
                Ok(code) => code,
                Err(e) => unstarted::<H>(&mut std::io::stdout(), &e.to_string()),
            }
        }
        What::Daemon => {
            crate::daemon::panic_hook();
            // A session of its own again, so that nothing sent to the daemon's group reaches the keeper; and without
            // the keeper no daemon, as nothing would end what it starts: see `daemon::end_with`, from which on it ends
            // by itself.
            let _ = setsid();
            let _ = set_parent_process_death_signal(Some(Signal::KILL));
            let policy = args.policy.clone().unwrap_or_else(policy::none);
            let mut client = match client_only() {
                Ok(client) => client,
                Err(e) => return unstarted::<H>(&mut std::io::stdout(), &e.to_string()),
            };
            match serve::<H>(&args.dir, policy, &mut client) {
                Ok(()) => {
                    let paths = Paths::new(&args.dir);
                    // In place of a keeper that was killed.
                    if !serving(&paths) {
                        if H::LEAVES
                            && let Some(record) = Record::read(&paths)
                        {
                            record.leave(&paths);
                        }
                        let _ = session::clean::<H>(&paths, &args.dir);
                    }
                    0
                }
                Err(e) => unstarted::<H>(&mut client, &e.to_string()),
            }
        }
        What::Request(request) => client::<H>(args, request),
    }
}

fn fail<H: Harness>(message: std::fmt::Arguments) -> i32 {
    let _ = writeln!(std::io::stderr(), "{}: {message}", H::NAME);
    UNREACHED
}

/// Standard output, where a client waits for `ready`, for the daemon alone: what the harness and its programs print
/// there goes to the log from now on.
fn client_only() -> std::io::Result<File> {
    let client = rustix::io::fcntl_dupfd_cloexec(std::io::stdout(), 3)?;
    rustix::stdio::dup2_stdout(std::io::stderr())?;
    Ok(File::from(client))
}

/// Fails a daemon or its keeper: in the log, and to the client that waits for `ready`, since a full disk takes no log.
fn unstarted<H: Harness>(client: &mut dyn Write, why: &str) -> i32 {
    let _ = writeln!(client, "{}: {}", H::NAME, one_line(why));
    fail::<H>(format_args!("{why}"))
}

fn absent(e: &std::io::Error) -> bool {
    matches!(e.kind(), ErrorKind::NotFound | ErrorKind::ConnectionRefused)
}

fn client<H: Harness>(args: &Args, request: &Value) -> i32 {
    if stops(&args.what) {
        return stop::<H>(args, request);
    }
    let line = match ask(args, request) {
        Ok(line) => line,
        Err(why) => {
            let code = fail::<H>(format_args!("{why}"));
            if args.json {
                print_reply(&Reply::error(why));
            }
            return code;
        }
    };
    let reply: Reply = match serde_json::from_str(line.trim_end()) {
        Ok(reply) => reply,
        Err(e) => return fail::<H>(format_args!("the daemon sent a malformed reply: {e}")),
    };
    let text = if args.json { line } else { human(&reply) };
    match write_out(&mut std::io::stdout().lock(), text.as_bytes()) {
        Ok(()) if (0..=255).contains(&reply.code) => reply.code,
        Ok(()) => fail::<H>(format_args!(
            "the daemon answered code {}, which no exit status carries",
            reply.code
        )),
        Err(e) => {
            let _ = fail::<H>(format_args!(
                "cannot print the reply (code {}): {e}",
                reply.code
            ));
            UNPRINTED
        }
    }
}

/// The reply as a person reads it: the view, then `[reason: detail]` when there is a detail.
pub fn human(reply: &Reply) -> String {
    use std::fmt::Write as _;
    let mut text = reply.view.clone();
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    if !reply.stopped.detail.is_empty() {
        let _ = writeln!(
            text,
            "[{}: {}]",
            reply.stopped.reason.name(),
            reply.stopped.detail
        );
    }
    text
}

/// Sends one request and reads its reply line, starting a daemon if none answers.
fn ask(args: &Args, request: &Value) -> Result<String, String> {
    let paths = Paths::new(&args.dir);
    // What the log held before is no part of why this request fails.
    let before = std::fs::metadata(&paths.log).map_or(0, |log| log.len());
    let stream = connect(args).map_err(|e| format!("cannot reach the daemon: {e}"))?;
    exchange(&stream, args, request, REPLY_TIMEOUT).map_err(|why| match why {
        Exchange::Closed => format!(
            "the daemon closed the connection without a reply; its log since: {}",
            log_tail(&paths.log, before)
        ),
        Exchange::Late => format!(
            "the daemon did not answer within {} s; its log since: {}",
            REPLY_TIMEOUT.as_secs(),
            log_tail(&paths.log, before)
        ),
        Exchange::Failed(why) => why,
    })
}

/// The line that asks for `request`, with the client's policy.
fn line(request: &Value, policy: Option<&Value>) -> String {
    let mut request = request.clone();
    if let (Some(policy), Value::Object(fields)) = (policy, &mut request) {
        fields.insert("policy".to_owned(), policy.clone());
    }
    format!("{request}\n")
}

/// Why an exchange gave no reply line.
enum Exchange {
    Closed,
    Late,
    Failed(String),
}

/// Sends `request`, with the client's policy, on `stream` and reads the reply line within `wait`.
fn exchange(
    stream: &UnixStream,
    args: &Args,
    request: &Value,
    wait: Duration,
) -> Result<String, Exchange> {
    // The daemon went: what it logged says why.
    let went =
        |e: &std::io::Error| matches!(e.kind(), ErrorKind::BrokenPipe | ErrorKind::ConnectionReset);
    let line = line(request, args.policy.as_ref());
    stream
        .set_write_timeout(Some(wait.max(Duration::from_millis(1))))
        .and_then(|()| (&*stream).write_all(line.as_bytes()))
        .map_err(|e| {
            if went(&e) {
                Exchange::Closed
            } else {
                Exchange::Failed(format!("cannot send the request: {e}"))
            }
        })?;
    let mut reply = Vec::new();
    // One more byte than a reply may hold, to tell a reply at the bound from one past it.
    let read = stream
        .set_read_timeout(Some(wait.max(Duration::from_millis(1))))
        .and_then(|()| {
            BufReader::new(stream.take(REPLY_MAX as u64 + 1)).read_until(b'\n', &mut reply)
        });
    match read {
        Ok(0) => Err(Exchange::Closed),
        Ok(_) if reply.len() > REPLY_MAX => Err(Exchange::Failed(format!(
            "the reply is longer than {REPLY_MAX} bytes, the most a reply line may hold"
        ))),
        Ok(_) => String::from_utf8(reply)
            .map_err(|e| Exchange::Failed(format!("cannot read the reply: {e}"))),
        Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
            Err(Exchange::Late)
        }
        Err(e) if went(&e) => Err(Exchange::Closed),
        Err(e) => Err(Exchange::Failed(format!("cannot read the reply: {e}"))),
    }
}

/// `stop`: asks the daemon to end and waits up to the request's `timeout` for it to go; past that, kills its
/// process group if its record checks out. Prints the outcome and exits 0 once no daemon remains, 1 when it cannot
/// make sure.
fn stop<H: Harness>(args: &Args, request: &Value) -> i32 {
    let started = Instant::now();
    let timeout = request
        .get("timeout")
        .and_then(Value::as_u64)
        .unwrap_or(session::STOP_TIMEOUT_MS);
    let deadline = started + Duration::from_millis(timeout);
    let paths = Paths::new(&args.dir);
    let mut record = Record::read(&paths);
    let running = serving(&paths) || record.as_ref().is_some_and(|r| r.verify().is_ok());
    let mut said = None;
    let ended = if running {
        if let Some(record) = &record {
            record.wake_keeper();
        }
        said = asked(args, request, deadline);
        // The daemon may have been starting.
        record = record.or_else(|| Record::read(&paths));
        if session::wait_gone(&paths, record.as_ref(), deadline) {
            Ok(session::Ended::Asked)
        } else {
            session::kill(&paths, record.as_ref(), timeout).map(|()| session::Ended::Killed)
        }
    } else {
        Ok(session::Ended::None)
    };
    let ended = ended.and_then(|ended| {
        let settled = session::clean::<H>(&paths, &args.dir);
        if settled.left.is_empty() {
            return Ok((ended, settled.ended));
        }
        let left: Vec<String> = settled.left.iter().map(ToString::to_string).collect();
        Err(format!(
            "no daemon is running, but what it started and could not be killed is: {}",
            left.join(", ")
        ))
    });
    let (ended, more) = match ended {
        Ok(ended) => ended,
        Err(why) => {
            let code = fail::<H>(format_args!("{why}"));
            if args.json {
                print_reply(&Reply::error(why));
            }
            return code;
        }
    };
    let said: Option<Reply> = said.and_then(|line| serde_json::from_str(line.trim_end()).ok());
    let reply = match (&ended, said) {
        (session::Ended::None, _) if more > 0 => Reply::new(
            Reason::Done,
            format!(
                "no daemon is running; ended what the last one left when its keeper was killed: {more} processes"
            ),
        ),
        (session::Ended::None, _) => Reply::new(Reason::Done, "no daemon is running"),
        (session::Ended::Killed, _) => Reply::new(
            Reason::Done,
            format!("killed: the daemon had not ended {timeout} ms after it was asked"),
        ),
        (session::Ended::Asked, Some(reply)) if reply.code == 0 => reply,
        (session::Ended::Asked, Some(reply)) => Reply::new(
            Reason::Done,
            format!("stopped; the harness's stop said: {}", reply.stopped.detail),
        ),
        (session::Ended::Asked, None) => Reply::new(Reason::Done, "stopped"),
    };
    let text = if args.json {
        serde_json::to_string(&reply)
            .map(|s| s + "\n")
            .unwrap_or_default()
    } else if ended == session::Ended::None {
        reply.stopped.detail.clone() + "\n"
    } else {
        human(&reply)
    };
    match write_out(&mut std::io::stdout().lock(), text.as_bytes()) {
        Ok(()) => 0,
        Err(_) => UNPRINTED,
    }
}

/// The daemon's answer to a `stop`, by `deadline`. One that is starting has no socket yet; one that hangs may have so many
/// clients waiting that connecting does too, so that is done from a thread.
fn asked(args: &Args, request: &Value, deadline: Instant) -> Option<String> {
    let (args, request) = (args.clone(), request.clone());
    let (tell, told) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let paths = Paths::new(&args.dir);
        let left = || deadline.saturating_duration_since(Instant::now());
        let stream = loop {
            match dial(&paths) {
                Ok(stream) => break stream,
                Err(_) if serving(&paths) && !left().is_zero() => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => return,
            }
        };
        let _ = tell.send(exchange(&stream, &args, &request, left()).ok());
    });
    told.recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .ok()
        .flatten()
}

/// The daemon log's last lines past its first `from` bytes, at most `LOG_TAIL` bytes of them joined with ` | `.
fn log_tail(path: &Path, from: u64) -> String {
    let read = std::fs::File::open(path).and_then(|mut file| {
        let len = file.seek(SeekFrom::End(0))?;
        file.seek(SeekFrom::Start(len.saturating_sub(LOG_TAIL).max(from)))?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        Ok(bytes)
    });
    match read {
        Ok(bytes) => {
            let text = String::from_utf8_lossy(&bytes);
            Some(one_line(&text))
                .filter(|text| !text.is_empty())
                .unwrap_or_else(|| "nothing".to_owned())
        }
        Err(e) => format!("unreadable ({e})"),
    }
}

/// The lines of `text` that hold something, joined with ` | `.
fn one_line(text: &str) -> String {
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    lines.join(" | ")
}

/// Connects to the daemon in `dir`, starting one under the directory lock if nothing answers. A connect that fails while
/// the socket's lock is held means that the daemon's queue of waiting clients is full, or that what the last daemon
/// started is being ended, so the client retries with growing pauses instead of starting another.
fn connect(args: &Args) -> std::io::Result<UnixStream> {
    let paths = Paths::new(&args.dir);
    match dial(&paths) {
        Err(e) if absent(&e) => {}
        other => return other,
    }
    private_dir(&args.dir)?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&paths.lock)?;
    lock.lock()?;
    let deadline = Instant::now() + START_TIMEOUT;
    let mut pause = Duration::from_millis(10);
    loop {
        match dial(&paths) {
            Err(e) if absent(&e) && serving(&paths) => {
                if Instant::now() + pause >= deadline {
                    return Err(std::io::Error::new(
                        e.kind(),
                        format!(
                            "one holds {} and does not answer on its socket ({e}); stop it",
                            args.dir.display()
                        ),
                    ));
                }
                std::thread::sleep(pause);
                pause = (pause * 2).min(Duration::from_millis(500));
            }
            Err(e) if absent(&e) => break,
            other => return other,
        }
    }
    start(args)?;
    dial(&paths)
}

/// Creates `dir` and any missing parents, a new directory readable by its owner only.
fn private_dir(dir: &Path) -> std::io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(dir)
}

/// Starts `serve` detached and waits for its `ready` line.
fn start(args: &Args) -> std::io::Result<()> {
    let paths = Paths::new(&args.dir);
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&paths.log)?;
    let before = log.metadata()?.len();
    // The daemon's output is a socket, so its `ready` line can be awaited with a timeout.
    let (ready, output) = UnixStream::pair()?;
    ready.set_read_timeout(Some(START_TIMEOUT))?;
    let mut child = spawn(
        args,
        "serve",
        OwnedFd::from(output).into(),
        log.into(),
        None,
    )?;
    let mut line = String::new();
    match BufReader::new(&ready).read_line(&mut line) {
        Ok(_) if line.trim_end() == "ready" => Ok(()),
        Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
            // Its keeper then ends what it had started.
            if !matches!(Record::read(&paths).map(|r| r.kill()), Some(Ok(()))) {
                let _ = child.kill();
            }
            let _ = child.wait();
            Err(std::io::Error::other(format!(
                "the daemon did not start within {} s: {}",
                START_TIMEOUT.as_secs(),
                log_tail(&paths.log, before)
            )))
        }
        _ => {
            let _ = child.wait();
            // It says why there, unless it panicked, which only the log tells.
            let why = match line.trim_end() {
                "" => log_tail(&paths.log, before),
                why => why.to_owned(),
            };
            Err(std::io::Error::other(format!(
                "the daemon did not start: {why}"
            )))
        }
    }
}

/// Runs this program's `command` in the session of `args`, under its policy, which goes in on standard input: another
/// user can read a process's arguments, and a policy may hold a password. What it starts is marked with `nonce`.
pub(crate) fn spawn(
    args: &Args,
    command: &str,
    stdout: Stdio,
    stderr: Stdio,
    nonce: Option<&str>,
) -> std::io::Result<Child> {
    let mut run = Process::new(std::env::current_exe()?);
    // The daemon outlives this client's working directory, so it gets the session's real path.
    run.arg("--dir").arg(args.dir.canonicalize()?);
    run.stdin(Stdio::null()).stdout(stdout).stderr(stderr);
    if let Some(nonce) = nonce {
        run.env(session::MARK, nonce);
    }
    let Some(policy) = &args.policy else {
        return run.arg(command).spawn();
    };
    let mut child = run
        .args(["--policy", "@/dev/stdin", command])
        .stdin(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        // One that has already ended says itself why.
        let _ = stdin.write_all(policy.to_string().as_bytes());
    }
    Ok(child)
}

/// Prints a reply of the client's own as JSON; what cannot be printed is lost.
fn print_reply(reply: &Reply) {
    if let Ok(text) = serde_json::to_string(reply) {
        let _ = write_out(
            &mut std::io::stdout().lock(),
            format!("{text}\n").as_bytes(),
        );
    }
}

/// Writes all of `bytes` to `out` and flushes it.
fn write_out(out: &mut dyn Write, bytes: &[u8]) -> std::io::Result<()> {
    out.write_all(bytes)?;
    out.flush()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::{Field, Spec};

    struct Fake;

    impl Harness for Fake {
        const NAME: &'static str = "fake-harness";
        const VERSION: &'static str = "0";
        const ABOUT: &'static str = "A fake.";
        const STOPS: &'static str = "End it.";

        fn commands() -> Vec<Spec> {
            vec![
                Spec::new("say", "Say.")
                    .field(Field::line("text", "What.", 1, 10).required())
                    .operand("text"),
            ]
        }

        fn policy_spec() -> Spec {
            Spec::new("policy", "Policy.").field(Field::int("most", "Most.", 1, 9))
        }

        fn open(_: &Path, _: &crate::Args) -> Result<Fake, String> {
            Ok(Fake)
        }

        fn handle(&mut self, _: &str, _: &crate::Args) -> Reply {
            Reply::new(Reason::Done, "")
        }

        fn stop(&mut self) -> Reply {
            Reply::new(Reason::Done, "stopped")
        }

        // Independent only under a policy that sets `most`, to show the policy decides.
        fn sessions(policy: &crate::Args) -> Result<crate::Sessions, String> {
            Ok(if policy.int("most").is_some() {
                crate::Sessions::Independent
            } else {
                crate::Sessions::Shared
            })
        }
    }

    #[test]
    fn a_reply_line_past_its_bound_fails_without_being_read_whole() {
        let (client, mut daemon) = UnixStream::pair().unwrap();
        let writer = std::thread::spawn(move || {
            let mut request = String::new();
            BufReader::new(&daemon).read_line(&mut request).unwrap();
            let chunk = vec![b'x'; 1 << 20];
            // Twice the bound and more, so a client that read it all would hold it all; it stops when the client goes.
            let mut written = 0;
            for _ in 0..=2 * REPLY_MAX / chunk.len() {
                if daemon.write_all(&chunk).is_err() {
                    return written;
                }
                written += chunk.len();
            }
            let _ = daemon.write_all(b"\n");
            written
        });
        let args = parse(&["say", "hi"]).unwrap();
        let read = exchange(
            &client,
            &args,
            &json!({"cmd": "say"}),
            Duration::from_secs(10),
        );
        drop(client);
        let written = writer.join().unwrap();
        assert!(
            written < REPLY_MAX + REPLY_MAX / 2,
            "{written} bytes were read"
        );
        match read {
            Err(Exchange::Failed(why)) => assert!(why.contains("longer than"), "{why}"),
            Err(Exchange::Closed | Exchange::Late) => panic!("the reply was not read"),
            Ok(line) => panic!("a reply of {} bytes was taken", line.len()),
        }
    }

    #[test]
    fn schema_says_what_sessions_share_under_the_policy() {
        let sessions = |policy: Value| {
            let policy = policy::check(&Fake::policy_spec(), &policy).unwrap();
            schema::<Fake>(&policy).unwrap()["sessions"].clone()
        };
        assert_eq!(sessions(json!({})), "shared");
        assert_eq!(sessions(json!({"most": 3})), "independent");
    }

    fn parse(a: &[&str]) -> Result<Args, String> {
        super::parse::<Fake>(&a.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>())
    }

    #[test]
    fn command_lines_parse_into_checked_requests() {
        let args = parse(&["--dir", "/tmp/d", "--json", "say", "hello", "you"]).unwrap();
        assert_eq!(args.dir, PathBuf::from("/tmp/d"));
        assert!(args.json);
        assert_eq!(
            args.what,
            What::Request(json!({"cmd": "say", "text": "hello you"}))
        );
        assert_eq!(
            parse(&["stop"]).unwrap().what,
            What::Request(json!({"cmd": "stop"}))
        );
        assert_eq!(
            parse(&["schema"]).unwrap().dir,
            PathBuf::from(".fake-harness")
        );
        assert!(parse(&["say"]).unwrap_err().contains("needs text"));
        assert!(
            parse(&["say", "far too long text"])
                .unwrap_err()
                .contains("1 to 10")
        );
        assert!(
            parse(&["request", "{\"cmd\":\"say\",\"text\":\"\"}"])
                .unwrap_err()
                .contains("1 to 10")
        );
        assert!(parse(&["dance"]).unwrap_err().contains("no command"));
        assert!(parse(&["--colour"]).unwrap_err().contains("no option"));
        assert!(parse(&["schema", "x"]).is_err());
    }

    #[test]
    fn the_policy_is_a_checked_json_object_or_file() {
        let args = parse(&["--policy", r#"{"most": 3}"#, "say", "hi"]).unwrap();
        assert_eq!(args.policy, Some(json!({"most": 3})));
        assert_eq!(parse(&["say", "hi"]).unwrap().policy, None);
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("policy.json");
        std::fs::write(&file, r#"{"most": 9}"#).unwrap();
        let at = format!("@{}", file.display());
        assert_eq!(
            parse(&["--policy", &at, "schema"]).unwrap().policy,
            Some(json!({"most": 9}))
        );
        assert!(
            parse(&["--policy", r#"{"most": 10}"#, "schema"])
                .unwrap_err()
                .contains("1 to 9")
        );
        assert!(
            parse(&["--policy", r#"{"least": 1}"#, "schema"])
                .unwrap_err()
                .contains("least")
        );
        assert!(
            parse(&["--policy", "[]", "schema"])
                .unwrap_err()
                .contains("JSON object")
        );
        assert!(parse(&["--policy"]).unwrap_err().contains("needs"));
        assert!(
            parse(&["request", r#"{"cmd":"say","text":"x","policy":{}}"#])
                .unwrap_err()
                .contains("--policy")
        );
    }

    #[test]
    fn a_person_reads_the_view_then_why_it_stopped() {
        let reply = Reply::new(Reason::Guard, "a prompt").view("screen");
        assert_eq!(human(&reply), "screen\n[guard: a prompt]\n");
        assert_eq!(human(&Reply::new(Reason::Done, "").view("x\n")), "x\n");
    }
}
