//! The kit end to end: the echo example's client starts its daemon, answers, and passes the conformance check.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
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

/// A session's directory, removed as the test ends: in /tmp, not TMPDIR, so that its socket's path fits.
fn session_dir() -> tempfile::TempDir {
    tempfile::tempdir_in("/tmp").unwrap()
}

#[test]
fn the_echo_harness_conforms() {
    let report = harness_kit::conformance::check(&echo());
    assert!(report.passed(), "{:#?}", report.failures());
    assert!(report.results.len() > 10);
}

#[test]
fn a_session_answers_and_remembers() {
    let dir = session_dir();
    let d = dir.path().to_string_lossy().into_owned();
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
}

#[test]
fn a_request_is_read_from_standard_input() {
    let dir = session_dir();
    let mut client = Command::new(echo())
        .arg("--dir")
        .arg(dir.path())
        .args(["request", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let request = br#"{"cmd": "say", "text": "hello"}"#;
    client.stdin.take().unwrap().write_all(request).unwrap();
    let out = client.wait_with_output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout), "hello\n");
}

#[test]
fn a_request_may_hold_the_words_that_start_a_daemon() {
    let dir = session_dir();
    let run = |args: &[&str]| {
        let mut run = Command::new(echo());
        run.current_dir(dir.path()).args(args).stdin(Stdio::null());
        String::from_utf8_lossy(&run.output().unwrap().stdout).into_owned()
    };
    assert_eq!(run(&["say", "left", "handed"]), "left handed\n");
    assert_eq!(run(&["say", "a", "handed", "down"]), "a handed down\n");
    assert_eq!(run(&["stop"]), "[done: stopped]\n");
}

#[test]
fn the_daemon_keeps_its_startup_policy() {
    let dir = session_dir();
    let d = dir.path().to_string_lossy().into_owned();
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
    let file = dir.path().join("other.json");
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
}

/// The arguments of every process that has not exited, as `ps` shows them with `more` options.
fn processes(more: &str) -> Vec<String> {
    let out = Command::new("ps")
        .args([more, "-ww", "-o", "stat=", "-o", "args="])
        .output()
        .unwrap();
    let all = String::from_utf8_lossy(&out.stdout).into_owned();
    let runs = all
        .lines()
        .filter(|line| !line.trim_start().starts_with('Z'));
    runs.map(str::to_owned).collect()
}

fn alive(pid: u64) -> bool {
    !processes(&format!("-p{pid}")).is_empty()
}

/// A session's own: its daemon, its keeper, and on macOS the job's first process, which runs the daemon.
const PROCESSES: usize = if cfg!(target_os = "macos") { 3 } else { 2 };

/// How many processes run whose arguments hold `text`.
fn running(text: &str) -> usize {
    let all = processes("-A");
    all.iter().filter(|line| line.contains(text)).count()
}

fn kill(record: &Value, which: &[&str]) {
    let killed = Command::new("kill")
        .arg("-KILL")
        .args(which.iter().map(|which| record[which].to_string()))
        .status();
    assert!(killed.unwrap().success());
}

/// Keeps every harness that starts on a Mac from looking for what killed keepers left, which it ends, until the lock
/// this gives is dropped. The tests beside one start some. Not for long: a start waits for it.
#[cfg(target_os = "macos")]
fn others_wait() -> std::fs::File {
    let still = std::fs::File::open(coalition::jobs().unwrap().join("lock")).unwrap();
    still.lock().unwrap();
    still
}

/// Kills the keeper and the daemon of `record`. What they started is this test's alone to end until the locks this gives
/// are dropped: on a Mac that of their job, which whoever ends it takes.
fn kill_and_hold(record: &Value) -> Vec<std::fs::File> {
    #[cfg(target_os = "macos")]
    let (_still, job) = {
        let folder = format!("harness.{}", record["nonce"].as_str().unwrap());
        let job = coalition::jobs().unwrap().join(folder).join("lock");
        (others_wait(), std::fs::File::open(job).unwrap())
    };
    kill(record, &["keeper", "pid"]);
    let pid = record["pid"].as_u64().unwrap();
    eventually("the daemon has ended", || !alive(pid));
    #[cfg(target_os = "macos")]
    job.lock().unwrap();
    vec![
        #[cfg(target_os = "macos")]
        job,
    ]
}

/// Fails unless `done` comes true within 10 s.
fn eventually(what: &str, done: impl Fn() -> bool) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !done() {
        assert!(std::time::Instant::now() < deadline, "not yet: {what}");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// How many processes run with `left` as their last argument.
fn sleeping(left: &str) -> usize {
    let left = format!(" {left}");
    let all = processes("-A");
    all.iter().filter(|line| line.ends_with(&left)).count()
}

/// A session whose daemon is stuck in `hang`, with its client waiting in the background, and four processes left by
/// what it started: in a process group of their own, in a session of their own, in one whose parent has gone, and
/// one whose name the kernel cuts inside a character.
struct Wedged {
    /// What their arguments hold, and no other process's.
    left: String,
    dir: tempfile::TempDir,
    client: std::process::Child,
    record: Value,
}

impl Wedged {
    fn start() -> Wedged {
        static NEXT: AtomicU32 = AtomicU32::new(10);
        let dir = session_dir();
        let left = format!("300.{}{}", std::process::id(), NEXT.fetch_add(1, Relaxed));
        let client = Command::new(echo())
            .env(
                "ECHO_HARNESS_HANG",
                format!(
                    "cd {}; mkdir scratch; s='sleep {left}'
                    setsid() {{ exec perl -MPOSIX -e 'POSIX::setsid(); exec @ARGV' \"$@\"; }}
                    $s & setsid $s & (setsid $s &)
                    ln -s \"$(command -v sleep)\" aaaaaaaaaaaaaaé; setsid ./aaaaaaaaaaaaaaé {left} &
                    touch ready; cat; sleep 0.1; touch undone",
                    dir.path().display()
                ),
            )
            .arg("--dir")
            .arg(dir.path())
            .arg("hang")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let record_path = dir.path().join("daemon.json");
        eventually("the daemon hangs", || {
            dir.path().join("ready").exists() && sleeping(&left) == 4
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
            .arg(self.dir.path())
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
        running(&self.left) + running(self.dir.path().to_str().unwrap())
    }

    fn forge(&self, record: &Value) {
        std::fs::write(self.dir.path().join("daemon.json"), record.to_string()).unwrap();
    }
}

impl Drop for Wedged {
    fn drop(&mut self) {
        // Should a test fail before stop ends it.
        if self.dir.path().exists() {
            self.forge(&self.record);
            self.stop("0");
        }
        let _ = self.client.kill();
        let _ = self.client.wait();
    }
}

#[test]
fn stop_kills_a_wedged_daemon_within_its_timeout() {
    let mut wedged = Wedged::start();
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
        assert!(
            !wedged.dir.path().join(left).exists(),
            "{left} is still there"
        );
    }
    // Nor does macOS's launchd have the job that the daemon was.
    #[cfg(target_os = "macos")]
    {
        let jobs = Command::new("/bin/launchctl").arg("list").output().unwrap();
        let nonce = wedged.record["nonce"].as_str().unwrap();
        assert!(!String::from_utf8_lossy(&jobs.stdout).contains(nonce));
    }
    // The client waiting on the hang hears the daemon go.
    assert_ne!(wedged.client.wait().unwrap().code(), Some(0));
}

#[test]
fn what_a_daemon_started_ends_with_it_though_it_is_killed() {
    let mut wedged = Wedged::start();
    kill(&wedged.record, &["pid"]);
    let _ = wedged.client.wait();
    eventually("everything has ended", || wedged.running() == 0);
    assert!(!wedged.dir.path().join("scratch").exists());
    // What asked to hear of the daemon's end had the time to act on it.
    assert!(wedged.dir.path().join("undone").exists());
    let (code, out, _) = wedged.stop("200");
    assert_eq!(code, Some(0), "{out}");
    assert!(out.contains("\"no daemon is running\""), "{out}");

    // A keeper that was killed leaves the scratch folder, to the next stop or start.
    let old = wedged.dir.path().join("scratch/old");
    for next in ["stop", "look"] {
        std::fs::create_dir_all(&old).unwrap();
        let ran = Command::new(echo())
            .arg("--dir")
            .arg(wedged.dir.path())
            .arg(next)
            .status();
        assert!(ran.unwrap().success() && !old.exists(), "{next}");
    }
    assert_eq!(wedged.stop("5000").0, Some(0));
}

#[test]
fn stop_ends_what_was_left_when_the_keeper_was_killed_too() {
    let wedged = Wedged::start();
    let held = kill_and_hold(&wedged.record);
    assert_eq!(sleeping(&wedged.left), 4);
    drop(held);
    let (code, out, _) = wedged.stop("200");
    assert_eq!(code, Some(0), "{out}");
    assert_eq!(running(&wedged.left), 0, "{out}");
}

#[test]
fn a_daemon_out_of_descriptors_serves_on() {
    let dir = session_dir();
    let run = |script: &str| {
        let mut command = Command::new("sh");
        command.args(["-c", script]).arg(echo()).arg(dir.path());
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
}

#[test]
fn a_wait_ends_when_its_caller_goes_or_a_stop_comes() {
    let dir = session_dir();
    let run = |args: &[&str]| {
        let mut command = Command::new(echo());
        command.arg("--dir").arg(dir.path()).args(args);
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
}

#[test]
fn a_client_goes_with_whoever_reads_it_but_not_for_a_late_one() {
    let dir = session_dir();
    let run = |script: &str| {
        let mut command = Command::new("sh");
        command.args(["-c", script]).arg(echo()).arg(dir.path());
        command.stdout(Stdio::piped()).spawn().unwrap()
    };
    assert!(
        run("\"$0\" --dir \"$1\" say hello")
            .wait()
            .unwrap()
            .success()
    );
    let began = std::time::Instant::now();
    let mut left = run("exec \"$0\" --dir \"$1\" wait --ms 60000");
    std::thread::sleep(std::time::Duration::from_millis(300));
    drop(left.stdout.take());
    assert_eq!(left.wait().unwrap().code(), Some(6));
    // Its reader takes nothing until long after the reply, and its pipe is full.
    let late = run("dd if=/dev/zero bs=65536 count=1 2> /dev/null
        exec \"$0\" --dir \"$1\" wait --ms 100");
    std::thread::sleep(std::time::Duration::from_millis(600));
    let late = late.wait_with_output().unwrap();
    assert_eq!(
        (late.status.code(), late.stdout.len()),
        (Some(0), 65536 + 6)
    );
    assert!(began.elapsed() < std::time::Duration::from_secs(20));
    // A `stop` ends the session though nobody hears of it.
    let mut stop = run("sleep 0.3; exec \"$0\" --dir \"$1\" stop");
    drop(stop.stdout.take());
    stop.wait().unwrap();
    assert!(!dir.path().join("daemon.json").exists());
}

#[test]
fn a_session_inside_another_ends_with_it_and_cleans_up() {
    let (outer, inner) = (session_dir(), session_dir());
    let at = inner.path();
    let mut client = Command::new(echo())
        .env(
            "ECHO_HARNESS_HANG",
            // Its shell is not taken for one of the inner session's processes.
            format!(
                "at={}; \"{}\" --dir \"$at\" look; mkdir $at/scratch; touch $at/ready; sleep 60",
                at.display(),
                echo().display()
            ),
        )
        .arg("--dir")
        .arg(outer.path())
        .arg("hang")
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    eventually("the inner session runs", || at.join("ready").exists());
    let mine = at.canonicalize().unwrap();
    let mine = format!("--dir {} ", mine.display());
    assert_eq!(running(&mine), PROCESSES);
    let stopped = Command::new(echo())
        .arg("--dir")
        .arg(outer.path())
        .args(["stop", "--timeout", "200"])
        .output();
    assert!(stopped.unwrap().status.success());
    assert_eq!(running(&mine), 0);
    assert!(!at.join("scratch").exists() && !at.join("daemon.json").exists());
    client.wait().unwrap();
}

#[test]
fn stop_ends_the_sessions_inside_one_whose_keeper_was_killed_too_and_no_other() {
    let (outer, inner, beside) = (session_dir(), session_dir(), session_dir());
    let sleeps = format!("60.{}", std::process::id());
    let hang = |dir: &tempfile::TempDir, script: &str| {
        let mut client = Command::new(echo());
        client.env("ECHO_HARNESS_HANG", script).arg("--dir");
        client.arg(dir.path()).arg("hang").stderr(Stdio::null());
        client.spawn().unwrap()
    };
    // Nothing in the one beside tells of it but its keeper and daemon.
    let mut client = hang(
        &outer,
        &format!(
            // Its shell is not taken for one of their processes.
            "beside={beside}; inner={inner}; \"{echo}\" --dir \"$beside\" look; mkdir \"$beside/scratch\"
            ECHO_HARNESS_HANG='exec sleep {sleeps}' \"{echo}\" --dir \"$inner\" hang",
            echo = echo().display(),
            beside = beside.path().display(),
            inner = inner.path().display(),
        ),
    );
    let of = |dir: &tempfile::TempDir| {
        let dir = dir.path().canonicalize().unwrap();
        running(&format!("--dir {} ", dir.display()))
    };
    eventually("the sessions run", || {
        sleeping(&sleeps) == 1 && of(&beside) == PROCESSES && beside.path().join("scratch").exists()
    });
    let pid = |dir: &tempfile::TempDir| {
        let record = std::fs::read_to_string(dir.path().join("daemon.json")).unwrap();
        let record: Value = serde_json::from_str(&record).unwrap();
        (record["pid"].as_u64().unwrap(), record)
    };
    let kill_both = |dir: &tempfile::TempDir| {
        let (pid, record) = pid(dir);
        kill(&record, &["keeper", "pid"]);
        eventually("the daemon has ended", || !alive(pid));
    };
    let stop = |dir: &tempfile::TempDir| {
        let mut stop = Command::new(echo());
        stop.arg("--dir").arg(dir.path()).arg("stop");
        let out = stop.output().unwrap();
        assert!(out.status.success(), "{out:?}");
    };
    kill_both(&inner);
    stop(&inner);
    assert_eq!(sleeping(&sleeps), 0);
    assert!(alive(pid(&outer).0));
    assert_eq!(of(&beside), PROCESSES);
    kill_both(&outer);
    stop(&outer);
    assert_eq!(of(&beside), 0);
    for left in ["scratch", "daemon.json"] {
        assert!(!beside.path().join(left).exists(), "{left}");
    }
    client.wait().unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn a_process_whose_first_thread_has_ended_ends_as_any() {
    let dir = session_dir();
    let at = |name: &str| dir.path().join(name);
    let program = "import ctypes, threading, time
threading.Thread(target=time.sleep, args=(60,)).start()
ctypes.CDLL(None).pthread_exit(None)";
    std::fs::write(at("program.py"), program).unwrap();
    // Linux then shows it as a zombie, which one that has ended may stay.
    let is_one = |pid: &str| {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat"));
        let threads = std::fs::read_dir(format!("/proc/{pid}/task"));
        stat.is_ok_and(|stat| stat.contains(") Z ")) && threads.is_ok_and(|all| all.count() > 1)
    };
    let mut alone = Command::new("setsid");
    let mut alone = alone.arg("python3").arg(at("program.py")).spawn().unwrap();
    eventually("its first thread has ended", || {
        is_one(&alone.id().to_string())
    });
    harness_kit::session::kill_session(rustix::process::Pid::from_child(&alone));
    assert!(alone.try_wait().unwrap().is_some());

    let script = "cd \"$DIR\"; echo $$ > pid; exec python3 program.py";
    let mut client = Command::new(echo())
        .env("ECHO_HARNESS_HANG", script)
        .env("DIR", dir.path())
        .arg("--dir")
        .arg(dir.path())
        .arg("hang")
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let pid = || std::fs::read_to_string(at("pid")).unwrap_or_default();
    eventually("its first thread has ended", || is_one(pid().trim()));
    let record = std::fs::read_to_string(at("daemon.json")).unwrap();
    let record: Value = serde_json::from_str(&record).unwrap();
    let pid = pid();
    kill(&record, &["keeper", "pid"]);
    client.wait().unwrap();
    let mut stop = Command::new(echo());
    let stopped = stop.arg("--dir").arg(dir.path()).arg("stop").output();
    assert!(stopped.unwrap().status.success());
    eventually("it has ended", || !is_one(pid.trim()));
}

#[test]
fn a_daemon_whose_keeper_is_killed_ends_what_it_started() {
    let mut wedged = Wedged::start();
    kill(&wedged.record, &["keeper"]);
    // The daemon is given as long as a `stop` gives it.
    eventually("everything has ended", || wedged.running() == 0);
    assert_ne!(wedged.client.wait().unwrap().code(), Some(0));
    let (code, out, _) = wedged.stop("200");
    assert_eq!(code, Some(0), "{out}");
    assert!(!wedged.dir.path().join("daemon.json").exists());
    assert!(!wedged.dir.path().join("scratch").exists());
}

#[test]
fn a_daemon_whose_keeper_is_killed_cleans_up() {
    let dir = session_dir();
    let looked = Command::new(echo())
        .arg("--dir")
        .arg(dir.path())
        .arg("look")
        .status();
    assert!(looked.unwrap().success());
    let record = std::fs::read_to_string(dir.path().join("daemon.json")).unwrap();
    let record: Value = serde_json::from_str(&record).unwrap();
    #[cfg(target_os = "macos")]
    let _still = others_wait();
    kill(&record, &["keeper"]);
    eventually("the daemon has ended", || {
        !alive(record["pid"].as_u64().unwrap())
    });
    assert!(!dir.path().join("daemon.json").exists());
}

#[test]
fn another_process_of_the_user_reads_neither_the_environment_nor_the_policy() {
    let dir = session_dir();
    let word = format!("hunter{}", std::process::id());
    let policy = dir.path().join("policy.json");
    std::fs::write(&policy, format!(r#"{{"deny":["{word}"]}}"#)).unwrap();
    let run = |args: &[&str]| {
        let mut command = Command::new(echo());
        command.env("ECHO_KEY", &word);
        command.arg("--dir").arg(dir.path()).args(args);
        command.output().unwrap().status.code()
    };
    let policy = format!("@{}", policy.display());
    assert_eq!(run(&["--policy", &policy, "say", &word]), Some(64));
    let mine = dir.path().canonicalize().unwrap();
    let mine = mine.to_str().unwrap();
    // With what `ps` shows of each environment, where it can.
    let shown = processes(if cfg!(target_os = "macos") {
        "-AE"
    } else {
        "-A"
    });
    let own: Vec<_> = shown.iter().filter(|line| line.contains(mine)).collect();
    assert_eq!(own.len(), PROCESSES, "{own:#?}");
    // It does show that of a client, which nothing hides.
    #[cfg(target_os = "macos")]
    {
        let other = session_dir();
        let open = format!("open{word}");
        let mut client = Command::new(echo())
            .env("ECHO_KEY", &open)
            .arg("--dir")
            .arg(other.path())
            .args(["wait", "--ms", "60000"])
            .spawn()
            .unwrap();
        eventually("ps shows an environment", || {
            processes("-AE").iter().any(|line| line.contains(&open))
        });
        client.kill().unwrap();
        client.wait().unwrap();
        let mut stop = Command::new(echo());
        stop.arg("--dir").arg(other.path()).arg("stop");
        assert!(stop.status().unwrap().success());
    }
    assert!(!shown.iter().any(|line| line.contains(&word)), "{own:#?}");
    #[cfg(target_os = "linux")]
    {
        let record = std::fs::read_to_string(dir.path().join("daemon.json")).unwrap();
        let record: Value = serde_json::from_str(&record).unwrap();
        for which in ["pid", "keeper"] {
            let read = std::fs::read(format!("/proc/{}/environ", record[which]));
            let error = read.unwrap_err().kind();
            assert_eq!(error, std::io::ErrorKind::PermissionDenied);
        }
    }
    assert_eq!(run(&["stop"]), Some(0));
}

#[test]
fn stop_never_kills_a_reused_pid() {
    let wedged = Wedged::start();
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
    // The daemon's own, from before the machine was started again.
    let mut earlier = real.clone();
    earlier["boot"] = Value::from("another");
    wedged.forge(&earlier);
    let (code, out, _) = wedged.stop("200");
    assert_eq!(code, Some(1), "{out}");
    assert!(alive(pid));

    // The true record again: now it ends.
    wedged.forge(&real);
    let (code, out, _) = wedged.stop("200");
    assert_eq!(code, Some(0), "{out}");
    assert!(!alive(pid));
}

/// What `command` gives, which is not to wait for anything.
fn answered(command: &mut Command) -> std::process::Output {
    let command = command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn().unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while child.try_wait().unwrap().is_none() {
        if std::time::Instant::now() > deadline {
            child.kill().unwrap();
            panic!("{command:?} waits");
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    child.wait_with_output().unwrap()
}

#[test]
fn a_record_that_cannot_be_read_is_not_nothing_left() {
    let wedged = Wedged::start();
    let held = kill_and_hold(&wedged.record);
    let path = wedged.dir.path().join("daemon.json");
    let mut long = wedged.record.clone();
    long["more"] = Value::from("x".repeat(2 << 20));
    // One whose boot the system did not name, though it names this one.
    let mut unnamed = wedged.record.clone();
    unnamed["boot"] = Value::from("");
    let text = |text: &str| std::fs::write(&path, text).unwrap();
    let make = |line: &str| {
        let mut make = Command::new("sh");
        make.current_dir(wedged.dir.path()).args(["-c", line]);
        assert!(make.status().unwrap().success(), "{line}");
    };
    let refused = |file: &str, what: &str| {
        for command in ["stop", "look"] {
            let mut run = Command::new(echo());
            let out = answered(run.arg("--dir").arg(wedged.dir.path()).arg(command));
            let said = String::from_utf8_lossy(&out.stderr);
            assert_ne!(out.status.code(), Some(0), "{command}, {what}: {said}");
            assert!(said.contains(file), "{command}, {what}: {said}");
        }
        assert!(path.symlink_metadata().is_ok(), "{what}");
        make(&format!("rm -r {file}"));
    };
    for said in ["", "{}", &long.to_string(), &unnamed.to_string()] {
        text(said);
        refused("daemon.json", said.get(..99).unwrap_or(said));
    }
    for file in ["daemon.json", "sock.lock", "lock"] {
        for junk in ["mkfifo", "mkdir", "ln -s /dev/zero"] {
            wedged.forge(&wedged.record);
            make(&format!("rm -f {file}; {junk} {file}"));
            refused(file, junk);
        }
    }
    // One from before the machine was started again names nobody.
    let mut earlier = wedged.record.clone();
    earlier["boot"] = Value::from("another");
    wedged.forge(&earlier);
    assert_eq!(wedged.stop("200").0, Some(0));
    assert_eq!(sleeping(&wedged.left), 4);
    drop(held);
    wedged.forge(&wedged.record);
    assert_eq!(wedged.stop("200").0, Some(0));
    assert_eq!(sleeping(&wedged.left), 0);
}

#[test]
fn a_stop_that_cannot_take_a_lock_does_not_say_that_nothing_is_left() {
    let wedged = Wedged::start();
    kill(&wedged.record, &["keeper", "pid"]);
    eventually("the daemon has ended", || !alive(wedged.pid()));
    let held = std::fs::File::create(wedged.dir.path().join("lock")).unwrap();
    held.lock().unwrap();
    let (code, out, _) = wedged.stop("200");
    assert_eq!(code, Some(1), "{out}");
    assert!(out.contains("holds the session's locks"), "{out}");
    drop(held);
    // As whoever looks for a daemon does, for a moment each time.
    let done = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let at = wedged.dir.path().join("sock.lock");
            while !done.load(Relaxed) {
                let held = std::fs::File::create(&at).unwrap();
                let _ = held.try_lock();
                std::thread::sleep(std::time::Duration::from_millis(9));
                drop(held);
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        });
        let (code, out, _) = wedged.stop("200");
        done.store(true, Relaxed);
        assert_eq!((code, sleeping(&wedged.left)), (Some(0), 0), "{out}");
    });
}

#[test]
fn stop_ends_a_program_that_keeps_forking() {
    for _ in 0..5 {
        let dir = session_dir();
        let at = |name: &str| dir.path().join(name);
        // Each process leaves a beat, starts the next and exits, for 20 seconds at most.
        let hops = "$end = time + 20; while (time < $end) { $pid = fork; exit unless defined $pid; exit if $pid; \
                    open F, q(>>beats); print F q(x); close F; select undef, undef, undef, 0.002 }";
        let mut client = Command::new(echo())
            .env(
                "ECHO_HARNESS_HANG",
                format!("cd {}; perl -e '{hops}'; sleep 60", dir.path().display()),
            )
            .arg("--dir")
            .arg(dir.path())
            .arg("hang")
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let count = || at("beats").metadata().map_or(0, |beats| beats.len());
        eventually("it forks", || count() > 20);
        let record = std::fs::read_to_string(at("daemon.json")).unwrap();
        kill(&serde_json::from_str(&record).unwrap(), &["keeper", "pid"]);
        client.wait().unwrap();
        let mut stop = Command::new(echo());
        let stopped = stop.arg("--dir").arg(dir.path()).arg("stop").status();
        assert!(stopped.unwrap().success());
        let ended = count();
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert_eq!(count(), ended, "it forks on");
    }
}

#[cfg(target_os = "macos")]
#[test]
fn stop_ends_what_launchd_no_longer_has() {
    let wedged = Wedged::start();
    let held = kill_and_hold(&wedged.record);
    let user = std::os::unix::fs::MetadataExt::uid(&wedged.dir.path().metadata().unwrap());
    let job = format!(
        "gui/{user}/harness.{}",
        wedged.record["nonce"].as_str().unwrap()
    );
    let removed = Command::new("/bin/launchctl")
        .args(["bootout", &job])
        .status();
    assert!(removed.unwrap().success());
    assert_eq!(sleeping(&wedged.left), 4);
    drop(held);
    let (code, out, _) = wedged.stop("200");
    assert_eq!(code, Some(0), "{out}");
    assert_eq!(sleeping(&wedged.left), 0, "{out}");
}

#[cfg(target_os = "macos")]
#[test]
#[ignore = "it needs sudo without a password, as CI's Mac has"]
fn what_refuses_the_signal_is_not_forgotten_on_a_full_disk() {
    let other = session_dir();
    let disk = other.path().join("disk");
    let sh = |script: &str| {
        let mut sh = Command::new("sh");
        let ran = sh.args(["-c", script]).current_dir(other.path()).output();
        ran.unwrap()
    };
    let made = sh(
        "hdiutil create -quiet -size 32m -fs APFS -volname full image && mkdir disk && \
         hdiutil attach -nobrowse -mountpoint disk image.dmg",
    );
    assert!(made.status.success(), "{made:?}");
    // The whole disk is named first, then what is on it.
    let made = String::from_utf8(made.stdout).unwrap();
    let device = made.split_whitespace().next().unwrap();
    let mut client = Command::new(echo())
        .env(
            "ECHO_HARNESS_HANG",
            "sudo -n sh -c 'echo $$ > root; exec sleep 60'",
        )
        .current_dir(&disk)
        .args(["--dir", ".", "hang"])
        .spawn()
        .unwrap();
    let root = || std::fs::read_to_string(disk.join("root")).unwrap_or_default();
    eventually("it runs", || root().ends_with('\n'));
    let root = root();
    // APFS finds a little more room after it has said that there is none.
    let is_full = sh("cat /dev/zero > disk/fill
        for i in $(seq 4000); do head -c 4096 /dev/zero > disk/f$i || exit 0; done; exit 1");
    let stop = || {
        let mut stop = Command::new(echo());
        answered(
            stop.arg("--dir")
                .arg(&disk)
                .args(["stop", "--timeout", "200"]),
        )
    };
    let first = stop();
    client.wait().unwrap();
    sh("rm disk/f*");
    let second = stop();
    sh(&format!("sudo -n kill -9 {root}"));
    // It is unmounted at once, but not detached while a program reads the device, as `storagekitd` does for whoever lists
    // the Mac's disks. A service of CI's does now and then.
    eventually("nobody else reads the disk", || {
        let detached = sh(&format!("hdiutil detach -force {device}"));
        detached.status.success()
    });
    assert!(is_full.status.success(), "{is_full:?}");
    assert_eq!(first.status.code(), Some(1), "{first:?}");
    assert_eq!(second.status.code(), Some(1), "{second:?}");
}

#[cfg(target_os = "macos")]
#[test]
#[ignore = "it needs sudo without a password, as CI's Mac has"]
fn stop_names_what_refuses_the_signal_until_it_is_gone() {
    for killed in [&[][..], &["keeper", "pid"]] {
        let dir = session_dir();
        let run = |args: &[&str]| {
            let mut command = Command::new(echo());
            let out = command.arg("--dir").arg(dir.path()).args(args).output();
            let out = out.unwrap();
            let said = String::from_utf8_lossy(&out.stderr).into_owned();
            (out.status.code(), said)
        };
        // Another user's, which goes on as another process with another program.
        let go = dir.path().join("go");
        let gone = dir.path().join("gone");
        let script = format!(
            "sudo -n sh -c 'touch {up}; (until [ -e {go} ]; do sleep 0.1; done; sleep 25 & touch {gone}) &'",
            up = dir.path().join("up").display(),
            go = go.display(),
            gone = gone.display(),
        );
        let mut client = Command::new(echo())
            .env("ECHO_HARNESS_HANG", script)
            .arg("--dir")
            .arg(dir.path())
            .arg("hang")
            .spawn()
            .unwrap();
        eventually("it runs", || dir.path().join("up").exists());
        let record = std::fs::read_to_string(dir.path().join("daemon.json")).unwrap();
        let record: Value = serde_json::from_str(&record).unwrap();
        if !killed.is_empty() {
            kill(&record, killed);
        }
        client.kill().unwrap();
        client.wait().unwrap();
        let (code, said) = run(&["stop", "--timeout", "200"]);
        assert_eq!(code, Some(1), "{said}");
        assert!(said.contains(" ("), "{said}");
        std::fs::write(&go, "").unwrap();
        eventually("it goes on", || gone.exists());
        std::thread::sleep(std::time::Duration::from_millis(300));
        let (code, said) = run(&["stop"]);
        assert_eq!(code, Some(1), "{said}");
        assert!(said.contains("sleep ("), "{said}");
        assert!(dir.path().join("daemon.json").exists());
        let pids: Vec<_> = said.split(['(', ')']).skip(1).step_by(2).collect();
        let mut end = Command::new("sudo");
        end.args(["-n", "kill", "-9"]).args(&pids);
        assert!(end.status().unwrap().success(), "{pids:?}");
        eventually("nothing is left", || run(&["stop"]).0 == Some(0));
        assert!(!dir.path().join("daemon.json").exists());
    }
}

#[test]
fn a_daemon_ends_with_its_directory_even_while_a_request_holds_it() {
    let wedged = Wedged::start();
    std::fs::remove_dir_all(wedged.dir.path()).unwrap();
    eventually("everything has ended", || wedged.running() == 0);
}

#[test]
fn a_daemon_that_cannot_open_is_reported_at_once() {
    let dir = session_dir();
    // On a full disk, no log keeps why.
    #[cfg(target_os = "linux")]
    std::os::unix::fs::symlink("/dev/full", dir.path().join("log")).unwrap();
    let began = std::time::Instant::now();
    let out = Command::new(echo())
        .arg("--dir")
        .arg(dir.path())
        .arg("look")
        .env("ECHO_HARNESS_FAIL_OPEN", "1")
        .output()
        .unwrap();
    let took = began.elapsed();
    assert_eq!(out.status.code(), Some(1));
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(
        said.contains("the daemon did not start: echo-harness: told not to open"),
        "{said}"
    );
    // Not after the 10 s a start may take.
    assert!(took < std::time::Duration::from_secs(9), "took {took:?}");
}
