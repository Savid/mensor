//! The harness on the very Mac it runs on, which has to be one that nobody uses, such as CI's.
#![cfg(target_os = "macos")]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// The program and its helper in a folder of their own, so that macOS has not met them before.
struct Harness(tempfile::TempDir);

impl Harness {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let helper = std::env::var_os("DESKTOP_HARNESS_APP").expect("the built helper's path");
        let copied = Command::new("/bin/cp")
            .arg("-R")
            .args([&helper, dir.path().as_os_str()])
            .status();
        assert!(copied.unwrap().success());
        let program = env!("CARGO_BIN_EXE_desktop-harness");
        fs::copy(program, dir.path().join("desktop-harness")).unwrap();
        Self(dir)
    }

    fn command(&self, args: &[&str]) -> Command {
        let policy = json!({"backend":"macos","launch":["com.apple.systempreferences"]});
        let mut command = Command::new(self.0.path().join("desktop-harness"));
        command
            .args(["--json", "--policy", &policy.to_string(), "--dir"])
            .arg(self.0.path().join("s"))
            .args(args);
        command
    }

    fn run(&self, args: &[&str]) -> Value {
        let out = self.command(args).output().unwrap();
        let mut reply: Value = serde_json::from_slice(&out.stdout).unwrap();
        reply.as_object_mut().unwrap().remove("media");
        eprintln!("{args:?}: {reply}");
        reply
    }

    /// Runs `command` on the newest picture until it is done: something on the screen may still move.
    fn act(&self, command: &[&str]) -> Value {
        for _ in 0..10 {
            let shown = self.run(&["screenshot"]);
            let Some(frame) = shown["facts"]["frame"].as_str() else {
                dismiss();
                continue;
            };
            let reply = self.run(&[&[command[0], "--frame", frame], &command[1..]].concat());
            if reply["code"] == 0 {
                return reply;
            }
        }
        panic!("{command:?} was never done");
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.run(&["stop"]);
    }
}

fn is_running(program: &str) -> bool {
    let found = Command::new("/usr/bin/pgrep").arg(program).output();
    found.unwrap().status.success()
}

/// Closes macOS's questions, which come when they like, outlive the helper that asked and stop everything.
fn dismiss() {
    let _ = Command::new("/usr/bin/killall")
        .args(["universalAccessAuthWarn", "UserNotificationCenter"])
        .stderr(Stdio::null())
        .status();
    std::thread::sleep(Duration::from_millis(500));
}

/// Lets the helper have an access, as a person would in System Settings.
fn allow(service: &str) {
    let row = format!(
        "INSERT OR REPLACE INTO access (service, client, client_type, auth_value, auth_reason, auth_version) \
         VALUES ('kTCCService{service}', 'io.github.savid.desktop-harness', 0, 2, 4, 1)"
    );
    let settings = "/Library/Application Support/com.apple.TCC/TCC.db";
    let done = Command::new("sudo")
        .args(["-n", "sqlite3", settings, &row])
        .status();
    assert!(done.unwrap().success());
}

/// From macOS 15 on it also asks at the first picture, and each month, whether the helper may go
/// without the system's window picker. CI's own image answers that for its agent in the same way.
fn allow_going_without_the_picker(helper: &Path) {
    let answers = "Library/Group Containers/group.com.apple.replayd/ScreenCaptureApprovals.plist";
    let answers = Path::new(&std::env::var_os("HOME").unwrap()).join(answers);
    fs::create_dir_all(answers.parent().unwrap()).unwrap();
    let done = Command::new("/usr/bin/defaults")
        .arg("write")
        .arg(answers)
        .arg(helper.canonicalize().unwrap())
        .args(["-date", "3024-01-01 00:00:00 +0000"])
        .status();
    assert!(done.unwrap().success());
    for keeper in ["cfprefsd", "replayd"] {
        let _ = Command::new("/usr/bin/killall")
            .arg(keeper)
            .stderr(Stdio::null())
            .status();
    }
}

/// How long ago macOS says a keyboard, mouse or trackpad was used, and how long ago there was input of any kind.
/// The first is asked for each kind of input: the clock of any kind also starts again at what a program posts.
fn idle() -> [Duration; 2] {
    let ask = "ObjC.import('CoreGraphics'); \
               const since = (of, kind) => $.CGEventSourceSecondsSinceLastEventType(of, kind); \
               const kinds = [1, 2, 3, 4, 5, 6, 7, 10, 11, 12, 22, 25, 26, 27]; \
               [Math.min(...kinds.map(kind => since(1, kind))), since(0, 0xffffffff)].join(' ')";
    let out = Command::new("/usr/bin/osascript")
        .args(["-l", "JavaScript", "-e", ask])
        .output()
        .unwrap();
    let said = String::from_utf8(out.stdout).unwrap();
    let mut said = said
        .split_whitespace()
        .map(|seconds| Duration::from_secs_f64(seconds.parse().unwrap()));
    [said.next().unwrap(), said.next().unwrap()]
}

/// A window with a line of text: see `live.swift`.
struct Line {
    app: Child,
    said: PathBuf,
}

impl Line {
    fn new(dir: &Path) -> Self {
        let (program, said) = (dir.join("line"), dir.join("said"));
        let source = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/live.swift");
        let built = Command::new("xcrun")
            .args(["swiftc", "-swift-version", "5", source, "-o"])
            .arg(&program)
            .status();
        assert!(built.unwrap().success());
        let app = Command::new(program).arg(&said).spawn().unwrap();
        let line = Self { app, said };
        eventually(|| line.said.exists());
        line
    }

    fn text(&self) -> String {
        fs::read_to_string(&self.said).unwrap()
    }
}

impl Drop for Line {
    fn drop(&mut self) {
        let _ = self.app.kill();
        let _ = self.app.wait();
    }
}

fn eventually(done: impl Fn() -> bool) {
    let began = Instant::now();
    while !done() {
        assert!(began.elapsed() < Duration::from_secs(30), "it never came");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
#[ignore = "takes the screen of a Mac that nobody uses, and sudo"]
fn it_asks_for_access_then_works_the_screen_as_no_person_would_and_stops_with_its_caller() {
    let harness = Harness::new();
    let asked = harness.run(&["state"]);
    assert_eq!(asked["stopped"]["reason"], "guard");
    let withheld = json!(["Accessibility", "Screen Recording"]);
    assert_eq!(asked["facts"]["missing_permissions"], withheld);

    // macOS shows one question at a time, and each stays when the helper has gone.
    let question = || is_running("universalAccessAuthWarn");
    eventually(question);
    allow("Accessibility");
    dismiss();
    assert!(!question());
    let asked = harness.run(&["state"]);
    let withheld = json!(["Screen Recording"]);
    assert_eq!(asked["facts"]["missing_permissions"], withheld);
    eventually(question);
    allow("ScreenCapture");
    let helper = "desktop-harness.app/Contents/MacOS/desktop-macos";
    allow_going_without_the_picker(&harness.0.path().join(helper));
    eventually(|| {
        dismiss();
        harness.run(&["state"])["stopped"]["reason"] == "done"
    });
    let line = Line::new(harness.0.path());
    let began = Instant::now();
    for command in [
        &["insert", "typed"][..],
        &["key", "a"],
        &["move", "--x", "300", "--y", "300"],
        &["scroll", "--x", "310", "--y", "300", "--direction", "down"],
        // The menu bar is a part of macOS that asks nothing.
        &["click", "--x", "700", "--y", "5"],
    ] {
        let sent = Instant::now();
        harness.act(command);
        let [person, any] = idle();
        assert!(any < sent.elapsed(), "{command:?} did not arrive");
        assert!(
            person > began.elapsed(),
            "{command:?} passes for a person's"
        );
    }
    eventually(|| line.text() == "typeda");

    // Its caller goes in the middle of a line.
    let shown = harness.run(&["screenshot"]);
    let frame = shown["facts"]["frame"].as_str().unwrap();
    let mut caller = harness
        .command(&["insert", "--submit", "--frame", frame, &"x".repeat(4000)])
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    eventually(|| line.text().len() > 50);
    caller.kill().unwrap();
    let seen = line.text().len();
    caller.wait().unwrap();
    harness.act(&["insert", "--submit", "end"]);
    eventually(|| line.text().ends_with('\n'));
    let text = line.text();
    let sent = text.strip_prefix("typeda").unwrap();
    let sent = sent.strip_suffix("end\n").unwrap();
    assert!(
        sent.len() < seen + 400 && sent.bytes().all(|c| c == b'x'),
        "{text}"
    );

    // Where access is given is for a person.
    let settings = "com.apple.systempreferences";
    harness.run(&["launch", settings]);
    eventually(|| harness.run(&["state"])["facts"]["frontmost_app"] == settings);
    eventually(|| {
        let shown = harness.run(&["screenshot"]);
        let Some(frame) = shown["facts"]["frame"].as_str() else {
            return false;
        };
        // Until its window has settled, it can be refused for that, or for a change.
        let refused = harness.run(&["key", "--frame", frame, "Tab"]);
        assert_ne!(refused["code"], 0);
        let why = refused["stopped"]["detail"].as_str().unwrap();
        why.starts_with("System Settings")
    });
    // Nor a click through the tint over it.
    let shown = harness.run(&["screenshot"]);
    let frame = shown["facts"]["frame"].as_str().unwrap();
    let refused = harness.run(&["click", "--frame", frame, "--x", "512", "--y", "400"]);
    let why = refused["stopped"]["detail"].as_str().unwrap();
    assert!(why.starts_with("System Settings"), "{why}");
}
