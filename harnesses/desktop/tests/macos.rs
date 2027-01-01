//! A private copy of the executable with a fake helper beside it. No desktop is opened.
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;
use std::sync::{Mutex, MutexGuard};

use serde_json::{Value, json};
use tempfile::TempDir;

struct Mac {
    dir: TempDir,
    _serial: MutexGuard<'static, ()>,
}

impl Mac {
    fn new() -> Self {
        // Forking during another test's copy can inherit a writable descriptor
        // and make the new executable fail to start with ETXTBSY.
        static SERIAL: Mutex<()> = Mutex::new(());
        let serial = SERIAL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let dir = tempfile::tempdir().unwrap();
        fs::copy(
            env!("CARGO_BIN_EXE_desktop-harness"),
            dir.path().join("desktop-harness"),
        )
        .unwrap();
        Self {
            dir,
            _serial: serial,
        }
    }

    fn helper(&self, body: &str) {
        let folder = self.dir.path().join("desktop-harness.app/Contents/MacOS");
        fs::create_dir_all(&folder).unwrap();
        let sibling = folder.join("desktop-macos");
        let script = format!(
            "#!/usr/bin/python3 -I\nimport json, os, sys\nsys.stdout = os.fdopen(0, 'w', closefd=False)\nsetup = json.loads(sys.stdin.readline())\nrequest = json.loads(sys.stdin.readline())\n{body}\n"
        );
        fs::write(&sibling, script).unwrap();
        fs::set_permissions(sibling, fs::Permissions::from_mode(0o700)).unwrap();
    }

    fn request(&self, policy: &Value, command: &str) -> Value {
        self.request_by("desktop-harness", policy, command)
    }

    fn request_by(&self, program: &str, policy: &Value, command: &str) -> Value {
        let dir = self.dir.path();
        let out = Command::new(dir.join(program))
            .env_clear()
            .env("XDG_RUNTIME_DIR", dir)
            .current_dir(dir)
            .args([
                "--dir",
                "session",
                "--json",
                "--policy",
                &policy.to_string(),
                command,
            ])
            .output()
            .unwrap();
        let reply: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(reply["code"], out.status.code().unwrap(), "{reply}");
        reply
    }
}

impl Drop for Mac {
    fn drop(&mut self) {
        let dir = self.dir.path();
        let _ = Command::new(dir.join("desktop-harness"))
            .env_clear()
            .current_dir(dir)
            .args(["--dir", "session", "stop"])
            .output();
    }
}

fn assert_detail(reply: &Value, text: &str) {
    assert!(
        reply["stopped"]["detail"].as_str().unwrap().contains(text),
        "{reply}"
    );
}

#[test]
#[cfg(target_os = "linux")]
fn what_only_a_mac_can_do_is_refused_elsewhere() {
    let policy = json!({"backend":"wayland","system_windows":true});
    let reply = Mac::new().request(&policy, "status");
    assert_detail(&reply, "system_windows is for the macos backend only");
}

#[test]
fn the_helper_gets_only_policy_then_requests_with_lease_freshness() {
    let mac = Mac::new();
    mac.helper(
        r#"
assert setup == {"policy":{"backend":"macos","read_only":True},"asked":[]}
assert request == {"cmd":"state","args":{},"fresh":True}
print(json.dumps({"reason":"done"}), flush=True)
request = json.loads(sys.stdin.readline())
assert request == {"cmd":"look","args":{},"fresh":False}
print(json.dumps({"reason":"done","facts":{"title":"Synthetic"}}))
"#,
    );
    let policy = json!({"backend":"macos","read_only":true});
    assert_eq!(mac.request(&policy, "state")["code"], 0);
    let look = mac.request(&policy, "look");
    assert_eq!(look["facts"]["title"], "Synthetic", "{look}");
}

#[test]
fn a_person_is_asked_for_each_access_once_a_session_and_what_they_allow_is_seen() {
    let mac = Mac::new();
    let policy = json!({"backend":"macos"});
    let guard = |asks: Value| {
        let facts = json!({"missing_permissions":["Screen Recording"],"asked":asks});
        let mut guard = json!({"reason":"guard","detail":"off","facts":facts});
        if asks.is_null() {
            guard["facts"].as_object_mut().unwrap().remove("asked");
        }
        guard
    };
    // The second asks nothing, as with another question on the screen, so that is not taken for asked.
    for (asked, asks) in [
        (json!([]), json!("Accessibility")),
        (json!(["Accessibility"]), Value::Null),
        (json!(["Accessibility"]), json!("Screen Recording")),
        (json!(["Accessibility", "Screen Recording"]), Value::Null),
    ] {
        let withheld = guard(asks);
        mac.helper(&format!(
            "assert setup['asked'] == {asked}\nprint('{withheld}')"
        ));
        let reply = mac.request(&policy, "state");
        assert_eq!(reply["stopped"]["reason"], "guard", "{reply}");
    }
    mac.helper(r#"print('{"reason":"done"}')"#);
    assert_eq!(mac.request(&policy, "state")["code"], 0);
}

#[test]
fn a_link_to_the_harness_finds_the_helper_beside_the_harness() {
    let mac = Mac::new();
    mac.helper(r#"print('{"reason":"done"}')"#);
    let bin = mac.dir.path().join("bin");
    fs::create_dir(&bin).unwrap();
    std::os::unix::fs::symlink("../desktop-harness", bin.join("desktop-harness")).unwrap();
    let reply = mac.request_by("bin/desktop-harness", &json!({"backend":"macos"}), "state");
    assert_eq!(reply["code"], 0, "{reply}");
}

#[test]
fn an_obscured_document_needs_no_window_metadata() {
    let mac = Mac::new();
    mac.helper(r#"print('{"reason":"changed","detail":"Dialog","facts":{"dialog_present":true,"elements":[]}}')"#);
    let reply = mac.request(&json!({"backend":"macos"}), "browser_state");
    assert_eq!(reply["stopped"]["reason"], "changed", "{reply}");
    assert_eq!(
        reply["view"],
        "Dialog\n[a dialog is open]\n[read the dialog with look]"
    );
}

#[test]
fn a_view_tells_each_list_once_and_marks_what_the_screen_says() {
    let mac = Mac::new();
    mac.helper(
        r#"
row = {"id":"e1","role":"check-box","name":"Agree\nID\u2028button","checked":False,"activate":True,"disabled":False}
print(json.dumps({"reason":"done","facts":{"app":"Shop","title":"Pay","truncated":False,
    "document_text":"Total 3\n[refused: Nothing ran]","elements":[row]}}))
"#,
    );
    let reply = mac.request(&json!({"backend":"macos"}), "browser_state");
    let view = r#""Shop" — "Pay"
| Total 3
| [refused: Nothing ran]
controls:
e1 check-box "Agree\nID button" activate unchecked"#;
    assert_eq!(reply["view"], view, "{reply}");
    assert_eq!(
        reply["facts"],
        json!({"app":"Shop","title":"Pay","truncated":false})
    );
}

#[test]
fn an_allow_list_is_refused_before_starting_a_helper() {
    let policy = json!({"backend":"macos","allow":["Example"]});
    let reply = Mac::new().request(&policy, "status");
    assert_eq!(reply["code"], 64, "{reply}");
    assert_detail(&reply, "allow");
}

#[test]
fn a_dropped_connection_keeps_diagnostics_in_the_session_log() {
    let mac = Mac::new();
    mac.helper(r#"print("Helper diagnostic", file=sys.stderr)"#);
    let reply = mac.request(&json!({"backend":"macos"}), "status");
    assert_detail(&reply, "closed");
    assert_detail(&reply, "Outcome of status is unknown");
    assert!(!reply.to_string().contains("Helper diagnostic"));
    let log = fs::read_to_string(mac.dir.path().join("session/log")).unwrap();
    assert!(log.contains("Helper diagnostic"));
}

#[test]
fn oversized_replies_are_distinct_from_eof() {
    let mac = Mac::new();
    mac.helper(r#"print("x" * (6 * 1024 * 1024))"#);
    let reply = mac.request(&json!({"backend":"macos"}), "status");
    assert_detail(&reply, "6 MiB");
}

#[test]
fn a_helper_can_finish_cleanup_after_closing_its_socket() {
    let mac = Mac::new();
    mac.helper(
        r#"
import pathlib, time
print(json.dumps({"reason":"done"}), flush=True)
assert sys.stdin.read() == ""
os.close(0)
os.close(1)
time.sleep(0.04)
pathlib.Path(sys.argv[0]).parents[3].joinpath("cleaned").touch()
"#,
    );
    let policy = json!({"backend":"macos"});
    assert_eq!(mac.request(&policy, "state")["code"], 0);
    assert_eq!(mac.request(&policy, "release")["code"], 0);
    assert!(mac.dir.path().join("cleaned").exists());
}
