//! The default configuration must never open a desktop, even for conformance checks.
use std::path::Path;
use std::process::Command;

const BIN: &str = env!("CARGO_BIN_EXE_desktop-harness");

#[test]
fn conforms_to_the_harness_contract() {
    let report = harness_kit::conformance::check(Path::new(BIN));
    assert!(report.passed(), "{:?}", report.failures());
}

#[test]
fn no_desktop_without_explicit_policy() {
    let dir = tempfile::tempdir().unwrap();
    let run = |cmd: &str| {
        Command::new(BIN)
            .env_clear()
            .arg("--dir")
            .arg(dir.path())
            .args(["--json", cmd])
            .output()
            .unwrap()
    };
    let observed = run("look");
    assert!(run("stop").status.success());
    assert_eq!(observed.status.code(), Some(64));
    assert!(String::from_utf8_lossy(&observed.stdout).contains("backend"));
}

#[test]
fn a_video_that_cannot_work_is_refused_at_the_start() {
    let dir = tempfile::tempdir().unwrap();
    for (policy, why) in [
        (r#"{"backend":"wayland","video":"/v"}"#, "go together"),
        (r#"{"backend":"wayland","video_viewer":1}"#, "go together"),
        (
            r#"{"backend":"x11","video":"/v","video_viewer":1}"#,
            "backend",
        ),
        (
            r#"{"backend":"wayland","video":"/v","video_viewer":1,"no_images":true}"#,
            "no_images",
        ),
        (
            r#"{"backend":"wayland","video":"/v","video_viewer":1,"allow":["Files"]}"#,
            "allow",
        ),
    ] {
        let started = Command::new(BIN)
            .env_clear()
            .arg("--dir")
            .arg(dir.path())
            .args(["--policy", policy, "--json", "status"])
            .output()
            .unwrap();
        let said = [started.stdout, started.stderr].concat();
        let said = String::from_utf8_lossy(&said);
        assert!(!started.status.success() && said.contains(why), "{said}");
    }
}
