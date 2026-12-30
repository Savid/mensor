//! A harness: a program that drives one environment and keeps the contract
//! in harness-kit's `HARNESS.md`. Its commands become the capability's
//! operations, and each call runs its client once.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use mensor_hand::{CallFuture, Capability};
use mensor_protocol::{CapabilityDecl, MAX_FRAME_BYTES, Media, OperationDecl, Reply};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::time::timeout;

/// How long a harness may take to print its schema and exit.
const SCHEMA_TIMEOUT: Duration = Duration::from_secs(10);

/// How long harness-kit's `stop` is given to end the daemon, as its
/// `--timeout`, in milliseconds.
const STOP_TIMEOUT_MS: u64 = 5000;

/// How long `stop` may run before it is killed: its timeout, the five
/// seconds harness-kit then waits for a killed daemon to go, and room to
/// start and answer.
const STOP_DEADLINE: Duration = Duration::from_secs(12);

/// The most bytes read of a harness's schema.
const MAX_SCHEMA: usize = 4 * 1024 * 1024;

/// The most bytes of a request line harness-kit's daemon reads: the
/// request, with the client's `,"policy":` and policy, and its newline.
const MAX_REQUEST: usize = 64 * 1024;

/// The most bytes of a reply read: as much as one message to the mind
/// carries. Past it the call fails rather than return part of a reply.
const MAX_REPLY: usize = MAX_FRAME_BYTES;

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
    /// How long `stop` may take.
    stop_deadline: Duration,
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
            stop_deadline: STOP_DEADLINE,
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

    /// The bytes the kit's client adds to a request line: `,"policy":`, the
    /// policy, and the newline.
    fn policy_len(&self) -> usize {
        self.policy.as_ref().map_or(1, |policy| {
            ",\"policy\":".len() + Value::Object(policy.clone()).to_string().len() + 1
        })
    }

    /// The program, asked to end its session: `stop --timeout MS`.
    fn stop_command(&self) -> std::process::Command {
        let mut command = self.std_command();
        command
            .arg("stop")
            .arg("--timeout")
            .arg(STOP_TIMEOUT_MS.to_string());
        command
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
        command
            .arg("schema")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let within = self.schema_timeout;
        let read = async move {
            let mut child = command
                .spawn()
                .map_err(|error| format!("it could not start: {error}"))?;
            let stdout = child.stdout.take().ok_or("its output could not be read")?;
            let stderr = child.stderr.take().ok_or("its errors could not be read")?;
            // Dropping the child on the deadline kills it.
            let ran = timeout(within, async move {
                let read = tokio::join!(bounded(stdout, MAX_SCHEMA), bounded(stderr, MAX_STDERR));
                (read, child.wait().await)
            })
            .await;
            let Ok((((bytes, cut), (said, _)), status)) = ran else {
                return Err(format!(
                    "it did not print its schema and exit within {} s",
                    within.as_secs()
                ));
            };
            let status = status.map_err(|error| format!("it could not be waited on: {error}"))?;
            if !status.success() {
                let said = String::from_utf8_lossy(&said);
                return Err(match said.trim() {
                    "" => format!("its schema command failed: {status}"),
                    said => format!("its schema command failed: {said}"),
                });
            }
            if cut {
                return Err(format!("its schema is more than {MAX_SCHEMA} bytes"));
            }
            serde_json::from_slice(&bytes)
                .map_err(|error| format!("its schema is not JSON: {error}"))
        };
        blocking(read)
            .unwrap_or_else(|| Err("its schema could not be read".into()))
            .map_err(|error| format!("{}: {error}", self.program.display()))
    }

    /// Asks harness-kit to end the session, with `stop --timeout 5000`,
    /// and says whether it made sure no daemon remains: exit 0. It is
    /// killed past twelve seconds. A failure is logged, never retried here:
    /// the kit knows its daemon, the hand does not.
    pub async fn stop(&self) -> bool {
        let session = self.session.display();
        let mut command = Command::from(self.stop_command());
        command.kill_on_drop(true);
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                tracing::warn!(%session, %error, "a harness's session could not be stopped");
                return false;
            }
        };
        // Dropping the child on the deadline kills it.
        match timeout(self.stop_deadline, child.wait()).await {
            Ok(Ok(status)) if status.success() => true,
            Ok(Ok(status)) => {
                tracing::warn!(%session, %status, "a harness could not make sure its session ended");
                false
            }
            Ok(Err(error)) => {
                tracing::warn!(%session, %error, "a harness's stop could not be waited on");
                false
            }
            Err(_) => {
                tracing::warn!(%session, "a harness did not stop its session in time");
                false
            }
        }
    }

    /// [`Launch::stop`], blocking for it: for a hand that is starting.
    #[must_use]
    pub fn stop_blocking(&self) -> bool {
        blocking(self.stop()).unwrap_or(false)
    }
}

/// Runs `work` to its end on a runtime of its own, on a thread of its own,
/// and blocks for it: the hand starts inside a runtime that cannot be
/// blocked on. None if it could not run.
fn blocking<T: Send>(work: impl Future<Output = T> + Send) -> Option<T> {
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .ok()
                    .map(|runtime| runtime.block_on(work))
            })
            .join()
            .ok()
            .flatten()
    })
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
/// The policy is the hand's: the daemon is started under it and keeps it.
/// A field the model sends is passed on as it is, but for `cmd` and
/// `policy`, which are the contract's.
///
/// A harness built is not yet its session's owner: a hand leaves alone a
/// session it never drove, such as a daemon another run left, whether it
/// fails to start, cannot reach its mind, or sits idle. The first request
/// sent through it makes the session the hand's, and whoever runs the
/// hand then [stops](Harness::stop) it as the hand ends, before the
/// hand's folders are removed. Dropping the last copy of a claimed harness that was not
/// stopped asks its session to end, and does not wait. mensor asks;
/// harness-kit ends the daemon and makes sure of it.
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
    /// The commands the harness keeps for whoever runs it.
    unoffered: Vec<String>,
    /// Whether two of its sessions act on the same thing.
    shared: bool,
    /// Whether the hand owns its session, having started.
    claimed: AtomicBool,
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
        let mut unoffered = Vec::new();
        for command in commands {
            let operation = operation(command).map_err(fail)?;
            if unoffered.contains(&operation.name)
                || operations.iter().any(|known| known.name == operation.name)
            {
                return Err(fail(format!(
                    "it lists the command {} twice",
                    operation.name
                )));
            }
            // The contract has only `false`; whatever else stands there, a
            // mind is not offered a command it may have to be kept from.
            if command.get("offered").is_some() {
                unoffered.push(operation.name);
            } else {
                operations.push(operation);
            }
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
                unoffered,
                shared,
                claimed: AtomicBool::new(false),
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

    /// Makes the hand its session's owner, as its first request does:
    /// [`Harness::stop`] and the last drop end the session from then on,
    /// and before it they leave it be. A hand whose session folder was made
    /// for it alone, such as a clone's, owns it from the start.
    pub fn claim(&self) {
        self.inner.claimed.store(true, Ordering::SeqCst);
    }

    /// Whether the hand has driven the session, and so owns it.
    #[must_use]
    pub fn claimed(&self) -> bool {
        self.inner.claimed.load(Ordering::SeqCst)
    }

    /// Ends the session the hand owns, once, as [`Launch::stop`] does, and
    /// says whether no daemon remains. A session the hand never sent a
    /// request through is not its own, and is left be: true.
    pub async fn stop(&self) -> bool {
        let inner = &self.inner;
        if !self.claimed() || inner.stopped.swap(true, Ordering::SeqCst) {
            return true;
        }
        inner.launch.stop().await
    }

    /// Whether the harness keeps the command `operation` for whoever runs it.
    #[must_use]
    pub fn keeps(&self, operation: &str) -> bool {
        self.inner.unoffered.iter().any(|kept| kept == operation)
    }

    /// Runs a command the harness keeps for whoever runs it, which no mind
    /// is offered or can call. Its input may be a secret: it reaches the
    /// harness on its standard input, never in a process's arguments.
    pub async fn call_kept(&self, operation: &str, input: Value) -> Reply {
        if self.keeps(operation) {
            self.run(operation, input, true).await
        } else {
            Reply::Error(format!(
                "{} keeps no command named {operation}",
                self.inner.name
            ))
        }
    }

    async fn run(&self, operation: &str, input: Value, secret: bool) -> Reply {
        let request = match request(operation, input) {
            Ok(request) => request,
            Err(error) => return Reply::Error(error),
        };
        let room = MAX_REQUEST.saturating_sub(self.inner.launch.policy_len());
        if request.len() >= room {
            return Reply::Error(format!(
                "the request is more than {room} bytes of JSON, the room the policy leaves"
            ));
        }
        // The first request makes the session the hand's, whether or not it
        // started the daemon: from here, the hand ends it.
        self.claim();
        let mut command = self.inner.launch.command();
        command
            .arg("request")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if secret {
            command.arg("-").stdin(Stdio::piped());
        } else {
            command.arg(&request);
        }
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => return Reply::Error(format!("the harness could not start: {error}")),
        };
        let stdin = child.stdin.take();
        let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
            return Reply::Error("the harness's output could not be read".into());
        };
        // Dropping this future drops the child, which kills it: the client,
        // never the daemon, which finishes the action it was given.
        let ran = timeout(self.timeout, async {
            if let Some(mut stdin) = stdin {
                // One that does not read it says why itself.
                let _ = stdin.write_all(request.as_bytes()).await;
            }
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
                self.run(&operation, input, false).await
            } else {
                Reply::Error(format!(
                    "{} has no operation named {operation}",
                    self.inner.name
                ))
            }
        })
    }
}

/// Stops each session the hand owns, at once, waits for them all, and
/// says whether every one ended.
pub async fn stop_all(harnesses: &[Harness]) -> bool {
    futures_util::future::join_all(harnesses.iter().map(Harness::stop))
        .await
        .into_iter()
        .all(|ended| ended)
}

impl Drop for Inner {
    /// Asks a session the hand owns and did not stop to end, without
    /// waiting: the client carries on if this process exits first. A
    /// session the hand never owned is left be.
    fn drop(&mut self) {
        if !*self.claimed.get_mut() || *self.stopped.get_mut() {
            return;
        }
        let mut stop = self.launch.stop_command();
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

    use super::*;

    /// A harness in a shell script. It answers `schema` from `schema.json`
    /// beside it, and `request` by printing back what it was given. Each
    /// time it runs it records, in `calls` beside it, the directory it ran
    /// in, the `SECRET` it was given and its command line. `hold` starts a
    /// stand-in daemon that holds the session's lock; `stop` ends it, and
    /// exits 0 once its lock is free, unless `stubborn` is beside it, and
    /// never answers if `hang` is.
    const FAKE: &str = r#"#!/bin/sh
here=$(dirname "$0")
printf '%s|%s|%s\n' "$PWD" "${SECRET-}" "$*" >> "$here/calls"
dir=$2
case "$*" in
  *" stop --timeout 5000")
    [ -e "$here/hang" ] && exec sleep 30
    [ -e "$here/stubborn" ] && exit 1
    [ -e "$dir/pid" ] || exit 0
    kill -- "-$(cat "$dir/pid")"
    # As harness-kit's stop does: exit 0 only once the daemon has gone.
    i=0
    until flock -n "$dir/sock.lock" true; do
      i=$((i + 1))
      [ "$i" -gt 100 ] && exit 1
      sleep 0.05
    done
    rm -f "$dir/pid"
    exit 0 ;;
esac
for last; do :; done
[ "$last" = - ] && last=$(cat)
case "$last" in
  schema)
    cat "$here/schema.json"
    [ -e "$here/linger" ] && exec sleep 30
    exit 0 ;;
  *'"cmd":"hold"'*)
    setsid sh -c 'echo $$ > "$1/pid"; exec flock "$1/sock.lock" sleep 300' _ "$dir" </dev/null >/dev/null 2>&1 &
    # Answer only once the daemon holds its lock, as a real one would.
    i=0
    while [ ! -s "$dir/pid" ] || flock -n "$dir/sock.lock" true; do
      i=$((i + 1))
      [ "$i" -gt 200 ] && exit 1
      sleep 0.02
    done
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
  *'"cmd":"tap'*)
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
                {"name": "tap-kept", "input": {"type": "object"}, "offered": false},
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

    /// Makes `path` an executable holding `contents`, written by another
    /// process: one this process wrote could still be open for writing in a
    /// child another test forked meanwhile, and could not run ("Text file
    /// busy").
    fn executable(path: &std::path::Path, contents: &str) {
        let source = path.with_extension("source");
        std::fs::write(&source, contents).unwrap();
        let installed = std::process::Command::new("install")
            .args(["-m", "755"])
            .arg(&source)
            .arg(path)
            .status()
            .unwrap();
        assert!(
            installed.success(),
            "{} could not be installed",
            path.display()
        );
    }

    impl Fake {
        fn new(schema: &Value) -> Self {
            // In /tmp, not TMPDIR: the session's socket must fit in 107 bytes.
            let dir = tempfile::tempdir_in("/tmp").unwrap();
            let program = dir.path().join("fake-harness");
            executable(&program, FAKE);
            std::fs::write(dir.path().join("schema.json"), schema.to_string()).unwrap();
            let workspace = dir.path().join("work");
            let session = dir.path().join("state").join("phone");
            std::fs::create_dir_all(&session).unwrap();
            std::fs::create_dir(&workspace).unwrap();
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
        json!({"deny": ["com.android.vending"]})
    }

    #[test]
    fn a_session_too_long_a_path_for_its_socket_is_refused() {
        let fake = Fake::new(&schema(false, None));
        let fits = |session: &Path| {
            let launch = Launch::with_env(&fake.program, session, &fake.workspace, &[], []);
            Harness::new("phone", launch, &schema(false, None)).map(|_| ())
        };
        let socket_fits = Path::new("/").join("s".repeat(94));
        assert_eq!(fits(&socket_fits), Ok(()));
        let error = fits(&socket_fits.join("s")).unwrap_err();
        assert!(error.contains("too long a path for a socket"), "{error}");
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
        // Offered in one place and kept in another, it would be both.
        let both = json!({"commands": [{"name": "a", "offered": false}, {"name": "a"}]});
        assert!(refused(both).contains("twice"));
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
        launch.schema_timeout = Duration::from_millis(100);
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
        assert!(harness.stop().await);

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
        assert_eq!(lines.last().unwrap(), &format!("{head}stop --timeout 5000"));
        for (pwd, secret, line) in &calls {
            assert_eq!(Path::new(pwd), fake.workspace, "{line}");
            assert_eq!(secret, "", "{line} saw the credential");
        }
    }

    #[tokio::test]
    async fn a_command_kept_from_the_mind_is_run_with_nothing_of_it_in_the_arguments() {
        let fake = Fake::new(&schema(true, None));
        let harness = fake.load(None).unwrap();
        let input = json!({"secret": "horse"});
        let refused = error(harness.call("tap-kept", input.clone()).await);
        assert!(refused.contains("no operation named"), "{refused}");
        let (tapped, _) = output(harness.call_kept("tap-kept", input).await);
        assert_eq!(tapped["facts"]["request"]["secret"], "horse");
        let (_, _, line) = fake.calls().pop().unwrap();
        assert!(line.ends_with(" request -"), "{line}");
        assert!(error(harness.call_kept("tap", json!({"x": 1})).await).contains("keeps no"));

        // What this does not understand is no leave to offer it.
        let mut odd = schema(true, None);
        odd["commands"][0]["offered"] = json!("no");
        assert!(Fake::new(&odd).load(None).unwrap().keeps("look"));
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
    async fn a_policy_takes_its_bytes_from_the_request_line() {
        let fake = Fake::new(&schema(true, None));
        let big = json!({"deny": ["a".repeat(MAX_REQUEST / 2)]});
        let harness = fake.load(Some(big)).unwrap();
        // Alone it would fit; beside the policy it does not.
        let most = "a".repeat(MAX_REQUEST * 3 / 4);
        let refused = error(harness.call("tap", json!({"x": 1, "y": most})).await);
        assert!(refused.contains("the room the policy leaves"), "{refused}");
        assert!(
            fake.calls()
                .iter()
                .all(|(_, _, line)| !line.contains(" request "))
        );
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
        let Ok(file) = std::fs::File::open(session.join("sock.lock")) else {
            return false;
        };
        let free = file.try_lock().is_ok();
        !free
    }

    fn stops(fake: &Fake) -> usize {
        fake.calls()
            .iter()
            .filter(|(_, _, line)| line.ends_with(" stop --timeout 5000"))
            .count()
    }

    #[tokio::test]
    async fn stop_ends_only_a_session_the_hand_drove_and_once() {
        assert!(
            has("flock") && has("setsid"),
            "the test needs util-linux's flock and setsid"
        );
        let fake = Fake::new(&schema(false, None));
        // A daemon another run left.
        let left = std::process::Command::new(&fake.program)
            .arg("--dir")
            .arg(&fake.session)
            .args(["--json", "request", r#"{"cmd":"hold"}"#])
            .stdout(Stdio::null())
            .status()
            .unwrap();
        assert!(left.success());
        assert!(held(&fake.session));
        // A hand that never drives it neither stops it nor drops it.
        let harness = fake.load(None).unwrap();
        assert!(!harness.claimed());
        assert!(harness.stop().await);
        drop(harness);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(stops(&fake), 0);
        assert!(held(&fake.session));
        // One that drives it owns it, and ends it once.
        let harness = fake.load(None).unwrap();
        let _ = harness.call("tap", json!({"x": 1})).await;
        assert!(harness.claimed());
        assert!(harness.stop().await);
        assert!(!held(&fake.session));
        assert!(harness.stop().await);
        drop(harness);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(stops(&fake), 1);
    }

    #[tokio::test]
    async fn a_stop_that_fails_or_hangs_says_so_in_time() {
        let fake = Fake::new(&schema(false, None));
        std::fs::write(fake.dir.path().join("stubborn"), "").unwrap();
        let harness = fake.load(None).unwrap();
        let _ = harness.call("tap", json!({"x": 1})).await;
        assert!(!harness.stop().await);
        assert_eq!(stops(&fake), 1);

        std::fs::write(fake.dir.path().join("hang"), "").unwrap();
        let mut launch = fake.launch();
        launch.stop_deadline = Duration::from_millis(300);
        let started = std::time::Instant::now();
        assert!(!launch.stop().await);
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn dropping_a_claimed_unstopped_harness_asks_its_session_to_end() {
        let fake = Fake::new(&schema(false, None));
        drop(fake.load(None).unwrap());
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(stops(&fake), 0, "an unclaimed session was stopped");
        let harness = fake.load(None).unwrap();
        // As its first request does.
        harness.claim();
        let copy = harness.clone();
        drop(harness);
        assert_eq!(stops(&fake), 0);
        drop(copy);
        for _ in 0..100 {
            if stops(&fake) == 1 {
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
}
