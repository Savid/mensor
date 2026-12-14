//! A harness: a program that drives one environment and keeps the contract
//! in harness-kit's `HARNESS.md`. Its commands become the capability's
//! operations, and each call runs its client once.

use std::collections::BTreeSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, mpsc};
use std::time::Duration;

use mensor_hand::{CallFuture, Capability};
use mensor_protocol::{CapabilityDecl, Media, OperationDecl, Reply};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::time::timeout;

/// How long a harness may take to print its schema.
const SCHEMA_TIMEOUT: Duration = Duration::from_secs(10);

/// The most bytes read of a harness's schema.
const MAX_SCHEMA: u64 = 4 * 1024 * 1024;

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

/// A harness, as a capability named for it.
///
/// It is read once, as the hand starts: `PROGRAM schema` lists its
/// commands, and each becomes an operation with the command's input
/// schema. A call runs `PROGRAM --dir DIR --json [--policy POLICY] request
/// '{"cmd": …}'`, which hands the request to the session's daemon,
/// starting it if none answers, and the reply comes back as the result:
/// its `media` as the result's images, the rest as its output.
///
/// The policy is the hand's, never the model's. The fields it names, and
/// those the harness's own `policy` schema names, are left out of every
/// operation's input; a call that sends one has it removed, and the
/// policy's value put in its place where the command takes that field.
/// The policy goes to the daemon with `--policy` when the harness's schema
/// says it takes one.
///
/// When the last copy of this capability is dropped, which is when its
/// hand ends, it runs `PROGRAM --dir DIR stop`, and does not wait for it.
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
    program: PathBuf,
    dir: PathBuf,
    policy: Option<Map<String, Value>>,
    /// Whether the harness takes `--policy`.
    takes_policy: bool,
    /// The fields the model may never set.
    withheld: BTreeSet<String>,
    operations: Vec<OperationDecl>,
    /// Each command's input fields, by operation, in the order of
    /// `operations`.
    fields: Vec<BTreeSet<String>>,
    hidden: Vec<String>,
}

impl Harness {
    /// Reads the harness `program` by running its `schema`, for a
    /// capability named `name` whose session lives in `dir`, with the
    /// hand's `policy`. It blocks while the harness prints its schema.
    ///
    /// # Errors
    ///
    /// Why the harness cannot be used, as [`Harness::schema`] and
    /// [`Harness::new`] say.
    pub fn load(
        name: &str,
        program: &Path,
        dir: &Path,
        policy: Option<Value>,
    ) -> Result<Self, String> {
        Self::new(name, program, dir, policy, &Self::schema(program)?)
    }

    /// What `program schema` prints. It blocks for at most ten seconds.
    ///
    /// # Errors
    ///
    /// Why it gave none: it did not start, failed, took too long, or
    /// printed no JSON.
    pub fn schema(program: &Path) -> Result<Value, String> {
        schema(program).map_err(|error| format!("{}: {error}", program.display()))
    }

    /// The harness `program`, which printed `schema`, as a capability
    /// named `name` whose session lives in `dir`, with the hand's `policy`.
    ///
    /// # Errors
    ///
    /// Why it cannot be used: its schema is not the contract's, the policy
    /// is not an object, or `dir` is too long a path for its socket.
    pub fn new(
        name: &str,
        program: &Path,
        dir: &Path,
        policy: Option<Value>,
        schema: &Value,
    ) -> Result<Self, String> {
        let policy = match policy {
            None => None,
            Some(Value::Object(policy)) => Some(policy),
            Some(_) => return Err(format!("the policy of harness {name} is not a JSON object")),
        };
        // A socket's path has at most 107 bytes on Linux.
        let socket = dir.join("sock");
        if socket.as_os_str().len() > 100 {
            return Err(format!(
                "harness {name}'s session directory {} is too long a path for a socket",
                dir.display()
            ));
        }
        Self::from_schema(name, program, dir, policy, schema)
            .map_err(|error| format!("harness {name} ({}): {error}", program.display()))
    }

    fn from_schema(
        name: &str,
        program: &Path,
        dir: &Path,
        policy: Option<Map<String, Value>>,
        schema: &Value,
    ) -> Result<Self, String> {
        let policy_schema = schema.get("policy");
        let takes_policy = policy_schema.is_some_and(Value::is_object);
        let mut withheld: BTreeSet<String> = policy_schema
            .and_then(|policy| policy.get("properties"))
            .and_then(Value::as_object)
            .map(|properties| properties.keys().cloned().collect())
            .unwrap_or_default();
        if let Some(policy) = &policy {
            withheld.extend(policy.keys().cloned());
        }
        let commands = schema
            .get("commands")
            .and_then(Value::as_array)
            .ok_or("its schema lists no commands")?;
        let mut operations = Vec::new();
        let mut fields = Vec::new();
        for command in commands {
            let (operation, its_fields) = operation(command, &withheld)?;
            if operations
                .iter()
                .any(|known: &OperationDecl| known.name == operation.name)
            {
                return Err(format!("it lists the command {} twice", operation.name));
            }
            operations.push(operation);
            fields.push(its_fields);
        }
        if operations.is_empty() {
            return Err("its schema lists no commands".into());
        }
        Ok(Self {
            inner: Arc::new(Inner {
                name: name.to_owned(),
                program: program.to_owned(),
                dir: dir.to_owned(),
                policy,
                takes_policy,
                withheld,
                operations,
                fields,
                hidden: Vec::new(),
            }),
            timeout: Duration::from_mins(11),
        })
    }

    /// Keeps these environment variables out of the harness, and so out of
    /// the daemon it starts and the environment it drives.
    #[must_use]
    pub fn hide(mut self, names: impl IntoIterator<Item = impl Into<String>>) -> Self {
        if let Some(inner) = Arc::get_mut(&mut self.inner) {
            inner.hidden.extend(names.into_iter().map(Into::into));
        }
        self
    }

    /// The request a call sends: the model's input with the policy's
    /// fields taken out, and the policy's values put in where the command
    /// takes them.
    fn request(&self, index: usize, input: Value) -> Result<Value, String> {
        let inner = &self.inner;
        let operation = &inner.operations[index];
        let mut request = match input {
            Value::Object(input) => input,
            Value::Null => Map::new(),
            _ => return Err(format!("{}'s input is not an object", operation.name)),
        };
        request.retain(|field, _| !inner.withheld.contains(field) && field != "cmd");
        if let Some(policy) = &inner.policy {
            for (field, value) in policy {
                if inner.fields[index].contains(field) {
                    request.insert(field.clone(), value.clone());
                }
            }
        }
        request.insert("cmd".into(), Value::String(operation.name.clone()));
        Ok(Value::Object(request))
    }

    fn client(&self) -> Command {
        let inner = &self.inner;
        let mut command = Command::new(&inner.program);
        command.arg("--dir").arg(&inner.dir).arg("--json");
        if inner.takes_policy
            && let Some(policy) = &inner.policy
        {
            command
                .arg("--policy")
                .arg(Value::Object(policy.clone()).to_string());
        }
        for name in &inner.hidden {
            command.env_remove(name);
        }
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        command
    }

    async fn run(&self, index: usize, input: Value) -> Reply {
        let request = match self.request(index, input) {
            Ok(request) => request.to_string(),
            Err(error) => return Reply::Error(error),
        };
        if request.len() > MAX_REQUEST {
            return Reply::Error(format!(
                "the request is more than {MAX_REQUEST} bytes of JSON"
            ));
        }
        let mut command = self.client();
        command.arg("request").arg(request);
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

/// The operation a command of the harness's schema becomes, and its input
/// fields, with the `withheld` ones left out of its schema.
fn operation(
    command: &Value,
    withheld: &BTreeSet<String>,
) -> Result<(OperationDecl, BTreeSet<String>), String> {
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
    let mut input = command
        .get("input")
        .cloned()
        .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
    if !input.is_object() {
        return Err(format!("the command {name}'s input is not a schema"));
    }
    let fields: BTreeSet<String> = input
        .get("properties")
        .and_then(Value::as_object)
        .map(|properties| properties.keys().cloned().collect())
        .unwrap_or_default();
    // The mind gives every tool a `hand` of its own, and refuses a hand
    // with an operation that takes one.
    if fields.contains("hand") && !withheld.contains("hand") {
        return Err(format!(
            "the command {name} takes a field named hand, which the mind uses"
        ));
    }
    if let Some(properties) = input.get_mut("properties").and_then(Value::as_object_mut) {
        properties.retain(|field, _| !withheld.contains(field));
    }
    if let Some(required) = input.get_mut("required").and_then(Value::as_array_mut) {
        required.retain(|field| field.as_str().is_none_or(|field| !withheld.contains(field)));
    }
    let operation = OperationDecl {
        name: name.to_owned(),
        description,
        input,
    };
    Ok((operation, fields))
}

/// The harness's schema: what `PROGRAM schema` prints.
fn schema(program: &Path) -> Result<Value, String> {
    let mut child = std::process::Command::new(program)
        .arg("schema")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("it could not start: {error}"))?;
    let mut stdout = child.stdout.take().ok_or("its output could not be read")?;
    let (sent, read) = mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let result = (&mut stdout)
            .take(MAX_SCHEMA + 1)
            .read_to_end(&mut bytes)
            .map(|_| bytes);
        let _ = sent.send(result);
    });
    let bytes = match read.recv_timeout(SCHEMA_TIMEOUT) {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(error)) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("its schema could not be read: {error}"));
        }
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!(
                "it printed no schema within {} s",
                SCHEMA_TIMEOUT.as_secs()
            ));
        }
    };
    let status = child
        .wait()
        .map_err(|error| format!("it could not be waited on: {error}"))?;
    if !status.success() {
        return Err(format!("its schema command failed: {status}"));
    }
    if bytes.len() as u64 > MAX_SCHEMA {
        return Err(format!("its schema is more than {MAX_SCHEMA} bytes"));
    }
    serde_json::from_slice(&bytes).map_err(|error| format!("its schema is not JSON: {error}"))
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
        let index = self
            .inner
            .operations
            .iter()
            .position(|known| known.name == operation);
        let operation = operation.to_owned();
        Box::pin(async move {
            match index {
                Some(index) => self.run(index, input).await,
                None => Reply::Error(format!(
                    "{} has no operation named {operation}",
                    self.inner.name
                )),
            }
        })
    }
}

impl Drop for Inner {
    /// Ends the session, without waiting: the client carries on if this
    /// process exits first.
    fn drop(&mut self) {
        let mut stop = std::process::Command::new(&self.program);
        stop.arg("--dir")
            .arg(&self.dir)
            .arg("stop")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        for name in &self.hidden {
            stop.env_remove(name);
        }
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

    /// A harness in a shell script. It answers `schema` with two commands,
    /// and `request` by printing back what it was given, and records each
    /// command line it ran with.
    const FAKE: &str = r#"#!/bin/sh
here=$(dirname "$0")
printf '%s\n' "$*" >> "$here/calls"
for last; do :; done
case "$*" in
  schema) cat "$here/schema.json"; exit 0 ;;
  *" stop") exit 0 ;;
esac
case "$last" in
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

    fn schema_with(policy: bool) -> Value {
        let mut schema = json!({
            "harness": "fake",
            "commands": [
                {"name": "look", "description": "Look.", "input": {
                    "type": "object", "additionalProperties": false,
                    "properties": {"deny": {"type": "array"}}}},
                {"name": "tap", "description": "Tap.", "input": {
                    "type": "object", "additionalProperties": false,
                    "properties": {
                        "x": {"type": "integer"},
                        "allow": {"type": "array"},
                        "deny": {"type": "array"},
                    },
                    "required": ["x", "allow"]}},
            ],
        });
        if policy {
            schema["policy"] = json!({"type": "object", "properties": {
                "allow": {"type": "array"}, "deny": {"type": "array"}}});
        }
        schema
    }

    fn fake(policy: bool) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("fake-harness");
        std::fs::write(&program, FAKE).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(
            dir.path().join("schema.json"),
            schema_with(policy).to_string(),
        )
        .unwrap();
        (dir, program)
    }

    fn calls(dir: &tempfile::TempDir) -> Vec<String> {
        std::fs::read_to_string(dir.path().join("calls"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn output(reply: Reply) -> (Value, Vec<Media>) {
        match reply {
            Reply::Output(output) => (output, Vec::new()),
            Reply::Shown { output, media } => (output, media),
            Reply::Error(error) => panic!("the call failed: {error}"),
        }
    }

    fn policy() -> Value {
        json!({"allow": ["com.android.settings"], "deny": ["com.android.vending"]})
    }

    #[test]
    fn declares_each_command_with_the_policy_left_out() {
        let (dir, program) = fake(true);
        let harness = Harness::load("phone", &program, &dir.path().join("s"), None).unwrap();
        let declared = harness.declare();
        assert_eq!(declared.name, "phone");
        let names: Vec<_> = declared
            .operations
            .iter()
            .map(|o| o.name.as_str())
            .collect();
        assert_eq!(names, ["look", "tap"]);
        let tap = &declared.operations[1];
        assert_eq!(tap.description, "Tap.");
        assert_eq!(tap.input["properties"], json!({"x": {"type": "integer"}}));
        assert_eq!(tap.input["required"], json!(["x"]));
        assert_eq!(calls(&dir), ["schema"]);
    }

    #[test]
    fn without_a_policy_schema_withholds_what_the_hand_sets() {
        let (dir, program) = fake(false);
        let harness = Harness::load(
            "phone",
            &program,
            &dir.path().join("s"),
            Some(json!({"allow": []})),
        )
        .unwrap();
        let tap = &harness.declare().operations[1];
        assert_eq!(
            tap.input["properties"],
            json!({"x": {"type": "integer"}, "deny": {"type": "array"}})
        );
        assert!(!harness.inner.takes_policy);
    }

    #[test]
    fn refuses_a_harness_that_breaks_the_contract() {
        let (dir, program) = fake(true);
        let session = dir.path().join("s");
        assert!(Harness::load("phone", &program, &session, Some(json!([1]))).is_err());
        let refused = |schema: Value| {
            std::fs::write(dir.path().join("schema.json"), schema.to_string()).unwrap();
            Harness::load("phone", &program, &session, None).unwrap_err()
        };
        assert!(refused(json!({})).contains("no commands"));
        assert!(refused(json!({"commands": []})).contains("no commands"));
        assert!(refused(json!({"commands": [{"name": "a b"}]})).contains("cannot name a tool"));
        assert!(refused(json!({"commands": [{"name": "a"}, {"name": "a"}]})).contains("twice"));
        let hand = json!({"commands": [{"name": "a", "input": {"properties": {"hand": {}}}}]});
        assert!(refused(hand).contains("named hand"));
        let missing = Harness::load("phone", &dir.path().join("none"), &session, None);
        assert!(missing.unwrap_err().contains("could not start"));
    }

    #[tokio::test]
    async fn a_call_runs_the_client_with_the_policy_and_returns_the_reply() {
        let (dir, program) = fake(true);
        let session = dir.path().join("s");
        let harness = Harness::load("phone", &program, &session, Some(policy())).unwrap();
        let (output, _) = output(
            harness
                .call(
                    "tap",
                    json!({"x": 3, "allow": ["everything"], "cmd": "look"}),
                )
                .await,
        );
        assert_eq!(output["code"], 2);
        assert_eq!(output["stopped"]["reason"], "changed");
        let sent = &output["facts"]["request"];
        assert_eq!(sent["cmd"], "tap");
        assert_eq!(sent["x"], 3);
        assert_eq!(sent["allow"], json!(["com.android.settings"]));
        assert_eq!(sent["deny"], json!(["com.android.vending"]));
        let call = calls(&dir).pop().unwrap();
        let expected = format!(
            "--dir {} --json --policy {} request ",
            session.display(),
            policy()
        );
        assert!(call.starts_with(&expected), "{call}");
    }

    #[tokio::test]
    async fn a_command_without_the_policy_field_gets_none_of_it() {
        let (_dir, program) = fake(true);
        let harness =
            Harness::load("phone", &program, Path::new("/nonexistent"), Some(policy())).unwrap();
        let (output, media) = output(harness.call("look", json!({})).await);
        assert_eq!(
            output["facts"]["request"],
            json!({"cmd": "look", "deny": ["com.android.vending"]})
        );
        assert!(output.get("media").is_none());
        assert_eq!(media.len(), 1);
        assert_eq!(media[0].media_type, "image/png");
    }

    #[tokio::test]
    async fn refusals_failures_and_slow_harnesses_are_errors() {
        let (_dir, program) = fake(true);
        let mut harness = Harness::load("phone", &program, Path::new("/x"), None).unwrap();
        let error = |reply: Reply| match reply {
            Reply::Error(error) => error,
            other => panic!("expected an error, got {other:?}"),
        };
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

    #[test]
    fn hidden_variables_never_reach_the_harness() {
        let (_dir, program) = fake(true);
        let harness = Harness::load("phone", &program, Path::new("/x"), None)
            .unwrap()
            .hide(["SECRET"]);
        let client = harness.client();
        let envs: Vec<_> = client.as_std().get_envs().collect();
        assert_eq!(envs, [(std::ffi::OsStr::new("SECRET"), None)]);
    }

    #[test]
    fn dropping_the_last_copy_stops_the_session() {
        let (dir, program) = fake(true);
        let session = dir.path().join("s");
        let harness = Harness::load("phone", &program, &session, None).unwrap();
        let copy = harness.clone();
        drop(harness);
        assert_eq!(calls(&dir), ["schema"]);
        drop(copy);
        let stop = format!("--dir {} stop", session.display());
        for _ in 0..100 {
            if calls(&dir).contains(&stop) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("the session was not stopped: {:?}", calls(&dir));
    }

    /// A real harness, when `TTY_HARNESS_BIN` names one.
    #[tokio::test]
    async fn drives_tty_harness() {
        let Some(program) = std::env::var_os("TTY_HARNESS_BIN") else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("tty");
        let harness = Harness::load("tty", Path::new(&program), &session, None).unwrap();
        let names: Vec<_> = harness
            .declare()
            .operations
            .into_iter()
            .map(|o| o.name)
            .collect();
        assert!(names.contains(&"start".to_owned()) && names.contains(&"run".to_owned()));
        let (started, _) = output(harness.call("start", json!({"argv": ["bash"]})).await);
        assert_eq!(started["code"], 0, "{started}");
        let (ran, _) = output(harness.call("run", json!({"line": "echo $((6*7))"})).await);
        assert!(ran["view"].as_str().unwrap().contains("42"), "{ran}");
        drop(harness);
        for _ in 0..100 {
            if !session.join("sock").exists() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("the session's daemon was not stopped");
    }
}
