//! A harness: a program that drives one environment and keeps the contract
//! in harness-kit's `HARNESS.md`. Its commands become the capability's
//! operations, and each call runs its client once.

use std::ffi::OsString;
use std::fs::File;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use mensor_hand::{CallFuture, Capability};
use mensor_protocol::{CapabilityDecl, Media, OperationDecl, Reply};
use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::time::timeout;

/// How long a harness may take to print its schema and exit.
const SCHEMA_TIMEOUT: Duration = Duration::from_secs(10);

/// How long `stop` may take to reach the daemon and exit.
const STOP_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a daemon told to stop, or killed, may take to let its lock go.
const EXIT_GRACE: Duration = Duration::from_secs(2);

/// The most bytes read of a harness's schema.
const MAX_SCHEMA: usize = 4 * 1024 * 1024;

/// The most bytes of a request passed as one argument: Linux refuses an
/// argument past 128 KiB.
const MAX_REQUEST: usize = 100 * 1024;

/// The most bytes of a reply read: four images at their limit, and room
/// for the rest. Past it the call fails rather than return part of a reply.
const MAX_REPLY: usize = 20 * 1024 * 1024;

/// The most bytes of the client's standard error kept for an error.
const MAX_STDERR: usize = 4 * 1024;

/// What a harness's exit code says, after the contract.
const DONE: i32 = 0;
const CHANGED: i32 = 2;
const ENDED: i32 = 3;
const REFUSED: i32 = 64;

/// The variables a harness is given from the hand's environment. It gets
/// no other, so no credential reaches it unless the hand passes it by name.
const PASSED: [&str; 22] = [
    // To find the programs it drives, and where it may keep files.
    "PATH",
    "HOME",
    "TMPDIR",
    // Who it runs as, for the programs that ask.
    "USER",
    "LOGNAME",
    // How text and time are read and shown, and the terminal's kind.
    "LANG",
    "LANGUAGE",
    "TZ",
    "TERM",
    // Where a login session keeps its sockets, which a browser looks for.
    "XDG_RUNTIME_DIR",
    // What Android's init gives every process (`init.environ.rc`). Its
    // runtime, which `uiautomator` and `am` start, fails without some:
    // `EXTERNAL_STORAGE` and the class paths among them.
    "ANDROID_ROOT",
    "ANDROID_DATA",
    "ANDROID_ART_ROOT",
    "ANDROID_I18N_ROOT",
    "ANDROID_TZDATA_ROOT",
    "ANDROID_STORAGE",
    "ANDROID_ASSETS",
    "EXTERNAL_STORAGE",
    "BOOTCLASSPATH",
    "DEX2OATBOOTCLASSPATH",
    "SYSTEMSERVERCLASSPATH",
    "STANDALONE_SYSTEMSERVER_JARS",
];

/// Whether the variable `name` is given to a harness: one of [`PASSED`],
/// a locale's `LC_*`, or one of `passed`, those the hand names.
fn passes(name: &OsString, passed: &[String]) -> bool {
    let Some(name) = name.to_str() else {
        return false;
    };
    PASSED.contains(&name) || name.starts_with("LC_") || passed.iter().any(|passed| passed == name)
}

/// How a harness is run: every time, for `schema`, each request and
/// `stop`, the same way.
///
/// The program runs in the hand's workspace, with `--dir` its session,
/// `--json`, and `--policy` when the hand has one. Its environment holds
/// `PATH`, `HOME`, the locale and a few more, Android's own among them,
/// and those the hand passes by name, and nothing else.
#[derive(Clone, Debug)]
pub struct Launch {
    program: PathBuf,
    session: PathBuf,
    workspace: PathBuf,
    policy: Option<Map<String, Value>>,
    env: Vec<(OsString, OsString)>,
    /// How long `schema` may take.
    schema_timeout: Duration,
}

impl Launch {
    /// The harness `program`, whose session lives in `session`, run in
    /// `workspace`, given these `passed` variables of this process's
    /// environment besides the few every harness is given.
    #[must_use]
    pub fn new(program: &Path, session: &Path, workspace: &Path, passed: &[String]) -> Self {
        Self::with_env(program, session, workspace, passed, std::env::vars_os())
    }

    /// The same, with its variables taken from `env`.
    fn with_env(
        program: &Path,
        session: &Path,
        workspace: &Path,
        passed: &[String],
        env: impl IntoIterator<Item = (OsString, OsString)>,
    ) -> Self {
        Self {
            program: program.to_owned(),
            session: session.to_owned(),
            workspace: workspace.to_owned(),
            policy: None,
            schema_timeout: SCHEMA_TIMEOUT,
            env: env
                .into_iter()
                .filter(|(name, _)| passes(name, passed))
                .collect(),
        }
    }

    /// The same, under the hand's `policy`, a JSON object, given to the
    /// harness with `--policy` every time it runs.
    ///
    /// # Errors
    ///
    /// When the policy is not an object.
    pub fn policy(mut self, policy: Option<Value>) -> Result<Self, String> {
        self.policy = match policy {
            None => None,
            Some(Value::Object(policy)) => Some(policy),
            Some(_) => return Err("the policy is not a JSON object".into()),
        };
        Ok(self)
    }

    /// The program, ready for its command, killed if its handle is
    /// dropped.
    fn command(&self) -> Command {
        let mut command = Command::from(self.std_command());
        command.kill_on_drop(true);
        command
    }

    /// The program, ready for its command.
    fn std_command(&self) -> std::process::Command {
        let mut command = std::process::Command::new(&self.program);
        command
            .env_clear()
            .envs(self.env.iter().map(|(name, value)| (name, value)))
            .current_dir(&self.workspace)
            .arg("--dir")
            .arg(&self.session)
            .arg("--json");
        if let Some(policy) = &self.policy {
            command
                .arg("--policy")
                .arg(Value::Object(policy.clone()).to_string());
        }
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        command
    }

    /// What `PROGRAM schema` prints. It blocks for at most ten seconds,
    /// its exit included: a harness still running then is killed.
    ///
    /// # Errors
    ///
    /// Why it gave none: it did not start, failed, took too long, or
    /// printed no JSON.
    pub fn schema(&self) -> Result<Value, String> {
        let mut command = self.command();
        command.arg("schema").stdout(Stdio::piped());
        let within = self.schema_timeout;
        let read = async move {
            let mut child = command
                .spawn()
                .map_err(|error| format!("it could not start: {error}"))?;
            let stdout = child.stdout.take().ok_or("its output could not be read")?;
            // Dropping the child on the deadline kills it.
            let ran = timeout(within, async move {
                let read = bounded(stdout, MAX_SCHEMA).await;
                (read, child.wait().await)
            })
            .await;
            let Ok(((bytes, cut), status)) = ran else {
                return Err(format!(
                    "it did not print its schema and exit within {} s",
                    within.as_secs()
                ));
            };
            let status = status.map_err(|error| format!("it could not be waited on: {error}"))?;
            if !status.success() {
                return Err(format!("its schema command failed: {status}"));
            }
            if cut {
                return Err(format!("its schema is more than {MAX_SCHEMA} bytes"));
            }
            serde_json::from_slice(&bytes)
                .map_err(|error| format!("its schema is not JSON: {error}"))
        };
        // The hand reads schemas as it starts, which may be inside a runtime
        // that cannot be blocked on: this one is the read's own.
        let schema = std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .map_err(|error| format!("its schema could not be read: {error}"))?
                        .block_on(read)
                })
                .join()
                .unwrap_or_else(|_| Err("its schema could not be read".into()))
        });
        schema.map_err(|error| format!("{}: {error}", self.program.display()))
    }
}

/// A harness, as a capability named for it.
///
/// It is read once, as the hand starts: `PROGRAM schema` lists its
/// commands, and each becomes an operation with the command's input
/// schema. A call runs `PROGRAM --dir DIR --json [--policy POLICY] request
/// '{"cmd": …}'`, which hands the request to the session's daemon,
/// starting it if none answers, and the reply comes back as the result:
/// its `media` as the result's images, the rest as its output.
///
/// The policy is the hand's: the daemon is started under it and keeps it,
/// and a request can only narrow it, which harness-kit enforces. A field
/// the model sends is passed on as it is, but for `cmd` and `policy`,
/// which are the contract's.
///
/// [`Harness::stop`] ends the session and waits until its daemon has
/// gone. Whoever runs the hand calls it as the hand ends, before its
/// directory is removed; dropping the last copy unstopped only asks.
#[derive(Clone, Debug)]
pub struct Harness {
    inner: Arc<Inner>,
    /// How long a call may run, its client included. The contract's
    /// longest action is ten minutes.
    pub timeout: Duration,
}

#[derive(Debug)]
struct Inner {
    name: String,
    launch: Launch,
    operations: Vec<OperationDecl>,
    /// Whether two of its sessions act on the same thing.
    shared: bool,
    /// Whether its session was stopped.
    stopped: AtomicBool,
}

impl Harness {
    /// Reads the harness `launch` runs, by running its `schema`, as a
    /// capability named `name`. It blocks while the harness prints its
    /// schema.
    ///
    /// # Errors
    ///
    /// Why the harness cannot be used, as [`Launch::schema`] and
    /// [`Harness::new`] say.
    pub fn load(name: &str, launch: Launch) -> Result<Self, String> {
        let schema = launch.schema()?;
        Self::new(name, launch, &schema)
    }

    /// The harness `launch` runs, which printed `schema`, as a capability
    /// named `name`.
    ///
    /// # Errors
    ///
    /// Why it cannot be used: its schema is not the contract's, it declares
    /// no policy for the policy it is given, or its session is too long a
    /// path for its socket.
    pub fn new(name: &str, mut launch: Launch, schema: &Value) -> Result<Self, String> {
        let program = launch.program.display().to_string();
        let fail = |error: String| format!("harness {name} ({program}): {error}");
        // A socket's path has at most 107 bytes on Linux.
        if launch.session.join("sock").as_os_str().len() > 100 {
            return Err(fail(format!(
                "its session directory {} is too long a path for a socket",
                launch.session.display()
            )));
        }
        let takes_policy = schema.get("policy").is_some_and(Value::is_object);
        match (&launch.policy, takes_policy) {
            (Some(_), false) => {
                return Err(fail(
                    "it declares no policy, so the one given for it would not be kept".into(),
                ));
            }
            // An empty policy, not none: a daemon another run left under
            // another policy is then refused, never used.
            (None, true) => launch.policy = Some(Map::new()),
            _ => {}
        }
        let commands = schema
            .get("commands")
            .and_then(Value::as_array)
            .ok_or_else(|| fail("its schema lists no commands".into()))?;
        let mut operations: Vec<OperationDecl> = Vec::new();
        for command in commands {
            let operation = operation(command).map_err(fail)?;
            if operations.iter().any(|known| known.name == operation.name) {
                return Err(fail(format!(
                    "it lists the command {} twice",
                    operation.name
                )));
            }
            operations.push(operation);
        }
        if operations.is_empty() {
            return Err(fail("its schema lists no commands".into()));
        }
        // What it does not say is independent is shared.
        let shared = schema.get("sessions").and_then(Value::as_str) != Some("independent");
        Ok(Self {
            inner: Arc::new(Inner {
                name: name.to_owned(),
                launch,
                operations,
                shared,
                stopped: AtomicBool::new(false),
            }),
            timeout: Duration::from_mins(11),
        })
    }

    /// The capability's name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.inner.name
    }

    /// Whether two sessions of the harness act on the same thing, such as
    /// one screen, as its schema's `sessions` says. A harness that does
    /// not say is taken to share.
    #[must_use]
    pub fn shared(&self) -> bool {
        self.inner.shared
    }

    /// Ends the session, once, and waits until its daemon has gone.
    ///
    /// It runs `PROGRAM stop` for at most five seconds, then waits for the
    /// daemon to let go of its lock. A daemon that still holds it two
    /// seconds on, such as one busy with an action whose call was
    /// cancelled, is killed with its process group. It returns within
    /// about ten seconds, whatever the harness does.
    pub async fn stop(&self) {
        if self.inner.stopped.swap(true, Ordering::SeqCst) {
            return;
        }
        let name = &self.inner.name;
        let mut command = self.inner.launch.command();
        command.arg("stop");
        match command.spawn() {
            // Dropping the child on the deadline kills it.
            Ok(mut child) => {
                if timeout(STOP_TIMEOUT, child.wait()).await.is_err() {
                    tracing::warn!(harness = %name, "the harness did not stop its session in time");
                }
            }
            Err(error) => {
                tracing::warn!(harness = %name, %error, "the harness's session could not be stopped");
            }
        }
        let lock = self.inner.launch.session.join("sock.lock");
        if released(&lock, EXIT_GRACE).await {
            return;
        }
        let Some(daemon) = holder(&lock) else {
            tracing::warn!(harness = %name, "the harness's daemon did not exit and was not found");
            return;
        };
        tracing::warn!(harness = %name, %daemon, "the harness's daemon did not exit, and is killed");
        let _ = killpg(Pid::from_raw(daemon), Signal::SIGKILL);
        if !released(&lock, EXIT_GRACE).await {
            tracing::warn!(harness = %name, %daemon, "the harness's daemon still holds its session");
        }
    }

    async fn run(&self, operation: &str, input: Value) -> Reply {
        let request = match request(operation, input) {
            Ok(request) => request,
            Err(error) => return Reply::Error(error),
        };
        if request.len() > MAX_REQUEST {
            return Reply::Error(format!(
                "the request is more than {MAX_REQUEST} bytes of JSON"
            ));
        }
        let mut command = self.inner.launch.command();
        command
            .arg("request")
            .arg(request)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => return Reply::Error(format!("the harness could not start: {error}")),
        };
        let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
            return Reply::Error("the harness's output could not be read".into());
        };
        // Dropping this future drops the child, which kills it: the client,
        // never the daemon, which finishes the action it was given.
        let ran = timeout(self.timeout, async {
            let (stdout, stderr) =
                tokio::join!(bounded(stdout, MAX_REPLY), bounded(stderr, MAX_STDERR));
            (stdout, stderr, child.wait().await)
        })
        .await;
        let Ok((stdout, stderr, status)) = ran else {
            return Reply::Error(format!(
                "the harness gave no reply within {} s",
                self.timeout.as_secs()
            ));
        };
        let status = match status {
            Ok(status) => status,
            Err(error) => {
                return Reply::Error(format!("the harness could not be waited on: {error}"));
            }
        };
        let (stdout, cut) = stdout;
        if cut {
            return Reply::Error(format!(
                "the harness's reply is more than {MAX_REPLY} bytes"
            ));
        }
        let stderr = String::from_utf8_lossy(&stderr.0).trim().to_owned();
        let reply = serde_json::from_slice::<Value>(&stdout).ok();
        answer(status.code(), reply, &stderr)
    }
}

/// The request line a call sends for `operation`: the model's input, with
/// `cmd` the operation and no `policy`, which is the hand's.
fn request(operation: &str, input: Value) -> Result<String, String> {
    let mut request = match input {
        Value::Object(input) => input,
        Value::Null => Map::new(),
        _ => return Err(format!("{operation}'s input is not an object")),
    };
    request.remove("policy");
    request.insert("cmd".into(), Value::String(operation.to_owned()));
    Ok(Value::Object(request).to_string())
}

/// Waits up to `within` for nobody to hold the lock at `path`, which a
/// daemon holds while it serves. True once nobody does, or there is none.
///
/// The wait blocks a thread of its own on the lock, so it is woken when
/// the daemon exits; a thread left waiting past `within` ends when the
/// daemon does.
async fn released(path: &Path, within: Duration) -> bool {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) => return error.kind() == std::io::ErrorKind::NotFound,
    };
    let (sent, got) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let _ = sent.send(file.lock().is_ok());
    });
    matches!(timeout(within, got).await, Ok(Ok(true)))
}

/// The process that holds the lock at `path`, as `/proc/locks` lists it.
fn holder(path: &Path) -> Option<i32> {
    let metadata = std::fs::metadata(path).ok()?;
    let dev = metadata.dev();
    let (major, minor) = (
        ((dev >> 8) & 0xfff) | ((dev >> 32) & !0xfff),
        (dev & 0xff) | ((dev >> 12) & !0xff),
    );
    let locks = std::fs::read_to_string("/proc/locks").ok()?;
    locks.lines().find_map(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        // `N: FLOCK ADVISORY WRITE PID MAJ:MIN:INODE START END`; a waiter's
        // line has `->` after `N:`.
        let [_, "FLOCK", _, _, pid, file, ..] = fields.as_slice() else {
            return None;
        };
        let mut parts = file.split(':');
        let held = u64::from_str_radix(parts.next()?, 16).ok() == Some(major)
            && u64::from_str_radix(parts.next()?, 16).ok() == Some(minor)
            && parts.next()?.parse::<u64>().ok() == Some(metadata.ino());
        held.then(|| pid.parse().ok()).flatten()
    })
}

/// The result a reply gives, after the code its client exited with.
fn answer(code: Option<i32>, reply: Option<Value>, stderr: &str) -> Reply {
    let detail = |reply: &Option<Value>| {
        reply
            .as_ref()
            .and_then(|reply| reply.pointer("/stopped/detail"))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .filter(|detail| !detail.is_empty())
            .or_else(|| (!stderr.is_empty()).then(|| stderr.to_owned()))
            .unwrap_or_else(|| "it said no more".into())
    };
    match code {
        Some(DONE | CHANGED | ENDED) => {
            let Some(Value::Object(mut reply)) = reply else {
                return Reply::Error(format!(
                    "the harness's reply is not a JSON object: {}",
                    if stderr.is_empty() {
                        "it printed none"
                    } else {
                        stderr
                    }
                ));
            };
            let media = match reply.remove("media") {
                None | Some(Value::Null) => Vec::new(),
                Some(media) => match serde_json::from_value::<Vec<Media>>(media) {
                    Ok(media) => media,
                    Err(error) => {
                        return Reply::Error(format!(
                            "the harness's images are not valid: {error}"
                        ));
                    }
                },
            };
            Reply::shown(Value::Object(reply), media)
        }
        Some(REFUSED) => Reply::Error(format!("refused: {}", detail(&reply))),
        Some(code) => Reply::Error(format!(
            "the harness failed with code {code}: {}",
            detail(&reply)
        )),
        None => Reply::Error(format!("the harness was killed: {}", detail(&reply))),
    }
}

/// The operation a command of the harness's schema becomes.
fn operation(command: &Value) -> Result<OperationDecl, String> {
    let name = command
        .get("name")
        .and_then(Value::as_str)
        .ok_or("a command has no name")?;
    let valid = !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'));
    if !valid {
        return Err(format!("the command name {name:?} cannot name a tool"));
    }
    let description = command
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let input = command
        .get("input")
        .cloned()
        .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
    if !input.is_object() {
        return Err(format!("the command {name}'s input is not a schema"));
    }
    // The mind gives every tool a `hand` of its own, and refuses a hand
    // with an operation that takes one.
    if input.pointer("/properties/hand").is_some() {
        return Err(format!(
            "the command {name} takes a field named hand, which the mind uses"
        ));
    }
    Ok(OperationDecl {
        name: name.to_owned(),
        description,
        input,
    })
}

/// Reads `pipe` to its end, keeping at most `max` bytes, and says whether
/// there was more.
async fn bounded(mut pipe: impl AsyncRead + Unpin, max: usize) -> (Vec<u8>, bool) {
    let mut kept = Vec::new();
    let mut cut = false;
    let mut buffer = vec![0u8; 64 * 1024];
    while let Ok(read) = pipe.read(&mut buffer).await {
        if read == 0 {
            break;
        }
        let room = max.saturating_sub(kept.len());
        kept.extend_from_slice(&buffer[..read.min(room)]);
        cut |= read > room;
    }
    (kept, cut)
}

impl Capability for Harness {
    fn declare(&self) -> CapabilityDecl {
        CapabilityDecl {
            name: self.inner.name.clone(),
            operations: self.inner.operations.clone(),
        }
    }

    fn call(&self, operation: &str, input: Value) -> CallFuture<'_> {
        let known = self
            .inner
            .operations
            .iter()
            .any(|known| known.name == operation);
        let operation = operation.to_owned();
        Box::pin(async move {
            if known {
                self.run(&operation, input).await
            } else {
                Reply::Error(format!(
                    "{} has no operation named {operation}",
                    self.inner.name
                ))
            }
        })
    }
}

impl Drop for Inner {
    /// Asks a session nobody stopped to end, without waiting: the client
    /// carries on if this process exits first.
    fn drop(&mut self) {
        if *self.stopped.get_mut() {
            return;
        }
        let mut stop = self.launch.std_command();
        stop.arg("stop");
        match stop.spawn() {
            Ok(mut child) => {
                std::thread::spawn(move || child.wait());
            }
            Err(error) => {
                tracing::warn!(harness = %self.name, %error, "the harness's session could not be stopped");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    /// A harness in a shell script. It answers `schema` from `schema.json`
    /// beside it, and `request` by printing back what it was given. Each
    /// time it runs it records, in `calls` beside it, the directory it ran
    /// in, the `SECRET` it was given and its command line. `hold` starts a
    /// stand-in daemon that holds the session's lock; `stop` ends it unless
    /// `stubborn` is beside it.
    const FAKE: &str = r#"#!/bin/sh
here=$(dirname "$0")
printf '%s|%s|%s\n' "$PWD" "${SECRET-}" "$*" >> "$here/calls"
dir=$2
for last; do :; done
case "$last" in
  schema)
    cat "$here/schema.json"
    [ -e "$here/linger" ] && exec sleep 30
    exit 0 ;;
  stop)
    [ -e "$here/stubborn" ] || { [ -e "$dir/pid" ] && kill -- "-$(cat "$dir/pid")"; }
    exit 0 ;;
  *'"cmd":"hold"'*)
    setsid sh -c 'echo $$ > "$1/pid"; exec flock "$1/sock.lock" sleep 300' _ "$dir" </dev/null >/dev/null 2>&1 &
    while [ ! -s "$dir/pid" ]; do sleep 0.05; done
    printf '{"code":0,"view":"","facts":{},"stopped":{"reason":"done"},"trace":[]}\n'
    exit 0 ;;
  *'"cmd":"look"'*)
    printf '{"code":0,"view":"a screen","facts":{"request":%s},"stopped":{"reason":"done"},"trace":[],"media":[{"mediaType":"image/png","width":1,"height":1,"data":"%s"}]}\n' "$last" "$PNG"
    exit 0 ;;
  *'"cmd":"tap"'*'"x":64'*)
    printf '{"code":64,"view":"","facts":{},"stopped":{"reason":"refused","detail":"x is past 63"},"trace":[]}\n'
    exit 64 ;;
  *'"cmd":"tap"'*'"x":9'*) sleep 5 ;;
  *'"cmd":"tap"'*'"x":8'*) echo "no daemon" >&2; exit 1 ;;
  *'"cmd":"tap"'*)
    printf '{"code":2,"view":"it changed","facts":{"request":%s},"stopped":{"reason":"changed"},"trace":[{"ms":1,"event":"tap"}]}\n' "$last"
    exit 2 ;;
esac
exit 1
"#;

    /// A one-pixel PNG, as base64.
    const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

    fn schema(policy: bool, sessions: Option<&str>) -> Value {
        let mut schema = json!({
            "harness": "fake",
            "commands": [
                {"name": "look", "description": "Look.", "input": {
                    "type": "object", "additionalProperties": false,
                    "properties": {"deny": {"type": "array"}}}},
                {"name": "tap", "description": "Tap.", "input": {
                    "type": "object", "additionalProperties": false,
                    "properties": {"x": {"type": "integer"}, "allow": {"type": "array"}},
                    "required": ["x"]}},
                {"name": "hold", "input": {"type": "object"}},
            ],
        });
        if policy {
            schema["policy"] = json!({"type": "object", "properties": {
                "allow": {"type": "array"}, "deny": {"type": "array"}}});
        }
        if let Some(sessions) = sessions {
            schema["sessions"] = json!(sessions);
        }
        schema
    }

    /// A fake harness, its folder, a workspace and the session's directory.
    struct Fake {
        dir: tempfile::TempDir,
        program: PathBuf,
        workspace: PathBuf,
        session: PathBuf,
    }

    impl Fake {
        fn new(schema: &Value) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let program = dir.path().join("fake-harness");
            std::fs::write(&program, FAKE).unwrap();
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::write(dir.path().join("schema.json"), schema.to_string()).unwrap();
            let workspace = dir.path().join("work");
            let session = workspace.join(".harness").join("phone");
            std::fs::create_dir_all(&session).unwrap();
            Self {
                dir,
                program,
                workspace,
                session,
            }
        }

        /// How the hand runs it: with a credential in its environment the
        /// harness must not see, and `PNG`, which it passes by name.
        fn launch(&self) -> Launch {
            let env = [
                ("PATH", std::env::var("PATH").unwrap()),
                ("SECRET", "the hand's token".into()),
                ("PNG", PNG.into()),
                ("LC_ALL", "C".into()),
            ]
            .map(|(name, value)| (OsString::from(name), OsString::from(value)));
            Launch::with_env(
                &self.program,
                &self.session,
                &self.workspace,
                &["PNG".to_owned()],
                env,
            )
        }

        fn load(&self, policy: Option<Value>) -> Result<Harness, String> {
            Harness::load("phone", self.launch().policy(policy)?)
        }

        /// Each run: the directory it ran in, its `SECRET` and its line.
        fn calls(&self) -> Vec<(String, String, String)> {
            std::fs::read_to_string(self.dir.path().join("calls"))
                .unwrap_or_default()
                .lines()
                .map(|line| {
                    let mut parts = line.splitn(3, '|').map(str::to_owned);
                    (
                        parts.next().unwrap(),
                        parts.next().unwrap(),
                        parts.next().unwrap(),
                    )
                })
                .collect()
        }
    }

    fn output(reply: Reply) -> (Value, Vec<Media>) {
        match reply {
            Reply::Output(output) => (output, Vec::new()),
            Reply::Shown { output, media } => (output, media),
            Reply::Error(error) => panic!("the call failed: {error}"),
        }
    }

    fn error(reply: Reply) -> String {
        match reply {
            Reply::Error(error) => error,
            other => panic!("expected an error, got {other:?}"),
        }
    }

    fn policy() -> Value {
        json!({"allow": ["com.android.settings"], "deny": ["com.android.vending"]})
    }

    #[test]
    fn declares_each_command_as_the_harness_does() {
        let fake = Fake::new(&schema(true, None));
        let harness = fake.load(Some(policy())).unwrap();
        let declared = harness.declare();
        assert_eq!(declared.name, "phone");
        let names: Vec<_> = declared.operations.iter().map(|o| &*o.name).collect();
        assert_eq!(names, ["look", "tap", "hold"]);
        let tap = &declared.operations[1];
        assert_eq!(tap.description, "Tap.");
        // A policy field stays the model's to narrow: harness-kit refuses
        // a request that would loosen the policy.
        assert_eq!(tap.input, schema(true, None)["commands"][1]["input"]);
    }

    #[test]
    fn refuses_a_harness_that_breaks_the_contract() {
        let fake = Fake::new(&schema(false, None));
        assert!(
            fake.load(Some(policy()))
                .unwrap_err()
                .contains("declares no policy")
        );
        assert!(
            fake.load(Some(json!([1])))
                .unwrap_err()
                .contains("not a JSON object")
        );
        let refused = |schema: Value| {
            std::fs::write(fake.dir.path().join("schema.json"), schema.to_string()).unwrap();
            fake.load(None).unwrap_err()
        };
        assert!(refused(json!({})).contains("no commands"));
        assert!(refused(json!({"commands": []})).contains("no commands"));
        assert!(refused(json!({"commands": [{"name": "a b"}]})).contains("cannot name a tool"));
        assert!(refused(json!({"commands": [{"name": "a"}, {"name": "a"}]})).contains("twice"));
        let hand = json!({"commands": [{"name": "a", "input": {"properties": {"hand": {}}}}]});
        assert!(refused(hand).contains("named hand"));
        let missing = Launch::new(
            &fake.dir.path().join("none"),
            &fake.session,
            &fake.workspace,
            &[],
        );
        assert!(
            Harness::load("phone", missing)
                .unwrap_err()
                .contains("could not start")
        );
    }

    #[test]
    fn says_whether_its_sessions_are_shared() {
        for (sessions, shared) in [
            (Some("independent"), false),
            (Some("shared"), true),
            (None, true),
        ] {
            let fake = Fake::new(&schema(false, sessions));
            assert_eq!(fake.load(None).unwrap().shared(), shared, "{sessions:?}");
        }
    }

    #[test]
    fn a_schema_is_read_within_its_time_its_exit_included() {
        let fake = Fake::new(&schema(false, None));
        std::fs::write(fake.dir.path().join("linger"), "").unwrap();
        let mut launch = fake.launch();
        launch.schema_timeout = Duration::from_millis(500);
        let started = std::time::Instant::now();
        let error = Harness::load("phone", launch).unwrap_err();
        assert!(error.contains("within"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[tokio::test]
    async fn every_run_is_in_the_workspace_under_the_policy_without_credentials() {
        let fake = Fake::new(&schema(true, None));
        let harness = fake.load(Some(policy())).unwrap();
        let (tapped, media) = output(
            harness
                .call(
                    "tap",
                    json!({"x": 3, "allow": ["x"], "cmd": "look", "policy": {}}),
                )
                .await,
        );
        assert_eq!(tapped["code"], 2);
        assert_eq!(tapped["stopped"]["reason"], "changed");
        assert_eq!(
            tapped["facts"]["request"],
            json!({"cmd": "tap", "x": 3, "allow": ["x"]})
        );
        assert!(media.is_empty());
        let (_, media) = output(harness.call("look", json!(null)).await);
        assert_eq!(media.len(), 1, "PNG, passed by name, reached the harness");
        harness.stop().await;

        let calls = fake.calls();
        let lines: Vec<_> = calls.iter().map(|(_, _, line)| line.as_str()).collect();
        let head = format!(
            "--dir {} --json --policy {} ",
            fake.session.display(),
            policy()
        );
        assert_eq!(lines[0], format!("{head}schema"));
        assert!(
            lines[1].starts_with(&format!("{head}request ")),
            "{}",
            lines[1]
        );
        assert_eq!(lines.last().unwrap(), &format!("{head}stop"));
        for (pwd, secret, line) in &calls {
            assert_eq!(Path::new(pwd), fake.workspace, "{line}");
            assert_eq!(secret, "", "{line} saw the credential");
        }
    }

    #[tokio::test]
    async fn a_harness_that_takes_a_policy_gets_one_always() {
        let fake = Fake::new(&schema(true, None));
        let harness = fake.load(None).unwrap();
        let _ = harness.call("tap", json!({"x": 1})).await;
        let (_, _, line) = fake.calls().pop().unwrap();
        assert!(line.contains(" --json --policy {} request "), "{line}");
    }

    #[tokio::test]
    async fn refusals_failures_and_slow_harnesses_are_errors() {
        let fake = Fake::new(&schema(true, None));
        let mut harness = fake.load(None).unwrap();
        assert_eq!(
            error(harness.call("tap", json!({"x": 64})).await),
            "refused: x is past 63"
        );
        assert_eq!(
            error(harness.call("tap", json!({"x": 8})).await),
            "the harness failed with code 1: no daemon"
        );
        assert!(error(harness.call("swipe", json!({})).await).contains("no operation named swipe"));
        assert!(error(harness.call("tap", json!(3)).await).contains("not an object"));
        let big = "a".repeat(MAX_REQUEST);
        assert!(error(harness.call("tap", json!({"x": 1, "y": big})).await).contains("bytes"));
        harness.timeout = Duration::from_millis(300);
        let started = std::time::Instant::now();
        assert!(error(harness.call("tap", json!({"x": 9})).await).contains("no reply"));
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    fn has(program: &str) -> bool {
        std::process::Command::new(program)
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    /// Whether a process holds the session's lock.
    fn held(session: &Path) -> bool {
        let file = File::open(session.join("sock.lock")).unwrap();
        let free = file.try_lock().is_ok();
        !free
    }

    #[tokio::test]
    async fn stop_waits_for_the_daemon_to_go() {
        if !has("flock") || !has("setsid") {
            return;
        }
        let fake = Fake::new(&schema(false, None));
        let harness = fake.load(None).unwrap();
        output(harness.call("hold", json!({})).await);
        assert!(held(&fake.session));
        assert!(holder(&fake.session.join("sock.lock")).is_some());
        harness.stop().await;
        assert!(!held(&fake.session));
        // Once only: neither another stop nor the drop runs it again.
        harness.stop().await;
        drop(harness);
        tokio::time::sleep(Duration::from_millis(200)).await;
        let stops = fake
            .calls()
            .iter()
            .filter(|(_, _, line)| line.ends_with(" stop"))
            .count();
        assert_eq!(stops, 1);
    }

    #[tokio::test]
    async fn stop_kills_a_daemon_that_stays() {
        if !has("flock") || !has("setsid") {
            return;
        }
        let fake = Fake::new(&schema(false, None));
        std::fs::write(fake.dir.path().join("stubborn"), "").unwrap();
        let harness = fake.load(None).unwrap();
        output(harness.call("hold", json!({})).await);
        let started = std::time::Instant::now();
        harness.stop().await;
        assert!(!held(&fake.session), "the daemon outlived stop");
        assert!(started.elapsed() < Duration::from_secs(8));
        // Its workspace can go now: nothing serves from it.
        remove_dir_all(&fake.workspace);
    }

    fn remove_dir_all(path: &Path) {
        std::fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn finds_who_holds_a_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sock.lock");
        let file = File::create(&path).unwrap();
        assert_eq!(holder(&path), None);
        file.lock().unwrap();
        assert_eq!(
            holder(&path),
            Some(i32::try_from(std::process::id()).unwrap())
        );
    }

    #[test]
    fn dropping_an_unstopped_harness_asks_its_session_to_end() {
        let fake = Fake::new(&schema(false, None));
        let harness = fake.load(None).unwrap();
        let copy = harness.clone();
        drop(harness);
        assert_eq!(fake.calls().len(), 1);
        drop(copy);
        for _ in 0..100 {
            if fake
                .calls()
                .iter()
                .any(|(_, _, line)| line.ends_with(" stop"))
            {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("the session was not stopped: {:?}", fake.calls());
    }

    #[test]
    fn passes_only_what_it_should() {
        let passed = ["CHROMIUM_BIN".to_owned()];
        for name in ["PATH", "HOME", "LC_TIME", "BOOTCLASSPATH", "CHROMIUM_BIN"] {
            assert!(passes(&name.into(), &passed), "{name}");
        }
        for name in [
            "MENSOR_TOKEN",
            "OPENAI_API_KEY",
            "SSH_AUTH_SOCK",
            "LD_PRELOAD",
            "PNG",
        ] {
            assert!(!passes(&name.into(), &passed), "{name}");
        }
    }

    /// A real harness, when `TTY_HARNESS_BIN` names one: it runs in the
    /// workspace, and stopping it leaves nothing serving.
    #[tokio::test]
    async fn drives_tty_harness() {
        let Some(program) = std::env::var_os("TTY_HARNESS_BIN") else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("work");
        std::fs::create_dir(&workspace).unwrap();
        let session = workspace.join(".harness").join("tty");
        let launch = Launch::new(Path::new(&program), &session, &workspace, &[]);
        let harness = Harness::load("tty", launch).unwrap();
        assert!(!harness.shared());
        let names: Vec<_> = harness
            .declare()
            .operations
            .into_iter()
            .map(|o| o.name)
            .collect();
        assert!(names.contains(&"start".to_owned()) && names.contains(&"run".to_owned()));
        let (started, _) = output(harness.call("start", json!({"argv": ["bash"]})).await);
        assert_eq!(started["code"], 0, "{started}");
        let (ran, _) = output(harness.call("run", json!({"line": "pwd"})).await);
        let view = ran["view"].as_str().unwrap();
        assert!(view.contains(workspace.to_str().unwrap()), "{view}");
        harness.stop().await;
        assert!(!session.join("sock").exists());
        assert!(!held(&session));
        remove_dir_all(&workspace);
    }
}
