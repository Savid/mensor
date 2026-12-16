//! The built binary: harness-kit's conformance checker, its schema and policy, and a session through the client.

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_browser-harness");

#[test]
fn the_binary_keeps_the_contract() {
    let report = harness_kit::conformance::check(Path::new(BIN));
    assert!(report.passed(), "{:#?}", report.failures());
}

#[test]
fn the_schema_offers_every_command_and_the_policy() {
    let out = Command::new(BIN).arg("schema").output().unwrap();
    let schema: Value = serde_json::from_slice(&out.stdout).unwrap();
    let names: Vec<&str> = schema["commands"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "open",
            "tabs",
            "tab",
            "close",
            "snapshot",
            "click",
            "type",
            "key",
            "scroll",
            "screenshot",
            "back",
            "forward",
            "wait",
            "dialog",
            "eval",
            "stop"
        ]
    );
    let policy = &schema["policy"]["properties"];
    for field in [
        "allow",
        "private",
        "downloads",
        "download_max",
        "eval",
        "profile",
    ] {
        assert!(policy.get(field).is_some(), "the policy has no {field}");
    }
    assert_eq!(policy["allow"]["narrow"], "within");
}

struct Session {
    dir: PathBuf,
    policy: String,
}

impl Session {
    fn run(&self, args: &[&str]) -> (i32, Value) {
        let out = Command::new(BIN)
            .arg("--dir")
            .arg(&self.dir)
            .args(["--json", "--policy", &self.policy])
            .args(args)
            .output()
            .unwrap();
        let reply = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
        (out.status.code().unwrap_or(-1), reply)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = Command::new(BIN)
            .arg("--dir")
            .arg(&self.dir)
            .arg("stop")
            .output();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn a_session_through_the_client_holds_to_its_policy() {
    if std::env::var_os("CHROMIUM_BIN").is_none() {
        assert!(std::env::var_os("CI").is_none(), "CI must set CHROMIUM_BIN");
        eprintln!("CHROMIUM_BIN is not set: skipped");
        return;
    }
    let session = Session {
        dir: std::path::Path::new("/tmp")
            .join(format!("browser-harness-bin-{}", std::process::id())),
        policy: r#"{"allow": ["example.org"]}"#.to_owned(),
    };
    // Refused before anything starts: not on the allow list, and private.
    let (code, reply) = session.run(&["open", "http://127.0.0.1:9/"]);
    assert_eq!(code, 64, "{reply}");
    assert!(
        reply["stopped"]["detail"]
            .as_str()
            .unwrap()
            .contains("not on the allow list"),
        "{reply}"
    );
    let (code, reply) = session.run(&["open", "--allow", "example.com", "about:blank"]);
    assert_eq!(code, 64, "{reply}");
    assert!(
        reply["stopped"]["detail"]
            .as_str()
            .unwrap()
            .contains("policy"),
        "{reply}"
    );
    let (code, reply) = session.run(&["open", "about:blank"]);
    assert_eq!(code, 0, "{reply}");
    assert!(
        reply["view"].as_str().unwrap().starts_with("tab t1: "),
        "{reply}"
    );
    let (code, reply) = session.run(&["tabs"]);
    assert_eq!(
        (code, reply["facts"]["tabs"].as_array().map(Vec::len)),
        (0, Some(1)),
        "{reply}"
    );
    // Another policy is refused while this daemon runs.
    let other = Command::new(BIN)
        .arg("--dir")
        .arg(&session.dir)
        .args(["--json", "--policy", "{}", "tabs"])
        .output()
        .unwrap();
    assert_eq!(other.status.code(), Some(64));
    let (code, reply) = session.run(&["stop"]);
    assert_eq!(code, 0, "{reply}");
    assert_eq!(reply["stopped"]["detail"], "the browser was closed");
}

#[test]
fn sessions_are_independent_unless_a_profile_is_kept() {
    let sessions = |policy: Option<&str>| {
        let mut command = Command::new(BIN);
        if let Some(policy) = policy {
            command.args(["--policy", policy]);
        }
        let out = command.arg("schema").output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let schema: Value = serde_json::from_slice(&out.stdout).unwrap();
        schema["sessions"].as_str().unwrap().to_owned()
    };
    assert_eq!(sessions(None), "independent");
    assert_eq!(
        sessions(Some(r#"{"allow": ["example.org"]}"#)),
        "independent"
    );
    assert_eq!(
        sessions(Some(r#"{"profile": "/tmp/browser-harness-profile"}"#)),
        "shared"
    );
}
