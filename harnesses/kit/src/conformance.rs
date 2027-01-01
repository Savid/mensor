//! Checks a harness binary against the contract: its schema bounds every input, the daemon refuses what breaks the
//! schema, every reply has the contract's shape and the code its reason gives, the session is private, `stop` is
//! idempotent, and the startup policy is declared and held to: a request with another is refused.
//! `harness-kit-conformance <binary>` runs it; a harness's tests can call [`check`].

use std::io::{BufRead, BufReader, Read as _, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{Map, Value, json};

use crate::daemon::Paths;
use crate::reply::{MEDIA_MAX, Reason, Reply, TRACE_EVENTS, TRACE_TEXT};

/// Longest one run of the harness may take.
const RUN_TIMEOUT: Duration = Duration::from_mins(1);

/// What the check found: each check's name, with why it failed if it did.
#[derive(Debug, Default)]
pub struct Report {
    /// Each check's name, and why it failed if it did.
    pub results: Vec<(String, Result<(), String>)>,
}

impl Report {
    fn record(&mut self, name: impl Into<String>, result: Result<(), String>) {
        self.results.push((name.into(), result));
    }

    /// Whether every check passed.
    pub fn passed(&self) -> bool {
        self.results.iter().all(|(_, r)| r.is_ok())
    }

    /// Each failed check as `name: why`.
    pub fn failures(&self) -> Vec<String> {
        self.results
            .iter()
            .filter_map(|(name, r)| r.as_ref().err().map(|why| format!("{name}: {why}")))
            .collect()
    }
}

struct Ran {
    code: i32,
    stdout: String,
}

fn run(bin: &Path, args: &[&str]) -> Result<Ran, String> {
    run_with(bin, args, Stdio::null())
}

fn run_with(bin: &Path, args: &[&str], stdin: Stdio) -> Result<Ran, String> {
    let mut child = Command::new(bin)
        .args(args)
        .stdin(stdin)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("cannot run {}: {e}", bin.display()))?;
    // Read as it comes: where a user has many pipes open, one holds as little as 8 KiB, and a schema is longer.
    let said = child.stdout.take().map(|mut stdout| {
        std::thread::spawn(move || {
            let mut said = Vec::new();
            stdout.read_to_end(&mut said).map(|_| said)
        })
    });
    let deadline = Instant::now() + RUN_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            Ok(None) => {
                let _ = child.kill();
                return Err(format!(
                    "{args:?} did not finish within {} s",
                    RUN_TIMEOUT.as_secs()
                ));
            }
            Err(e) => return Err(e.to_string()),
        }
    };
    let said = said
        .and_then(|said| said.join().ok())
        .unwrap_or_else(|| Ok(Vec::new()));
    let said = said.map_err(|e| format!("what {args:?} said: {e}"))?;
    Ok(Ran {
        code: status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&said).into_owned(),
    })
}

/// Checks a reply object's shape and that its code is its reason's.
pub fn envelope(value: &Value) -> Result<Reply, String> {
    let reply: Reply =
        serde_json::from_value(value.clone()).map_err(|e| format!("not a reply: {e}"))?;
    if reply.code != reply.stopped.reason.code() {
        return Err(format!(
            "code {} is not {}'s {}",
            reply.code,
            reply.stopped.reason.name(),
            reply.stopped.reason.code()
        ));
    }
    if reply.trace.len() > TRACE_EVENTS || reply.trace.iter().any(|e| e.text.len() > TRACE_TEXT) {
        return Err("the trace is over its bounds".to_owned());
    }
    if reply.media.len() > MEDIA_MAX {
        return Err("more images than a reply may carry".to_owned());
    }
    if let Some(problem) = reply.media.iter().find_map(crate::Media::problem) {
        return Err(problem);
    }
    Ok(reply)
}

/// Why a property's schema leaves it unbounded, if it does.
fn unbounded(name: &str, s: &Value) -> Option<String> {
    let has = |k: &str| s.get(k).is_some();
    match s.get("type").and_then(Value::as_str) {
        Some("integer") if !(has("minimum") && has("maximum")) => {
            Some(format!("{name} has no minimum or maximum"))
        }
        Some("string") if !(has("maxLength") || has("enum")) => {
            Some(format!("{name} has no maxLength"))
        }
        Some("array") if !has("maxItems") => Some(format!("{name} has no maxItems")),
        Some("array") => s
            .get("items")
            .and_then(|i| unbounded(&format!("{name}[]"), i)),
        Some("object") if s.get("additionalProperties") != Some(&Value::Bool(false)) => {
            Some(format!("{name} is not a closed object"))
        }
        Some("object") => s
            .get("properties")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
            .find_map(|(p, ps)| unbounded(&format!("{name}.{p}"), ps)),
        Some("integer" | "string" | "boolean") => None,
        other => Some(format!(
            "{name} has type {other:?}, which the contract does not bound"
        )),
    }
}

/// The smallest value a property's schema accepts.
fn smallest(s: &Value) -> Value {
    let n = |k: &str| s.get(k).and_then(Value::as_u64).unwrap_or(0);
    let len = |k: &str| usize::try_from(n(k)).unwrap_or(usize::MAX);
    match s.get("type").and_then(Value::as_str) {
        Some("integer") => json!(n("minimum")),
        Some("string") => match s
            .get("enum")
            .and_then(Value::as_array)
            .and_then(|e| e.first())
        {
            Some(word) => word.clone(),
            None => json!("a".repeat(len("minLength"))),
        },
        Some("array") => json!(vec![
            smallest(s.get("items").unwrap_or(&Value::Null));
            len("minItems").max(1)
        ]),
        Some("boolean") => json!(false),
        // Its required fields, each at its smallest.
        Some("object") => {
            let props = s.get("properties").cloned().unwrap_or_default();
            let required = s.get("required").and_then(Value::as_array).cloned();
            Value::Object(
                required
                    .into_iter()
                    .flatten()
                    .filter_map(|r| r.as_str().map(str::to_owned))
                    .map(|r| {
                        let v = smallest(&props[r.as_str()]);
                        (r, v)
                    })
                    .collect(),
            )
        }
        _ => Value::Null,
    }
}

/// A value just past a property's bounds.
fn past(s: &Value) -> Value {
    let n = |k: &str| s.get(k).and_then(Value::as_u64).unwrap_or(0);
    let len = |k: &str| usize::try_from(n(k)).unwrap_or(usize::MAX);
    match s.get("type").and_then(Value::as_str) {
        Some("integer") => json!(n("maximum").saturating_add(1)),
        Some("string") if s.get("enum").is_some() => json!("not-one-of-the-words"),
        Some("string") => json!("a".repeat(len("maxLength").saturating_add(1))),
        Some("array") => {
            json!(vec![
                smallest(s.get("items").unwrap_or(&Value::Null));
                len("maxItems").saturating_add(1)
            ])
        }
        _ => json!({"not": "a value"}),
    }
}

/// What is wrong with a command as the schema lists it, if anything is.
fn command_shape(command: &Value) -> Result<(), String> {
    let name = command["name"].as_str().unwrap_or("?");
    let input = &command["input"];
    if input["type"] != "object" || input["additionalProperties"] != false {
        return Err("its input is not a closed object".to_owned());
    }
    if input["properties"].get("cmd").is_some() {
        return Err("a field is named cmd, which the request uses for the command".to_owned());
    }
    if input["properties"].get("policy").is_some() {
        return Err(
            "a field is named policy, which the request uses for the startup policy".to_owned(),
        );
    }
    if ["request", "schema", "serve", "daemon"].contains(&name) {
        return Err("the command line has a command of its own of this name".to_owned());
    }
    if command["description"].as_str().is_none_or(str::is_empty) {
        return Err("no description".to_owned());
    }
    if command
        .get("offered")
        .is_some_and(|offered| *offered != false)
    {
        return Err("its offered is not false, the only one there is".to_owned());
    }
    input["properties"]
        .as_object()
        .into_iter()
        .flatten()
        .find_map(|(p, s)| unbounded(p, s))
        .map_or(Ok(()), Err)
}

/// Whether the schema's policy, if it has one, is a closed, bounded object that needs no field.
fn policy_shape(policy: &Value) -> Result<(), String> {
    let Some(props) = policy["properties"].as_object() else {
        return Err("it has no properties".to_owned());
    };
    if policy["type"] != "object" || policy["additionalProperties"] != false {
        return Err("it is not a closed object".to_owned());
    }
    if let Some(field) = policy["required"].as_array().and_then(|r| r.first()) {
        return Err(format!(
            "it requires {field}, and a daemon started with no policy has none"
        ));
    }
    props
        .iter()
        .find_map(|(p, s)| unbounded(p, s))
        .map_or(Ok(()), Err)
}

/// A valid policy other than `{}`, which the check starts its daemon with: one field at its smallest.
fn other_policy(policy: &Value) -> Option<Value> {
    let (name, s) = policy["properties"].as_object()?.iter().next()?;
    Some(json!({name: smallest(s)}))
}

/// Sends one request line straight to the daemon's socket and returns its reply object.
fn send(paths: &Paths, request: &Value) -> Result<Value, String> {
    let stream = crate::system::dial(paths).map_err(|e| format!("cannot connect: {e}"))?;
    stream
        .set_read_timeout(Some(RUN_TIMEOUT))
        .map_err(|e| e.to_string())?;
    let mut line = request.to_string();
    line.push('\n');
    (&stream)
        .write_all(line.as_bytes())
        .map_err(|e| e.to_string())?;
    let mut reply = String::new();
    BufReader::new(&stream)
        .read_line(&mut reply)
        .map_err(|e| e.to_string())?;
    serde_json::from_str(&reply).map_err(|e| format!("the reply is not JSON: {e}"))
}

/// That the reply refuses, saying `why`.
fn expect_refused_for(reply: Result<Value, String>, why: &str) -> Result<(), String> {
    let reply = envelope(&reply?)?;
    match reply.stopped.reason {
        Reason::Refused if reply.stopped.detail.contains(why) => Ok(()),
        other => Err(format!(
            "answered {} ({}), not refused for {why:?}",
            other.name(),
            reply.stopped.detail
        )),
    }
}

fn expect_refused(reply: Result<Value, String>) -> Result<(), String> {
    let reply = envelope(&reply?)?;
    match reply.stopped.reason {
        Reason::Refused => Ok(()),
        other => Err(format!(
            "answered {} ({}), not refused",
            other.name(),
            reply.stopped.detail
        )),
    }
}

/// Checks the harness binary `bin`, with its sessions under a new directory in /tmp: not TMPDIR, which may be too long
/// a path for a session's socket.
pub fn check(bin: &Path) -> Report {
    static RUNS: AtomicU64 = AtomicU64::new(0);
    let mut report = Report::default();
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let root = std::path::Path::new("/tmp").join(format!(
        "harness-conformance-{}-{nanos}-{}",
        std::process::id(),
        RUNS.fetch_add(1, Ordering::Relaxed)
    ));
    check_in(bin, &root, &mut report);
    let _ = std::fs::remove_dir_all(&root);
    report
}

#[expect(
    clippy::too_many_lines,
    reason = "a flat run of independent checks, one after another"
)]
fn check_in(bin: &Path, root: &Path, report: &mut Report) {
    let schema = match run(bin, &["schema"]).and_then(|ran| {
        if ran.code != 0 {
            return Err(format!("schema exited {}", ran.code));
        }
        serde_json::from_str::<Value>(&ran.stdout).map_err(|e| format!("schema is not JSON: {e}"))
    }) {
        Ok(schema) => schema,
        Err(why) => return report.record("schema", Err(why)),
    };
    let commands: Vec<Value> = schema["commands"].as_array().cloned().unwrap_or_default();
    report.record(
        "schema names the harness, its version and commands",
        match (
            schema["harness"].as_str(),
            schema["version"].as_str(),
            commands.is_empty(),
        ) {
            (Some(_), Some(_), false) => Ok(()),
            _ => Err("harness, version or commands missing".to_owned()),
        },
    );
    report.record(
        "schema says what sessions share",
        match schema["sessions"].as_str() {
            Some("independent" | "shared") => Ok(()),
            Some(other) => Err(format!("sessions is {other:?}, not independent or shared")),
            None => Err("no sessions".to_owned()),
        },
    );
    report.record(
        "schema has stop",
        if commands.iter().any(|c| c["name"] == "stop") {
            Ok(())
        } else {
            Err("no stop".to_owned())
        },
    );
    for c in &commands {
        let name = c["name"].as_str().unwrap_or("?");
        report.record(
            format!("{name}: input is closed, described and bounded"),
            command_shape(c),
        );
    }

    let policy = schema
        .get("policy")
        .filter(|p| p.as_object().is_some_and(|o| !o.is_empty()));
    report.record(
        "the policy is in the schema: closed and bounded",
        policy.map_or(Ok(()), policy_shape),
    );
    let other = policy.and_then(other_policy);

    let dir = root.join("session");
    let dir_arg = dir.to_string_lossy().into_owned();
    let paths = Paths::new(&dir);
    // A command whose input needs nothing starts the daemon without asking it to act on anything.
    let probe = commands.iter().find(|c| {
        c["name"] != "stop" && c["input"]["required"].as_array().is_none_or(Vec::is_empty)
    });
    let Some(probe) = probe else {
        return report.record(
            "a command with no required input to start the daemon",
            Err("none".to_owned()),
        );
    };
    let probe_name = probe["name"].as_str().unwrap_or("?").to_owned();
    let request = json!({"cmd": probe_name}).to_string();
    let mut start = vec!["--dir", &dir_arg, "--json"];
    if policy.is_some() {
        start.extend(["--policy", "{}"]);
    }
    start.extend(["request", &request]);
    let given = match run(bin, &start) {
        Ok(ran) => {
            let shaped = serde_json::from_str::<Value>(&ran.stdout)
                .map_err(|e| format!("not JSON: {e}"))
                .and_then(|v| envelope(&v))
                .and_then(|reply| {
                    if reply.code == ran.code {
                        Ok(())
                    } else {
                        Err(format!(
                            "exited {} but the reply's code is {}",
                            ran.code, reply.code
                        ))
                    }
                });
            report.record(
                format!("{probe_name}: the reply has the contract's shape and exit code"),
                shaped,
            );
            ran.code
        }
        Err(why) => return report.record(format!("{probe_name} runs"), Err(why)),
    };
    let asked = root.join("request");
    let piped = std::fs::write(&asked, &request)
        .and_then(|()| std::fs::File::open(&asked))
        .map_err(|e| e.to_string())
        .and_then(|asked| {
            let args = ["--dir", &dir_arg, "--json", "request", "-"];
            let ran = run_with(bin, &args, asked.into())?;
            let reply =
                serde_json::from_str::<Value>(&ran.stdout).map_err(|e| format!("not JSON: {e}"))?;
            // One that was not read is refused.
            let refused =
                [given, envelope(&reply)?.code].map(|code| code == Reason::Refused.code());
            if refused[0] == refused[1] {
                Ok(())
            } else {
                Err(format!("exited {}, and {given} as an argument", ran.code))
            }
        });
    report.record("a request is read from standard input", piped);
    report.record(
        "an unknown command is refused",
        expect_refused(send(&paths, &json!({"cmd": "no-such-command"}))),
    );

    let mismatch = crate::policy::MISMATCH;
    report.record(
        "a request with another policy is refused",
        expect_refused_for(
            send(
                &paths,
                &json!({"cmd": probe_name, "policy": {"no_such_policy": 1}}),
            ),
            mismatch,
        ),
    );
    if let Some(other) = &other {
        let other_arg = other.to_string();
        let ran = run(
            bin,
            &[
                "--dir", &dir_arg, "--json", "--policy", &other_arg, "request", &request,
            ],
        );
        report.record(
            "a client with another policy is refused, exit 64",
            ran.and_then(|ran| {
                let reply = serde_json::from_str::<Value>(&ran.stdout)
                    .map_err(|e| format!("not JSON: {e}"));
                match (ran.code, expect_refused_for(reply, mismatch)) {
                    (64, Ok(())) => Ok(()),
                    (code, result) => Err(format!("exited {code}: {result:?}")),
                }
            }),
        );
    }
    let held = |reply: Result<Value, String>| {
        let reply = envelope(&reply?)?;
        if reply.stopped.detail.contains(mismatch) {
            Err("refused as another policy".to_owned())
        } else {
            Ok(())
        }
    };
    report.record(
        "a request without a policy takes the daemon's",
        held(send(&paths, &json!({"cmd": probe_name}))),
    );
    report.record(
        "a request with the daemon's policy is taken",
        held(send(&paths, &json!({"cmd": probe_name, "policy": {}}))),
    );
    for c in &commands {
        let name = c["name"].as_str().unwrap_or("?");
        let props = c["input"]["properties"]
            .as_object()
            .cloned()
            .unwrap_or_default();
        let required: Vec<&str> = c["input"]["required"]
            .as_array()
            .map(|r| r.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let mut base = Map::new();
        base.insert("cmd".to_owned(), json!(name));
        for r in &required {
            if let Some(s) = props.get(*r) {
                base.insert((*r).to_owned(), smallest(s));
            }
        }
        let mut unknown = base.clone();
        unknown.insert("no_such_field".to_owned(), json!(1));
        report.record(
            format!("{name}: an unknown field is refused"),
            expect_refused(send(&paths, &Value::Object(unknown))),
        );
        for (p, s) in &props {
            let mut over = base.clone();
            over.insert(p.clone(), past(s));
            report.record(
                format!("{name}: {p} past its bounds is refused"),
                expect_refused(send(&paths, &Value::Object(over))),
            );
        }
        if let Some(r) = required.first() {
            let mut missing = base.clone();
            missing.remove(*r);
            report.record(
                format!("{name}: missing {r} is refused"),
                expect_refused(send(&paths, &Value::Object(missing))),
            );
        }
    }

    let stop = |report: &mut Report, what: &str, want: &str, policy: Option<&str>| {
        let mut args = vec!["--dir", &dir_arg, "--json"];
        if let Some(policy) = policy {
            args.extend(["--policy", policy]);
        }
        args.push("stop");
        let result = run(bin, &args).and_then(|ran| {
            let reply = serde_json::from_str::<Value>(&ran.stdout)
                .map_err(|e| format!("not JSON: {e}"))
                .and_then(|v| envelope(&v))?;
            match (ran.code, reply.stopped.detail.contains(want)) {
                (0, true) => Ok(()),
                (code, _) => Err(format!("exited {code}: {}", reply.stopped.detail)),
            }
        });
        report.record(what.to_owned(), result);
    };
    let other_arg = other.as_ref().map(Value::to_string);
    stop(
        report,
        "stop ends the session, whatever the policy given",
        "",
        other_arg.as_deref(),
    );
    report.record(
        "stop removes the socket, its lock and the daemon's record",
        match ["sock", "sock.lock", "daemon.json"]
            .into_iter()
            .find(|f| dir.join(f).exists())
        {
            Some(left) => Err(format!("{left} is still there")),
            None => Ok(()),
        },
    );
    stop(
        report,
        "stop again finds no daemon and exits 0",
        "no daemon is running",
        None,
    );
}

/// The binary to check, from the command line, or the usage message.
pub fn binary_from_args(args: &[String]) -> Result<PathBuf, String> {
    match args {
        [bin] => Ok(PathBuf::from(bin)),
        _ => Err("usage: harness-kit-conformance <harness-binary>".to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_program_that_says_more_than_a_pipe_holds_ends() {
        let much = ["-c", "head -c 200000 /dev/zero"];
        let ran = run(Path::new("/bin/sh"), &much).unwrap();
        assert_eq!((ran.code, ran.stdout.len()), (0, 200_000));
    }

    #[test]
    fn bounds_and_probe_values_follow_the_schema() {
        let int = json!({"type": "integer", "minimum": 1, "maximum": 9});
        assert_eq!((smallest(&int), past(&int)), (json!(1), json!(10)));
        let s = json!({"type": "string", "minLength": 2, "maxLength": 3});
        assert_eq!((smallest(&s), past(&s)), (json!("aa"), json!("aaaa")));
        let list = json!({"type": "array", "minItems": 1, "maxItems": 2, "items": s});
        assert_eq!(past(&list), json!(["aa", "aa", "aa"]));
        let item = json!({"type": "object", "additionalProperties": false, "required": ["n"],
                          "properties": {"n": int, "s": s}});
        let objects = json!({"type": "array", "minItems": 1, "maxItems": 1, "items": item});
        assert_eq!(unbounded("x", &objects), None);
        assert_eq!(past(&objects), json!([{"n": 1}, {"n": 1}]));
        let mut open = item.clone();
        open["additionalProperties"] = json!(true);
        assert!(unbounded("x", &open).is_some());
        let mut loose = item;
        loose["properties"]["s"] = json!({"type": "string"});
        assert!(unbounded("x", &loose).is_some());
        assert!(unbounded("x", &json!({"type": "string"})).is_some());
        assert!(
            unbounded(
                "x",
                &json!({"type": "array", "maxItems": 2, "items": {"type": "string"}})
            )
            .is_some()
        );
        assert!(unbounded("x", &json!({"type": "integer", "minimum": 0})).is_some());
        assert!(unbounded("x", &list).is_none());
        assert!(unbounded("x", &json!({"type": "object"})).is_some());
    }

    #[test]
    fn a_command_is_offered_unless_it_says_false() {
        let mut command = json!({"name": "fill", "description": "Fill.", "offered": false,
            "input": {"type": "object", "properties": {}, "additionalProperties": false}});
        assert_eq!(command_shape(&command), Ok(()));
        command["offered"] = json!("no");
        assert!(command_shape(&command).unwrap_err().contains("offered"));
    }

    #[test]
    fn a_policy_is_closed_and_requires_nothing() {
        let mut policy = json!({"type": "object", "additionalProperties": false, "required": [], "properties": {
            "n": {"type": "integer", "minimum": 2, "maximum": 4},
        }});
        assert_eq!(policy_shape(&policy), Ok(()));
        assert_eq!(other_policy(&policy), Some(json!({"n": 2})));
        policy["required"] = json!(["n"]);
        assert!(policy_shape(&policy).unwrap_err().contains("requires"));
    }

    #[test]
    fn an_envelope_needs_the_code_of_its_reason() {
        let good = serde_json::to_value(Reply::new(Reason::Bound, "late")).unwrap();
        assert!(envelope(&good).is_ok());
        let mut bad = good.clone();
        bad["code"] = json!(0);
        assert!(envelope(&bad).unwrap_err().contains("is not bound's 2"));
        assert!(envelope(&json!({"code": 0})).is_err());
    }
}
