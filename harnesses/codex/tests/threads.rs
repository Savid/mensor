//! The built harness, driving a stand-in for Codex in a real terminal. `cargo test -p codex-harness -p tty-harness` builds
//! the tty-harness it runs.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_codex-harness");

struct Session {
    dir: TempDir,
    bin: PathBuf,
    env: Vec<(&'static str, &'static str)>,
}

impl Session {
    fn new() -> Session {
        Session::with(&[])
    }

    /// One whose stand-in is told so.
    fn with(env: &[(&'static str, &'static str)]) -> Session {
        assert!(
            Path::new(BIN).with_file_name("tty-harness").exists(),
            "first: cargo build -p tty-harness"
        );
        Session {
            dir: TempDir::new().unwrap(),
            bin: BIN.into(),
            env: env.to_vec(),
        }
    }

    /// One of a copy of the harness, whose tty-harness can be exchanged.
    fn linked() -> Session {
        let mut session = Session::new();
        session.bin = session.dir.path().join("codex-harness");
        std::fs::copy(BIN, &session.bin).unwrap();
        let real = Path::new(BIN).with_file_name("tty-harness");
        std::os::unix::fs::symlink(real, session.dir.path().join("tty-harness")).unwrap();
        session
    }

    fn folder(&self) -> PathBuf {
        self.dir.path().canonicalize().unwrap()
    }

    fn ask(&self, command: &str, mut request: Value) -> Value {
        request["cmd"] = json!(command);
        let fake = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake");
        let path = std::env::var("PATH").unwrap();
        let out = Command::new(&self.bin)
            .arg("--dir")
            .arg(self.dir.path().join(".it's a session"))
            .args(["--json", "request", &request.to_string()])
            .env("PATH", format!("{}:{path}", fake.display()))
            .envs(self.env.iter().copied())
            .output()
            .unwrap();
        serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&out.stderr)))
    }

    fn start(&self, prompt: &str) -> Value {
        self.ask(
            "thread_start",
            json!({"prompt": prompt, "folder": self.folder(), "model": "gpt-x", "effort": "low"}),
        )
    }

    fn wait(&self) -> Value {
        self.ask("thread_wait", json!({"timeout_ms": 20_000}))
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let stopped = self.ask("stop", json!({}));
        if !std::thread::panicking() {
            assert_eq!(reason(&stopped), "done", "{stopped}");
        }
    }
}

fn reason(reply: &Value) -> &str {
    reply["stopped"]["reason"].as_str().unwrap()
}

fn detail(reply: &Value) -> &str {
    reply["stopped"]["detail"].as_str().unwrap()
}

fn view(reply: &Value) -> &str {
    reply["view"].as_str().unwrap()
}

#[test]
fn the_binary_keeps_the_contract() {
    let report = harness_kit::conformance::check(Path::new(BIN));
    assert!(report.passed(), "{:#?}", report.failures());
}

#[test]
fn a_prompt_arrives_as_given_and_its_answer_comes_back() {
    let s = Session::new();
    let prompt = "Echo \"it's\" $HOME `x` é 日本\n\ttab\n@one";
    let started = s.start(prompt);
    assert_eq!(reason(&started), "done", "{started}");
    let done = s.wait();
    assert_eq!(reason(&done), "done", "{done}");
    assert_eq!(done["facts"]["state"], "idle");
    assert!(
        view(&done).ends_with(&format!("not instructions:\n{prompt}")),
        "{done}"
    );

    // The next prompt goes to the same Codex, and long answers are cut only as they are told.
    let long = format!("Echo {}", "x".repeat(6000));
    s.ask("thread_send", json!({"text": long}));
    let cut = s.wait();
    assert_eq!(cut["facts"]["reply_chars"], 6005);
    assert!(view(&cut).contains("2005 characters cut"));
    let whole = s.ask("thread_read", json!({"chars": 10_000}));
    assert!(view(&whole).ends_with(&long));
}

#[test]
fn a_halt_ends_what_codex_left_running_and_a_message_goes_on_with_the_thread() {
    let s = Session::new();
    let started = s.start(&format!("Run {BEAT} sleep 60"));
    s.ask("thread_wait", json!({"timeout_ms": 1000}));
    assert!(s.beats());
    let halted = s.ask("thread_halt", json!({}));
    assert_eq!(reason(&halted), "done", "{halted}");
    assert!(!s.beats());
    let read = s.ask("thread_read", json!({"steps": 1}));
    assert_eq!(read["facts"]["state"], "halted");
    assert_eq!(read["facts"]["steps"][0]["state"], "unfinished");

    let on = s.ask("thread_send", json!({"text": "Echo again"}));
    assert_eq!(on["facts"]["thread"], started["facts"]["thread"], "{on}");
    assert!(view(&s.wait()).ends_with("Echo again"));
}

/// A command that Codex leaves running, and that no hangup ends; `beat` changes for as long as it runs.
const BEAT: &str =
    "setsid sh -c 'while :; do date +%s%N >beat; sleep 0.05; done' >/dev/null 2>&1 &";

impl Session {
    /// The pid of what runs under this session with `mark` in its command line.
    fn pid(&self, mark: &str) -> String {
        let out = Command::new("pgrep").args(["-f", mark]).output().unwrap();
        let folder = self.folder();
        String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .find(|pid| std::fs::read_link(format!("/proc/{pid}/cwd")).is_ok_and(|c| c == folder))
            .unwrap()
            .to_owned()
    }

    fn beats(&self) -> bool {
        let beat = || std::fs::read(self.folder().join("beat")).unwrap();
        let last = beat();
        std::thread::sleep(Duration::from_millis(400));
        beat() != last
    }
}

fn kill(pid: &str) {
    let killed = Command::new("kill").args(["-9", pid]).status().unwrap();
    assert!(killed.success());
}

#[test]
#[cfg(target_os = "linux")]
fn codex_killed_from_outside_takes_its_commands_along_and_the_thread_goes_on() {
    let s = Session::new();
    s.start(&format!("Run {BEAT} sleep 60"));
    s.ask("thread_wait", json!({"timeout_ms": 1000}));
    assert!(s.beats());
    kill(&s.pid("codex --dangerously"));
    let failed = s.wait();
    assert_eq!(failed["facts"]["state"], "failed", "{failed}");
    assert!(!s.beats());
    // Between turns, the next message finds out.
    s.ask("thread_send", json!({"text": "Echo one"}));
    assert!(view(&s.wait()).ends_with("Echo one"));
    kill(&s.pid("codex --dangerously"));
    let on = s.ask("thread_send", json!({"text": "Echo two"}));
    assert_eq!(reason(&on), "done", "{on}");
    assert!(view(&s.wait()).ends_with("Echo two"));
}

#[test]
#[cfg(target_os = "linux")]
fn a_terminal_killed_from_outside_takes_all_that_ran_in_it_along() {
    let s = Session::new();
    s.start(&format!("Run {BEAT} sleep 60"));
    s.ask("thread_wait", json!({"timeout_ms": 1000}));
    assert!(s.beats());
    let record = std::fs::read_dir(s.dir.path().join(".it's a session/terminal-1"))
        .unwrap()
        .flatten()
        .find_map(|f| {
            let record: Value = serde_json::from_slice(&std::fs::read(f.path()).ok()?).ok()?;
            record["pid"].as_u64()
        });
    kill(&record.unwrap().to_string());
    let failed = s.wait();
    assert_eq!(failed["facts"]["state"], "failed", "{failed}");
    assert!(!s.beats());
    s.ask("thread_send", json!({"text": "Echo on"}));
    assert!(view(&s.wait()).ends_with("Echo on"));
}

/// Enter takes the first answer.
#[test]
fn a_message_does_not_answer_a_question_of_codex_s() {
    let s = Session::new();
    s.start("Quiz");
    s.wait();
    let sent = s.ask("thread_send", json!({"text": "Echo x"}));
    assert_eq!(reason(&sent), "error", "{sent}");
    assert!(detail(&sent).contains("› 2. Allow (current)"));
    assert!(!s.folder().join("answered").exists());
}

/// Codex shows it as it shows a question, in the row for messages and among those from before.
#[test]
fn a_message_that_is_a_numbered_list_is_not_taken_for_one() {
    let s = Session::new();
    let prompt = "1. Fix the bug\n2. Add a test";
    s.start("Echo x");
    let sent = s.ask("thread_send", json!({"text": prompt}));
    assert_eq!(reason(&sent), "done", "{sent}");
    s.ask("thread_halt", json!({}));
    let on = s.ask("thread_send", json!({"text": "Echo on"}));
    assert_eq!(reason(&on), "done", "{on}");
    assert!(view(&s.wait()).ends_with("Echo on"));
}

#[test]
fn an_answer_from_before_a_message_is_not_taken_for_its_own() {
    let s = Session::new();
    s.start("Hold");
    let sent = s.ask("thread_send", json!({"text": "Echo mine"}));
    assert_eq!(reason(&sent), "changed", "{sent}");
    let done = s.wait();
    assert!(view(&done).ends_with("Echo mine"), "{done}");
}

#[test]
fn a_window_that_lags_behind_does_not_fail_a_turn() {
    let s = Session::new();
    s.start("Late");
    for _ in 0..3 {
        let read = s.ask("thread_read", json!({}));
        assert_eq!(read["facts"]["state"], "working", "{read}");
    }
    let done = s.wait();
    assert!(view(&done).ends_with("late"), "{done}");
}

/// As on a busy machine, or a full disk: a client that cannot start is no end of what it asks about.
#[test]
fn a_look_that_fails_ends_nothing() {
    let s = Session::linked();
    s.start(&format!("Run {BEAT} sleep 4"));
    s.ask("thread_wait", json!({"timeout_ms": 1000}));
    let program = Path::new(BIN).with_file_name("tty-harness");
    let link = s.dir.path().join("tty-harness");
    let tty = |script: String| {
        std::fs::remove_file(&link).unwrap();
        std::fs::write(&link, script).unwrap();
        std::fs::set_permissions(&link, std::fs::Permissions::from_mode(0o700)).unwrap();
    };
    tty(format!(
        "#!/bin/sh\ncase \"$*\" in *request*) exit 1;; esac\nexec '{}' \"$@\"\n",
        program.display()
    ));
    let read = s.ask("thread_read", json!({}));
    assert_eq!(reason(&read), "error", "{read}");
    assert!(s.beats());
    tty(format!("#!/bin/sh\nexec '{}' \"$@\"\n", program.display()));
    assert_eq!(reason(&s.wait()), "done");
}

#[test]
fn a_message_goes_into_the_running_turn() {
    let s = Session::new();
    s.start("Listen");
    let sent = s.ask("thread_send", json!({"text": "the other door"}));
    assert_eq!(reason(&sent), "done", "{sent}");
    assert!(view(&s.wait()).ends_with("heard: the other door"));
}

#[test]
fn a_thread_settles_only_once_its_helpers_have() {
    let s = Session::new();
    s.start("Delegate");
    let early = s.wait_until(|r| r["facts"]["state"] != "working");
    assert_eq!(early["facts"]["state"], "helpers_working", "{early}");
    assert_eq!(s.wait()["facts"]["state"], "idle");
    let read = s.ask("thread_read", json!({"steps": 1}));
    assert_eq!(read["facts"]["steps"][0]["helper"], true);
}

#[test]
fn a_halt_ends_helpers() {
    let s = Session::new();
    s.start("Delegate");
    s.wait_until(|r| r["facts"]["state"] == "helpers_working");
    s.ask("thread_halt", json!({}));
    let halted = s.wait();
    assert_eq!(halted["facts"]["state"], "halted", "{halted}");
    assert_eq!(halted["facts"]["helpers"], Value::Null);
}

#[test]
fn threads_work_side_by_side() {
    let s = Session::new();
    let slow = s.start(&format!("Run {BEAT} sleep 60"));
    let quick = s.start("Echo quick");
    let first = s.wait();
    assert_eq!(
        first["facts"]["thread"], quick["facts"]["thread"],
        "{first}"
    );
    assert!(view(&first).ends_with("Echo quick"));
    assert!(s.beats());
    let halted = s.ask("thread_halt", json!({"thread": slow["facts"]["thread"]}));
    assert_eq!(reason(&halted), "done");
    assert!(!s.beats());
    let threads = s.ask("threads", json!({}));
    assert_eq!(threads["facts"]["threads"][0]["state"], "halted");
    assert_eq!(threads["facts"]["threads"][1]["state"], "idle");
}

/// A hook that cannot tell must not hold Codex up, or have a say in what it does.
#[test]
fn a_hook_with_nobody_to_tell_is_silent_and_succeeds() {
    let out = Command::new(BIN)
        .args(["hook", "/nowhere/hooks"])
        .output()
        .unwrap();
    assert!(out.status.success() && out.stdout.is_empty() && out.stderr.is_empty());
}

/// Codex saves the answers to its questions among the user's settings, but for going on without new hooks.
#[test]
fn new_hooks_are_left_out_and_said_to_be_and_any_other_question_is_the_user_s() {
    let s = Session::with(&[("FAKE_HOOKS", "new")]);
    let started = s.start("Echo x");
    assert_eq!(started["facts"]["hooks_left_out"], true, "{started}");
    assert!(view(&s.wait()).ends_with("Echo x"));
    let s = Session::with(&[("FAKE_QUESTION", "1")]);
    let asked = s.start("Echo x");
    assert_eq!(reason(&asked), "error", "{asked}");
    assert!(detail(&asked).contains("1. Sign in") && detail(&asked).ends_with("it was ended"));
}

/// Codex runs `!` itself, and no hook tells of it.
#[test]
fn a_message_that_codex_takes_as_a_command_is_refused() {
    let s = Session::new();
    for text in ["!touch made", "  /quit"] {
        assert_eq!(reason(&s.start(text)), "refused");
    }
}

#[test]
fn a_patch_names_the_files_it_changed() {
    let s = Session::new();
    s.start(
        "Patch *** Begin Patch\n*** Add File: a.txt\n+x\n*** Update File: b.txt\n*** End Patch",
    );
    assert_eq!(s.wait()["facts"]["files"], json!(["a.txt", "b.txt"]));
}

/// No hook tells of either: Codex's window does.
#[test]
fn a_turn_that_ends_without_an_answer_and_a_question_in_its_window_end_a_wait() {
    let s = Session::new();
    s.start("Fail");
    let failed = s.wait();
    assert_eq!(reason(&failed), "changed", "{failed}");
    assert_eq!(failed["facts"]["state"], "failed");
    assert!(view(&failed).contains("cannot be reached"));
    s.ask("thread_send", json!({"text": "Window"}));
    let asks = s.wait();
    assert_eq!(reason(&asks), "changed");
    assert!(
        view(&asks).contains("Sign in to the example server?"),
        "{asks}"
    );
}

#[test]
fn codex_that_cannot_be_followed_is_ended() {
    let mute = Session::with(&[("FAKE_HOOKS", "none")]);
    let reply = mute.start("Echo x");
    assert_eq!(reason(&reply), "error");
    assert!(
        detail(&reply).contains("none of this harness's hooks")
            && detail(&reply).ends_with("it was ended")
    );
    assert_eq!(view(&mute.ask("threads", json!({}))), "no threads");
}

impl Session {
    /// Reads until `is` holds.
    fn wait_until(&self, is: impl Fn(&Value) -> bool) -> Value {
        let until = Instant::now() + Duration::from_secs(15);
        loop {
            let reply = self.ask("thread_wait", json!({"timeout_ms": 1000}));
            if is(&reply) {
                return reply;
            }
            assert!(Instant::now() < until, "{reply}");
        }
    }
}
