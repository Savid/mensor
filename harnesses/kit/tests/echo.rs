//! The kit end to end: the echo example's client starts its daemon, answers, and passes the conformance check.

use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};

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
fn the_daemon_keeps_its_startup_policy() {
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
    let policy = r#"{"deny":["you"]}"#;
    let (code, out, _) = run(&["--policy", policy, "say", "hi", "there"]);
    assert_eq!((code, out.as_str()), (Some(0), "hi there\n"));
    assert_eq!(run(&["--policy", policy, "say", "hi", "you"]).0, Some(64));
    assert_eq!(run(&["say", "hi", "you"]).0, Some(64));
    // Another policy is refused, from a file too; stop goes through with any.
    let file = dir.join("other.json");
    std::fs::write(&file, r#"{"deny":["no"]}"#).unwrap();
    let at = format!("@{}", file.display());
    let (code, out, _) = run(&["--policy", &at, "look"]);
    assert_eq!(code, Some(64));
    assert!(
        out.contains("the daemon runs with another policy; stop it first"),
        "{out}"
    );
    // Even one the policy schema does not take, which refuses every other command, and says so in JSON too.
    let broken = r#"{"deny":[1]}"#;
    let (code, out, _) = run(&["--json", "--policy", broken, "look"]);
    let refused: Value = serde_json::from_str(&out).unwrap();
    assert_eq!((code, &refused["code"]), (Some(64), &Value::from(64)));
    assert_eq!(
        run(&["--policy", broken, "stop"]),
        (Some(0), "[done: stopped]\n".to_owned(), String::new())
    );
    // The next daemon starts with the file's policy.
    assert_eq!(run(&["--policy", &at, "say", "you"]).0, Some(0));
    assert_eq!(run(&["say", "no"]).0, Some(64));
    // A policy that breaks the policy schema is refused before anything starts.
    let (code, _, err) = run(&["--policy", r#"{"deny":[1]}"#, "look"]);
    assert_eq!(code, Some(64));
    assert!(err.contains("the policy: deny"), "{err}");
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

/// How many processes run whose arguments hold `text`.
fn running(text: &str) -> usize {
    let all = std::fs::read_dir("/proc").unwrap().flatten();
    all.filter(|p| {
        // A process that has exited and is not reaped yet has none.
        std::fs::read(p.path().join("cmdline"))
            .is_ok_and(|line| String::from_utf8_lossy(&line).contains(text))
    })
    .count()
}

/// Fails unless `done` comes true within 10 s.
fn eventually(what: &str, done: impl Fn() -> bool) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !done() {
        assert!(std::time::Instant::now() < deadline, "not yet: {what}");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// A session whose daemon is stuck in `hang`, with its client waiting in the background, and four processes left by
/// what it started: in a process group of their own, in a session of their own, in one whose parent has gone, and
/// one whose name the kernel cuts inside a character.
struct Wedged {
    /// What their arguments hold, and no other process's.
    left: String,
    dir: PathBuf,
    client: std::process::Child,
    record: Value,
}

impl Wedged {
    fn start(name: &str) -> Wedged {
        static NEXT: AtomicU32 = AtomicU32::new(10);
        let dir =
            std::path::Path::new("/tmp").join(format!("harness-kit-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let left = format!("300.{}{}", std::process::id(), NEXT.fetch_add(1, Relaxed));
        let client = Command::new(echo())
            .env(
                "ECHO_HARNESS_HANG",
                format!(
                    "cd {}; mkdir scratch; s='sleep {left}'; $s & setsid $s & (setsid $s &)
                    cp \"$(command -v sleep)\" aaaaaaaaaaaaaaé; setsid ./aaaaaaaaaaaaaaé {left} &
                    exec setpriv --pdeathsig TERM sh -c '
                        trap \"sleep 0.1; touch undone; exit\" TERM
                        touch ready; while :; do sleep 0.01; done'",
                    dir.display()
                ),
            )
            .arg("--dir")
            .arg(&dir)
            .arg("hang")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let record_path = dir.join("daemon.json");
        eventually("the daemon hangs", || {
            dir.join("ready").exists() && running(&format!("\0{left}")) == 4
        });
        let record = serde_json::from_str(&std::fs::read_to_string(record_path).unwrap()).unwrap();
        Wedged {
            left,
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

    /// How many of the daemon, its keeper and what they started run.
    fn running(&self) -> usize {
        running(&self.left) + running(self.dir.to_str().unwrap())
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
    assert_eq!(
        running(&wedged.left),
        0,
        "stop left what the daemon started"
    );
    for left in ["sock", "sock.lock", "daemon.json"] {
        assert!(!wedged.dir.join(left).exists(), "{left} is still there");
    }
    // The client waiting on the hang hears the daemon go.
    assert_ne!(wedged.client.wait().unwrap().code(), Some(0));
}

#[test]
fn what_a_daemon_started_ends_with_it_though_it_is_killed() {
    let mut wedged = Wedged::start("killed");
    let killed = Command::new("kill")
        .args(["-KILL", &wedged.pid().to_string()])
        .status();
    assert!(killed.unwrap().success());
    let _ = wedged.client.wait();
    eventually("everything has ended", || wedged.running() == 0);
    assert!(!wedged.dir.join("scratch").exists());
    // What asked to hear of the daemon's end had the time to act on it.
    assert!(wedged.dir.join("undone").exists());
    let (code, out, _) = wedged.stop("200");
    assert_eq!(code, Some(0), "{out}");
    assert!(out.contains("\"no daemon is running\""), "{out}");

    // A keeper that was killed leaves the scratch folder, to the next stop or start.
    let old = wedged.dir.join("scratch/old");
    for next in ["stop", "look"] {
        std::fs::create_dir_all(&old).unwrap();
        let ran = Command::new(echo())
            .arg("--dir")
            .arg(&wedged.dir)
            .arg(next)
            .status();
        assert!(ran.unwrap().success() && !old.exists(), "{next}");
    }
    assert_eq!(wedged.stop("5000").0, Some(0));
}

#[test]
fn stop_ends_what_was_left_when_the_keeper_was_killed_too() {
    let wedged = Wedged::start("keeper");
    let killed = Command::new("kill")
        .arg("-KILL")
        .args(["keeper", "pid"].map(|which| wedged.record[which].to_string()))
        .status();
    assert!(killed.unwrap().success());
    eventually("the daemon has ended", || !alive(wedged.pid()));
    assert_eq!(running(&wedged.left), 4);
    let (code, out, _) = wedged.stop("200");
    assert_eq!(code, Some(0), "{out}");
    assert_eq!(running(&wedged.left), 0, "{out}");
}

#[test]
fn a_daemon_out_of_descriptors_serves_on() {
    let dir = std::path::Path::new("/tmp").join(format!("harness-kit-many-{}", std::process::id()));
    let run = |script: &str| {
        let mut command = Command::new("sh");
        command.args(["-c", script]).arg(echo()).arg(&dir);
        command.output().unwrap()
    };
    assert!(
        run("ulimit -n 24; \"$0\" --dir \"$1\" look")
            .status
            .success()
    );
    // The wait holds the daemon, so each client after it takes a descriptor until its turn.
    run("\"$0\" --dir \"$1\" wait --ms 2000 & sleep 0.3
        for i in $(seq 40); do \"$0\" --dir \"$1\" say \"$i\" & done; wait");
    let looked = run("\"$0\" --dir \"$1\" --json look");
    let reply: Value = serde_json::from_slice(&looked.stdout).unwrap();
    assert_eq!(reply["facts"]["count"], 40, "{reply}");
    assert!(run("\"$0\" --dir \"$1\" stop").status.success());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_wait_ends_when_its_caller_goes_or_a_stop_comes() {
    let dir = std::path::Path::new("/tmp").join(format!("harness-kit-gone-{}", std::process::id()));
    let run = |args: &[&str]| {
        let mut command = Command::new(echo());
        command.arg("--dir").arg(&dir).args(args);
        command
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap()
    };
    assert!(run(&["look"]).wait().unwrap().success());
    let began = std::time::Instant::now();
    let mut gone = run(&["wait", "--ms", "60000"]);
    std::thread::sleep(std::time::Duration::from_millis(300));
    // One that gives up before its turn: it is not begun.
    let mut queued = run(&["say", "too late"]);
    std::thread::sleep(std::time::Duration::from_millis(100));
    for client in [&mut queued, &mut gone] {
        client.kill().unwrap();
        client.wait().unwrap();
    }
    let looked = run(&["--json", "look"]).wait_with_output().unwrap();
    let reply: Value = serde_json::from_slice(&looked.stdout).unwrap();
    assert_eq!(reply["facts"]["count"], 0, "{reply}");
    let waiting = run(&["wait", "--ms", "60000"]);
    std::thread::sleep(std::time::Duration::from_millis(300));
    let stopped = run(&["stop", "--timeout", "30000"]).wait_with_output();
    assert_eq!(stopped.unwrap().stdout, b"[done: stopped]\n");
    // The caller a stop overtakes is told from one that has gone: it still takes its reply.
    let overtaken = waiting.wait_with_output().unwrap();
    assert_eq!(overtaken.stdout, b"[changed: a stop waits]\n");
    assert!(began.elapsed() < std::time::Duration::from_secs(20));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn another_process_of_the_user_reads_neither_the_environment_nor_the_policy() {
    let dir = std::path::Path::new("/tmp").join(format!("harness-kit-key-{}", std::process::id()));
    let word = format!("hunter{}", std::process::id());
    std::fs::create_dir_all(&dir).unwrap();
    let policy = dir.join("policy.json");
    std::fs::write(&policy, format!(r#"{{"deny":["{word}"]}}"#)).unwrap();
    let run = |args: &[&str]| {
        let mut command = Command::new(echo());
        command.arg("--dir").arg(&dir).args(args);
        command.output().unwrap().status.code()
    };
    let policy = format!("@{}", policy.display());
    assert_eq!(run(&["--policy", &policy, "say", &word]), Some(64));
    let mut closed = 0;
    for process in std::fs::read_dir("/proc").unwrap().flatten() {
        let line = std::fs::read(process.path().join("cmdline")).unwrap_or_default();
        let line = String::from_utf8_lossy(&line);
        assert!(!line.contains(&word), "{line}");
        if line.contains(dir.to_str().unwrap()) {
            let read = std::fs::read(process.path().join("environ"));
            assert_eq!(
                read.unwrap_err().kind(),
                std::io::ErrorKind::PermissionDenied
            );
            closed += 1;
        }
    }
    assert_eq!(closed, 2, "the daemon and its keeper");
    assert_eq!(run(&["stop"]), Some(0));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn stop_never_kills_a_reused_pid() {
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

    // The true record again: now it ends.
    wedged.forge(&real);
    let (code, out, _) = wedged.stop("200");
    assert_eq!(code, Some(0), "{out}");
    assert!(!alive(pid));
}

#[test]
fn a_daemon_ends_with_its_directory_even_while_a_request_holds_it() {
    let wedged = Wedged::start("removed");
    std::fs::remove_dir_all(&wedged.dir).unwrap();
    eventually("everything has ended", || wedged.running() == 0);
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

#[test]
fn a_daemon_that_cannot_open_is_reported_at_once() {
    let dir = std::path::Path::new("/tmp").join(format!("harness-kit-fail-{}", std::process::id()));
    // On a full disk, no log keeps why.
    std::fs::create_dir_all(&dir).unwrap();
    std::os::unix::fs::symlink("/dev/full", dir.join("log")).unwrap();
    let began = std::time::Instant::now();
    let out = Command::new(echo())
        .arg("--dir")
        .arg(&dir)
        .arg("look")
        .env("ECHO_HARNESS_FAIL_OPEN", "1")
        .output()
        .unwrap();
    let took = began.elapsed();
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(out.status.code(), Some(1));
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(
        said.contains("the daemon did not start: echo-harness: told not to open"),
        "{said}"
    );
    assert!(took < std::time::Duration::from_secs(5), "took {took:?}");
}
