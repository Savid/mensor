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
