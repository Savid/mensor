//! The kit end to end: the echo example's client starts its daemon, answers, and passes the conformance check.

use std::path::PathBuf;
use std::process::Command;

use serde_json::Value;

/// The echo example, which `cargo test -p harness-kit` builds beside this test.
fn echo() -> PathBuf {
    let mut path = std::env::current_exe().unwrap();
    path.pop();
    if path.ends_with("deps") {
        path.pop();
    }
    path.join("examples").join("echo-harness")
}

#[test]
fn the_echo_harness_conforms() {
    let report = harness_kit::conformance::check(&echo());
    assert!(report.passed(), "{:#?}", report.failures());
    assert!(report.results.len() > 10);
}

#[test]
fn a_session_answers_and_remembers() {
    let dir = std::path::Path::new("/tmp").join(format!("harness-kit-echo-{}", std::process::id()));
    let d = dir.to_string_lossy().into_owned();
    let run = |args: &[&str]| {
        let out = Command::new(echo())
            .args(["--dir", &d])
            .args(args)
            .output()
            .unwrap();
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
        )
    };
    assert_eq!(
        run(&["say", "--times", "2", "hello", "there"]),
        (Some(0), "hello there\n".to_owned())
    );
    let (code, json) = run(&["--json", "look"]);
    assert_eq!(code, Some(0));
    let reply: Value = serde_json::from_str(&json).unwrap();
    assert_eq!(reply["facts"]["said"]["source"], "remembered");
    assert_eq!(reply["facts"]["count"], 2);
    let (code, _) = run(&["say", "--times", "9", "x"]);
    assert_eq!(code, Some(64));
    assert_eq!(run(&["stop"]), (Some(0), "[done: stopped]\n".to_owned()));
    assert_eq!(
        run(&["stop"]),
        (Some(0), "no daemon is running\n".to_owned())
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_daemon_keeps_its_startup_policy_and_requests_only_tighten_it() {
    let dir = std::path::Path::new("/tmp")
        .join(format!("harness-kit-echo-policy-{}", std::process::id()));
    let d = dir.to_string_lossy().into_owned();
    let run = |args: &[&str]| {
        let out = Command::new(echo())
            .args(["--dir", &d])
            .args(args)
            .output()
            .unwrap();
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };
    let policy = r#"{"allow":["hi","there","you"],"deny":["you"],"times":2}"#;
    let (code, out, _) = run(&["--policy", policy, "say", "hi", "there"]);
    assert_eq!((code, out.as_str()), (Some(0), "hi there\n"));
    // Denied by the policy, outside its allow list, past its times: refused.
    assert_eq!(run(&["--policy", policy, "say", "hi", "you"]).0, Some(64));
    assert_eq!(run(&["say", "hello"]).0, Some(64));
    let (code, out, _) = run(&["say", "--times", "3", "hi"]);
    assert_eq!(code, Some(64));
    assert!(out.contains("may only narrow the policy"), "{out}");
    let (code, out, _) = run(&["say", "--allow", "hi", "--allow", "hello", "hi"]);
    assert_eq!(code, Some(64));
    assert!(out.contains("\"hello\" is not in it"), "{out}");
    // A request narrows it: its deny adds to the policy's, its allow keeps fewer words.
    assert_eq!(run(&["say", "--deny", "there", "hi", "there"]).0, Some(64));
    assert_eq!(run(&["say", "--allow", "hi", "there"]).0, Some(64));
    assert_eq!(run(&["say", "--allow", "hi", "hi"]).0, Some(0));
    // Another policy is refused, from a file too; stop goes through with any.
    let file = dir.join("other.json");
    std::fs::write(&file, r#"{"times":1}"#).unwrap();
    let at = format!("@{}", file.display());
    let (code, out, _) = run(&["--policy", &at, "look"]);
    assert_eq!(code, Some(64));
    assert!(
        out.contains("the daemon runs with another policy; stop it first"),
        "{out}"
    );
    assert_eq!(run(&["--policy", &at, "stop"]).0, Some(0));
    // The next daemon starts with the file's policy.
    assert_eq!(run(&["--policy", &at, "say", "hello"]).0, Some(0));
    assert_eq!(run(&["say", "--times", "2", "hello"]).0, Some(64));
    // A policy that breaks the policy schema is refused before anything starts.
    let (code, _, err) = run(&["--policy", r#"{"times":9}"#, "look"]);
    assert_eq!(code, Some(64));
    assert!(
        err.contains("the policy: times takes an integer from 1 to 5"),
        "{err}"
    );
    assert_eq!(run(&["stop"]).0, Some(0));
    let _ = std::fs::remove_dir_all(&dir);
}

/// The start time of `pid` in clock ticks since boot, `/proc/<pid>/stat` field 22.
fn start_time(pid: u64) -> Option<u64> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rest = &text[text.rfind(')')? + 1..];
    rest.split_whitespace().nth(19)?.parse().ok()
}

fn alive(pid: u64) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|t| {
        t.rfind(')')
            .is_some_and(|i| !t[i + 1..].trim_start().starts_with('Z'))
    })
}

/// A session whose daemon is stuck in `hang`, with its client waiting in the background.
struct Wedged {
    dir: PathBuf,
    client: std::process::Child,
    record: Value,
}

impl Wedged {
    fn start(name: &str) -> Wedged {
        let dir =
            std::path::Path::new("/tmp").join(format!("harness-kit-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let client = Command::new(echo())
            .env("ECHO_HARNESS_HANG", "1")
            .arg("--dir")
            .arg(&dir)
            .arg("hang")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let record_path = dir.join("daemon.json");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let record = loop {
            if let Some(record) = std::fs::read_to_string(&record_path)
                .ok()
                .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            {
                break record;
            }
            assert!(std::time::Instant::now() < deadline, "no daemon started");
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        // Let the hang request reach the daemon.
        std::thread::sleep(std::time::Duration::from_millis(200));
        Wedged {
            dir,
            client,
            record,
        }
    }

    fn pid(&self) -> u64 {
        self.record["pid"].as_u64().unwrap()
    }

    fn stop(&self, timeout: &str) -> (Option<i32>, String, std::time::Duration) {
        let started = std::time::Instant::now();
        let out = Command::new(echo())
            .arg("--dir")
            .arg(&self.dir)
            .args(["--json", "stop", "--timeout", timeout])
            .output()
            .unwrap();
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stdout).into_owned()
                + &String::from_utf8_lossy(&out.stderr),
            started.elapsed(),
        )
    }

    fn forge(&self, record: &Value) {
        std::fs::write(self.dir.join("daemon.json"), record.to_string()).unwrap();
    }
}

impl Drop for Wedged {
    fn drop(&mut self) {
        // Only the daemon this test started, should a test fail before stop ends it.
        if alive(self.pid()) && start_time(self.pid()) == self.record["start"].as_u64() {
            let _ = Command::new("kill")
                .args(["-KILL", &self.pid().to_string()])
                .status();
        }
        let _ = self.client.kill();
        let _ = self.client.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn stop_kills_a_wedged_daemon_within_its_timeout() {
    let mut wedged = Wedged::start("wedged");
    let pid = wedged.pid();
    assert!(alive(pid));
    let (code, out, took) = wedged.stop("500");
    assert_eq!(code, Some(0), "{out}");
    assert!(out.contains("killed"), "{out}");
    assert!(took < std::time::Duration::from_secs(4), "{took:?}");
    assert!(!alive(pid));
    for left in ["sock", "sock.lock", "daemon.json"] {
        assert!(!wedged.dir.join(left).exists(), "{left} is still there");
    }
    // The client waiting on the hang hears the daemon go.
    assert_ne!(wedged.client.wait().unwrap().code(), Some(0));
}

#[test]
fn stop_never_kills_by_a_forged_record() {
    let wedged = Wedged::start("forged");
    let pid = wedged.pid();
    let real = wedged.record.clone();

    // The daemon's pid with another start time.
    let mut later = real.clone();
    later["start"] = Value::from(real["start"].as_u64().unwrap() + 1);
    wedged.forge(&later);
    let (code, out, _) = wedged.stop("200");
    assert_eq!(code, Some(1), "{out}");
    assert!(out.contains("not killing"), "{out}");
    assert!(alive(pid));

    // Another live process, described exactly: its own pid, start time and binary.
    let mut other = Command::new("sleep").arg("30").spawn().unwrap();
    let other_pid = u64::from(other.id());
    let exe = std::fs::read_link(format!("/proc/{other_pid}/exe")).unwrap();
    let mut stranger = real.clone();
    stranger["pid"] = Value::from(other_pid);
    stranger["start"] = Value::from(start_time(other_pid).unwrap());
    stranger["exe"] = Value::from(exe.to_string_lossy().into_owned());
    wedged.forge(&stranger);
    let (code, out, _) = wedged.stop("200");
    assert_eq!(code, Some(1), "{out}");
    assert!(alive(other_pid), "a stranger was killed");
    assert!(alive(pid));
    // The same stranger under the daemon's binary.
    stranger["exe"] = real["exe"].clone();
    wedged.forge(&stranger);
    assert_eq!(wedged.stop("200").0, Some(1));
    assert!(alive(other_pid));
    let _ = other.kill();
    let _ = other.wait();

    // The true record again: now it ends.
    wedged.forge(&real);
    let (code, out, _) = wedged.stop("200");
    assert_eq!(code, Some(0), "{out}");
    assert!(!alive(pid));
}

#[test]
fn stop_with_no_daemon_exits_0() {
    let dir = std::path::Path::new("/tmp").join(format!("harness-kit-none-{}", std::process::id()));
    let out = Command::new(echo())
        .arg("--dir")
        .arg(&dir)
        .args(["--json", "stop"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&out.stdout).contains("no daemon is running"));
    assert!(!dir.exists(), "stop made a session directory");
}
