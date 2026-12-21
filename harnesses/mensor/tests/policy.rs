//! The built binary against harness-kit's conformance check, and what it refuses before it starts anything.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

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
fn a_policy_that_puts_one_api_at_two_places_makes_no_mind() {
    let dir = tempfile::tempdir().unwrap();
    let policy = json!({
        "models": [
            {"name": "a", "api": "chat", "url": "http://127.0.0.1:9/v1"},
            {"name": "b", "api": "responses", "url": "http://127.0.0.1:10/v1"},
        ],
        "hands": [{"name": "plain"}],
    });
    let (code, reply, _) = harness(
        dir.path(),
        &policy,
        &[
            "mind_make",
            "--name",
            "m",
            "--prompt",
            "Hi.",
            "--template",
            "plain",
            "--model",
            "a",
        ],
    );
    assert_eq!(code, 64, "{reply}");
    assert!(detail(&reply).contains("two urls"), "{reply}");
    harness(dir.path(), &policy, &["stop"]);
}
