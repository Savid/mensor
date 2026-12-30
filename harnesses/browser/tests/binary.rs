//! The built binary: harness-kit's conformance checker, its schema and policy, and a session through the client.

use std::path::Path;
use std::process::Command;

use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_browser-harness");

#[test]
fn the_binary_keeps_the_contract() {
    let report = harness_kit::conformance::check(Path::new(BIN));
    assert!(report.passed(), "{:#?}", report.failures());
}

/// A session's directory, in /tmp, not TMPDIR, so that its socket's path fits.
struct Session(tempfile::TempDir);

impl Session {
    fn run(&self, args: &[&str]) -> (i32, Value) {
        let mut command = Command::new(BIN);
        command.arg("--dir").arg(self.0.path()).arg("--json");
        let out = command.args(args).output().unwrap();
        let reply = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
        (out.status.code().unwrap_or(-1), reply)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.run(&["stop"]);
    }
}

#[test]
fn a_session_through_the_client_drives_a_browser_and_stop_closes_it() {
    assert!(
        std::env::var_os("CHROMIUM_BIN").is_some(),
        "this test needs CHROMIUM_BIN set to a Chromium or Chrome binary"
    );
    let session = Session(tempfile::tempdir_in("/tmp").unwrap());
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
    let (code, reply) = session.run(&["stop"]);
    assert_eq!(code, 0, "{reply}");
    assert_eq!(reply["stopped"]["detail"], "the browser was closed");
}

/// What `schema` prints under `policy`.
fn schema(policy: Option<&str>) -> Value {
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
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn what_takes_a_secret_is_there_only_with_its_policy_and_is_not_for_a_model() {
    let offered = |policy, name: &str| {
        let commands = schema(policy)["commands"].take();
        let mut commands = commands.as_array().unwrap().iter();
        let command = commands.find(|command| command["name"] == name)?;
        Some(command.get("offered").is_none())
    };
    let secrets = Some(r#"{"secrets": true}"#);
    for (name, without, with) in [
        ("field", None, Some(false)),
        ("fill", None, Some(false)),
        ("eval", Some(true), None),
        ("open", Some(true), Some(true)),
    ] {
        assert_eq!(
            (offered(None, name), offered(secrets, name)),
            (without, with),
            "{name}"
        );
    }
}

#[test]
fn sessions_are_independent_unless_a_profile_is_kept() {
    let sessions = |policy| schema(policy)["sessions"].as_str().unwrap().to_owned();
    assert_eq!(sessions(None), "independent");
    assert_eq!(sessions(Some(r#"{"downloads": "/tmp/d"}"#)), "independent");
    assert_eq!(
        sessions(Some(r#"{"profile": "/tmp/browser-harness-profile"}"#)),
        "shared"
    );
}
