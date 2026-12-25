//! The built binary against harness-kit's conformance check, and what it refuses before it starts anything.

use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const BIN: &str = env!("CARGO_BIN_EXE_mensor-harness");

/// Runs the harness on the session in `dir`, under `policy`: its exit code, its reply and what it wrote to stderr.
fn harness(dir: &Path, policy: &Value, args: &[&str]) -> (i32, Value, String) {
    let out = Command::new(BIN)
        .arg("--dir")
        .arg(dir.join("session"))
        .args(["--json", "--policy", &policy.to_string()])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    let reply = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    (out.status.code().unwrap(), reply, stderr)
}

fn detail(reply: &Value) -> &str {
    reply["stopped"]["detail"].as_str().unwrap_or_default()
}

#[test]
fn the_binary_keeps_the_contract_and_its_sessions_are_independent() {
    let report = harness_kit::conformance::check(Path::new(BIN));
    assert!(report.passed(), "{:#?}", report.failures());
    let out = Command::new(BIN).arg("schema").output().unwrap();
    let schema: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(schema["sessions"], "independent");
    // A watch socket is the session's own, so a policy with one leaves the sessions independent.
    let out = Command::new(BIN)
        .args(["--policy", r#"{"watch": "/w"}"#, "schema"])
        .output()
        .unwrap();
    let schema: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(schema["sessions"], "independent");
}

#[test]
fn a_policy_whose_harness_cannot_run_has_no_schema() {
    let dir = tempfile::tempdir().unwrap();
    let schema = |path: &str, policy: &str| {
        let inner = json!({"name": "inner", "path": path, "policy": policy});
        let policy = json!({"hands": [{"name": "h", "harnesses": [inner]}]});
        harness(dir.path(), &policy, &["schema"])
    };
    assert_eq!(schema(BIN, "{}").0, 0);
    let (code, _, why) = schema("/no/such-harness", "{}");
    assert!(
        code == 64 && why.contains("/no/such-harness"),
        "{code} {why}"
    );
    let (code, _, why) = schema(BIN, r#"{"max_mind": 3}"#);
    assert!(
        code == 64 && why.contains("\"max_mind\" is not one"),
        "{code} {why}"
    );
}

#[test]
fn a_request_outside_the_policy_is_refused_with_nothing_started() {
    let dir = tempfile::tempdir().unwrap();
    // A mensor that says it ran, and fails as a host that cannot start does.
    let mensor = dir.path().join("mensor");
    std::fs::write(
        &mensor,
        "#!/bin/sh\ntouch \"$(dirname \"$0\")/ran\"\necho 'mensor: the host could not start: boom' >&2\nexit 1\n",
    )
    .unwrap();
    std::fs::set_permissions(&mensor, std::fs::Permissions::from_mode(0o755)).unwrap();
    let policy = json!({
        "mensor": mensor,
        "models": [{"name": "local", "api": "chat", "url": "http://127.0.0.1:9/v1"}],
        "hands": [{"name": "plain"}],
    });
    let make = |name: &str, hand: &str, model: &str| {
        harness(
            dir.path(),
            &policy,
            &[
                "mind_make",
                "--name",
                name,
                "--prompt",
                "Judge.",
                "--template",
                hand,
                "--model",
                model,
            ],
        )
    };

    let (code, reply, _) = make("judge", "justice", "local");
    assert_eq!(code, 64, "{reply}");
    assert!(detail(&reply).contains("justice"), "{reply}");
    let (code, reply, _) = make("judge", "plain", "claude-opus-5-5");
    assert_eq!(code, 64, "{reply}");
    assert!(detail(&reply).contains("claude-opus-5-5"), "{reply}");
    // A fork's child's name is not one to make.
    let (code, reply, _) = make("judge.x1", "plain", "local");
    assert_eq!(code, 64, "{reply}");
    let (code, reply, _) = harness(
        dir.path(),
        &policy,
        &["mind_ask", "--mind", "judge", "hello"],
    );
    assert_eq!(code, 64, "{reply}");
    let (code, reply, _) = harness(dir.path(), &policy, &["minds"]);
    assert_eq!(code, 0, "{reply}");
    assert!(
        !dir.path().join("ran").exists(),
        "mensor ran for a refused request"
    );
    let folders = std::fs::read_dir(dir.path().join("session"))
        .unwrap()
        .filter(|e| e.as_ref().unwrap().file_type().unwrap().is_dir())
        .count();
    assert_eq!(folders, 0, "a deployment's folder was made");
    assert!(!dir.path().join("0").exists(), "a hands' folder was made");

    // Within the policy, the host is started, and why it failed is said.
    let (code, reply, _) = make("judge", "plain", "local");
    assert_eq!(code, 1, "{reply}");
    assert!(detail(&reply).contains("boom"), "{reply}");
    assert!(dir.path().join("ran").exists());
    let (code, _, _) = harness(dir.path(), &policy, &["stop"]);
    assert_eq!(code, 0);
}

#[test]
fn a_policy_that_cannot_run_stops_the_daemon_and_says_why() {
    let dir = tempfile::tempdir().unwrap();
    let model = |name: &str, api: &str, url: &str| json!({"name": name, "api": api, "url": url});
    for (policy, why) in [
        (
            json!({"models": [
                model("a", "chat", "http://127.0.0.1:9/v1"),
                model("b", "responses", "http://127.0.0.1:10/v1"),
            ]}),
            "two urls",
        ),
        (
            json!({"models": [model("a", "chat", "localhost:9/v1")]}),
            "http://",
        ),
    ] {
        let (code, _, stderr) = harness(dir.path(), &policy, &["minds"]);
        assert_eq!(code, 1, "{stderr}");
        assert!(stderr.contains(why), "{stderr}");
    }
}

#[test]
fn the_watch_socket_serves_128_watchers_and_cuts_one_whose_request_drags() {
    let dir = tempfile::tempdir().unwrap();
    let policy = json!({"watch": dir.path().join("w")});
    let (code, reply, _) = harness(dir.path(), &policy, &["minds"]);
    assert_eq!(code, 0, "{reply}");
    let socket = PathBuf::from(reply["facts"]["watch"].as_str().unwrap());
    assert_eq!(socket.parent(), Some(dir.path().join("w").as_path()));
    let began = Instant::now();
    let slow: Vec<UnixStream> = (0..128)
        .map(|_| UnixStream::connect(&socket).unwrap())
        .collect();
    // Each sends a byte of its request at a time, never the whole of it.
    let drips: Vec<UnixStream> = slow.iter().map(|s| s.try_clone().unwrap()).collect();
    std::thread::spawn(move || {
        for _ in 0..20 {
            for mut drip in &drips {
                let _ = drip.write_all(b"G");
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    });
    std::thread::sleep(Duration::from_millis(300));
    let mut last = UnixStream::connect(&socket).unwrap();
    last.write_all(b"GET /v1/minds HTTP/1.1\r\n\r\n").unwrap();
    let mut answer = String::new();
    last.read_to_string(&mut answer).unwrap();
    assert!(answer.starts_with("HTTP/1.1 503 too many"), "{answer}");
    for mut stream in slow {
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut answer = String::new();
        let _ = stream.read_to_string(&mut answer);
        assert!(answer.starts_with("HTTP/1.1 408 "), "{answer:?}");
    }
    assert!(
        began.elapsed() < Duration::from_secs(7),
        "{:?}",
        began.elapsed()
    );
    let (code, _, _) = harness(dir.path(), &policy, &["stop"]);
    assert_eq!(code, 0);
    assert!(!socket.exists());
}

#[test]
fn two_sessions_under_one_policy_each_serve_a_watch_socket_of_their_own_in_its_folder() {
    let (one, two) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let folder = one.path().join("w");
    let policy = json!({"watch": folder});
    let mut sockets: Vec<PathBuf> = [one.path(), two.path()]
        .iter()
        .map(|dir| {
            let (code, reply, _) = harness(dir, &policy, &["minds"]);
            assert_eq!(code, 0, "{reply}");
            PathBuf::from(reply["facts"]["watch"].as_str().unwrap())
        })
        .collect();
    sockets.sort();
    let mut served: Vec<PathBuf> = std::fs::read_dir(&folder)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    served.sort();
    assert_eq!(served, sockets);
    assert_ne!(sockets[0], sockets[1]);
    for socket in &sockets {
        let mut watcher = UnixStream::connect(socket).unwrap();
        watcher
            .write_all(b"GET /v1/minds HTTP/1.1\r\n\r\n")
            .unwrap();
        let mut answer = String::new();
        watcher.read_to_string(&mut answer).unwrap();
        // Served, with no host yet.
        assert!(answer.starts_with("HTTP/1.1 503 "), "{answer}");
    }
    // One whose daemon is killed is left, refusing, until the next session starts: it is removed, and no live one is.
    let record = std::fs::read(one.path().join("session/daemon.json")).unwrap();
    let pid = serde_json::from_slice::<Value>(&record).unwrap()["pid"].to_string();
    let killed = Command::new("kill").args(["-KILL", &pid]).status();
    assert!(killed.unwrap().success());
    let refused = || {
        let mut sockets = sockets.iter();
        sockets.any(|s| UnixStream::connect(s).is_err())
    };
    while !refused() {
        std::thread::sleep(Duration::from_millis(20));
    }
    let (code, reply, _) = harness(one.path(), &policy, &["minds"]);
    assert_eq!(code, 0, "{reply}");
    let live = || -> Vec<PathBuf> {
        let folder = std::fs::read_dir(&folder).unwrap();
        folder.map(|e| e.unwrap().path()).collect()
    };
    let began = Instant::now();
    while live().len() > 2 {
        assert!(began.elapsed() < Duration::from_secs(10), "{:?}", live());
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(live().len(), 2);
    assert!(live().iter().all(|s| UnixStream::connect(s).is_ok()));
    for dir in [one.path(), two.path()] {
        let (code, _, _) = harness(dir, &policy, &["stop"]);
        assert_eq!(code, 0);
    }
}
