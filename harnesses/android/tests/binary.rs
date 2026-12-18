//! The built binary: harness-kit's conformance checker, and a request off a device, where every tool is missing.

use std::path::Path;
use std::process::Command;

use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_android-harness");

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
            "look",
            "screenshot",
            "tap",
            "swipe",
            "type",
            "key",
            "launch",
            "wait",
            "net",
            "steps",
            "stop"
        ]
    );
    let policy = &schema["policy"];
    assert_eq!(policy["additionalProperties"], false);
    let mut fields: Vec<&str> = policy["properties"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    fields.sort_unstable();
    assert_eq!(
        fields,
        [
            "dark",
            "deny",
            "light",
            "no_browser",
            "screen_idle_ms",
            "screen_lock",
            "wake"
        ]
    );
}

#[test]
fn off_a_device_a_look_says_what_could_not_run() {
    if Path::new("/system/bin/screencap").exists() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("session");
    let run = |args: &[&str]| {
        Command::new(BIN)
            .arg("--dir")
            .arg(&dir)
            .arg("--json")
            .args(args)
            .output()
            .unwrap()
    };
    let policy = r#"{"deny":["org.example.chat"]}"#;
    let out = run(&["--policy", policy, "look"]);
    let reply: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(out.status.code(), Some(1), "{reply}");
    assert_eq!(reply["stopped"]["reason"], "error");
    assert!(
        reply["stopped"]["detail"]
            .as_str()
            .unwrap()
            .contains("dumpsys could not run"),
        "{reply}"
    );
    // The daemon keeps its policy: another is refused.
    let out = run(&["--policy", r#"{"deny":["org.example"]}"#, "look"]);
    let reply: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(out.status.code(), Some(64));
    assert_eq!(
        reply["stopped"]["detail"],
        "the daemon runs with another policy; stop it first"
    );
    run(&["stop"]);
}

#[test]
fn contention_refuses_before_darkening_or_wake_and_stop_releases_the_reservation() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("screen.lock");
    let file = std::fs::File::create(&path).unwrap();
    file.try_lock().unwrap();
    let policy =
        serde_json::json!({"screen_lock":path,"screen_idle_ms":60000,"dark":true,"wake":true});
    let dir = tmp.path().join("session");
    let run = |cmd: &str| {
        Command::new(BIN)
            .arg("--dir")
            .arg(&dir)
            .args(["--json", "--policy", &policy.to_string(), cmd])
            .output()
            .unwrap()
    };
    let out = run("look");
    let reply: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(out.status.code(), Some(64), "{reply}");
    assert_eq!(reply["stopped"]["reason"], "refused");
    assert!(
        reply["stopped"]["detail"]
            .as_str()
            .unwrap()
            .contains("locked by another session")
    );
    assert!(!dir.join("reader.jar").exists());
    let gate = std::fs::File::open(path.with_added_extension("intent")).unwrap();
    assert!(gate.try_lock().is_err());
    assert!(run("stop").status.success());
    gate.try_lock().unwrap();
}

#[test]
fn ui_only_sessions_cannot_record_browser_requests() {
    let tmp = tempfile::tempdir().unwrap();
    let run = |cmd: &str| {
        Command::new(BIN)
            .arg("--dir")
            .arg(tmp.path())
            .args(["--json", "--policy", r#"{"no_browser":true}"#, cmd])
            .output()
            .unwrap()
    };
    let result = run("net");
    assert!(run("stop").status.success());
    assert_eq!(result.status.code(), Some(64));
    assert!(String::from_utf8_lossy(&result.stdout).contains("not recorded here"));
}
