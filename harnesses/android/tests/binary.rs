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
    for command in schema["commands"].as_array().unwrap() {
        let properties = &command["input"]["properties"];
        if command["name"] != "stop" {
            assert!(properties.get("allow").is_some() && properties.get("deny").is_some());
        }
    }
    let policy = &schema["policy"];
    assert_eq!(policy["additionalProperties"], false);
    assert_eq!(policy["properties"]["allow"]["narrow"], "within");
    assert_eq!(policy["properties"]["deny"]["narrow"], "adds");
}

#[test]
fn off_a_device_a_look_says_what_could_not_run() {
    if Path::new("/system/bin/screencap").exists() {
        return;
    }
    let dir =
        std::path::Path::new("/tmp").join(format!("android-harness-test-{}", std::process::id()));
    let run = |args: &[&str]| {
        Command::new(BIN)
            .arg("--dir")
            .arg(&dir)
            .arg("--json")
            .args(args)
            .output()
            .unwrap()
    };
    let policy = r#"{"allow":["com.android.settings"]}"#;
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
    // The daemon keeps its policy: a wider allow, or another policy, is refused.
    let out = run(&["look", "--allow", "org.example.app"]);
    assert_eq!(out.status.code(), Some(64));
    let out = run(&["--policy", r#"{"deny":["org.example"]}"#, "look"]);
    let reply: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(out.status.code(), Some(64));
    assert_eq!(
        reply["stopped"]["detail"],
        "the daemon runs with another policy; stop it first"
    );
    run(&["stop"]);
    let _ = std::fs::remove_dir_all(&dir);
}
