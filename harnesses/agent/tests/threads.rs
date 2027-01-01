//! The built harness, driving a stand-in for Codex in a real terminal. `cargo test -p agent-harness -p tty-harness` builds
//! the tty-harness it runs.

use std::cell::OnceCell;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_agent-harness");

struct Session {
    dir: TempDir,
    bin: PathBuf,
    env: Vec<(&'static str, &'static str)>,
    /// The first thread's id.
    thread: OnceCell<Value>,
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
            thread: OnceCell::new(),
        }
    }

    /// One of a copy of the harness, whose tty-harness can be exchanged.
    fn linked() -> Session {
        let mut session = Session::new();
        session.bin = session.dir.path().join("agent-harness");
        sh("cp \"$1\" \"$2\"", BIN, &session.bin);
        let real = Path::new(BIN).with_file_name("tty-harness");
        std::os::unix::fs::symlink(real, session.dir.path().join("tty-harness")).unwrap();
        session
    }

    /// Puts `script` in the place of its tty-harness.
    fn exchange(&self, script: &str) {
        let link = self.dir.path().join("tty-harness");
        let write = "printf %s \"$1\" >\"$2.new\" && chmod 700 \"$2.new\" && mv \"$2.new\" \"$2\"";
        sh(write, script, &link);
    }

    fn folder(&self) -> PathBuf {
        self.dir.path().canonicalize().unwrap()
    }

    fn ask(&self, command: &str, request: Value) -> Value {
        let out = self.client(command, request).output().unwrap();
        serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&out.stderr)))
    }

    fn client(&self, command: &str, mut request: Value) -> Command {
        request["cmd"] = json!(command);
        let fake = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake");
        let path = std::env::var("PATH").unwrap();
        let mut client = Command::new(&self.bin);
        client
            .arg("--dir")
            .arg(self.dir.path().join(".it's a session"))
            .args(["--json", "request", &request.to_string()])
            .env("PATH", format!("{}:{path}", fake.display()))
            .envs(self.env.iter().copied());
        client
    }

    fn start(&self, prompt: &str) -> Value {
        let started = self.ask(
            "thread_start",
            json!({"prompt": prompt, "folder": self.folder(), "model": "gpt-x", "effort": "low"}),
        );
        let _ = self.thread.set(started["facts"]["thread"].clone());
        started
    }

    fn send(&self, text: &str) -> Value {
        self.ask(
            "thread_send",
            json!({"thread": self.thread.get(), "text": text}),
        )
    }

    fn read(&self) -> Value {
        self.ask(
            "thread_read",
            json!({"thread": self.thread.get(), "chars": 10_000, "steps": 1}),
        )
    }

    fn wait(&self) -> Value {
        self.wait_ms(30_000)
    }

    fn wait_ms(&self, most: u32) -> Value {
        self.ask("thread_wait", json!({"timeout_ms": most}))
    }

    fn halt(&self) -> Value {
        self.ask("thread_halt", json!({}))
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

/// The state of the first thread that a wait tells of.
fn state(reply: &Value) -> &Value {
    &reply["facts"]["threads"][0]["state"]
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
    assert_eq!(state(&done), "idle");
    assert!(
        view(&done).ends_with(&format!("not instructions:\n{prompt}")),
        "{done}"
    );

    // The next prompt goes to the same Codex, and long answers are cut only as they are told.
    let long = format!("Echo {}", "x".repeat(6000));
    s.send(&long);
    let cut = s.wait();
    assert_eq!(cut["facts"]["threads"][0]["reply_chars"], 6005);
    assert!(view(&cut).contains("2005 characters cut"));
    let whole = s.read();
    assert!(view(&whole).ends_with(&long));
}

#[test]
fn a_halt_ends_what_codex_left_running_and_a_message_goes_on_with_the_thread() {
    let s = Session::new();
    let started = s.start(&format!("Run {BEAT} sleep 60"));
    s.wait_ms(1000);
    assert!(s.beats());
    let halted = s.halt();
    assert_eq!(reason(&halted), "done", "{halted}");
    assert!(!s.beats());
    let read = s.read();
    assert_eq!(reason(&read), "changed", "{read}");
    assert_eq!(read["facts"]["state"], "interrupted");
    assert_eq!(read["facts"]["steps"][0]["state"], "unfinished");

    let on = s.send("Echo again");
    assert_eq!(on["facts"]["thread"], started["facts"]["thread"], "{on}");
    assert!(view(&s.wait()).ends_with("Echo again"));
}

/// A command that Codex leaves running, and that no hangup ends; `beat` grows for as long as it runs. macOS has no program
/// `setsid`.
const BEAT: &str = "perl -MPOSIX -e 'POSIX::setsid(); exec @ARGV' \
                    sh -c 'while :; do echo >>beat; sleep 0.05; done' >/dev/null 2>&1 &";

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

/// Has a shell make the program `to`. Were it written here, a test that starts something in that moment would pass on the
/// open file, and the program could not be run (`ETXTBSY`).
fn sh(script: &str, from: &str, to: &Path) {
    let mut shell = Command::new("sh");
    let made = shell.args(["-c", script, "sh", from]).arg(to).status();
    assert!(made.unwrap().success());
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
    s.wait_ms(1000);
    assert!(s.beats());
    kill(&s.pid("codex --dangerously"));
    let failed = s.wait();
    assert_eq!(state(&failed), "error", "{failed}");
    assert!(!s.beats());
    // Between turns, the next message finds out.
    s.send("Echo one");
    assert!(view(&s.wait()).ends_with("Echo one"));
    kill(&s.pid("codex --dangerously"));
    let on = s.send("Echo two");
    assert_eq!(reason(&on), "done", "{on}");
    assert!(view(&s.wait()).ends_with("Echo two"));
}

/// Enter takes the first answer.
#[test]
fn a_message_does_not_answer_a_question_of_codex_s() {
    let s = Session::new();
    s.start("Quiz");
    s.wait();
    let sent = s.send("Echo x");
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
    let sent = s.send(prompt);
    assert_eq!(reason(&sent), "done", "{sent}");
    s.halt();
    let on = s.send("Echo on");
    assert_eq!(reason(&on), "done", "{on}");
    assert!(view(&s.wait()).ends_with("Echo on"));
}

#[test]
fn an_answer_from_before_a_message_is_not_taken_for_its_own() {
    let s = Session::new();
    s.start("Hold");
    let sent = s.send("Echo mine");
    assert_eq!(reason(&sent), "changed", "{sent}");
    let done = s.wait();
    assert!(view(&done).ends_with("Echo mine"), "{done}");
}

#[test]
fn a_window_that_lags_behind_does_not_fail_a_turn() {
    let s = Session::new();
    s.start("Late");
    let done = s.wait();
    assert!(view(&done).ends_with("late"), "{done}");
}

/// As on a busy machine, or a full disk: a client that cannot start is no end of what it asks about.
#[test]
fn a_look_that_fails_ends_nothing() {
    let s = Session::linked();
    s.start(&format!("Run {BEAT} sleep 4"));
    s.wait_ms(1000);
    let program = Path::new(BIN).with_file_name("tty-harness");
    s.exchange(&format!(
        "#!/bin/sh\ncase \"$*\" in *request*) exit 1;; esac\nexec '{}' \"$@\"\n",
        program.display()
    ));
    let read = s.read();
    assert_eq!(reason(&read), "error", "{read}");
    assert!(s.beats());
    s.exchange(&format!("#!/bin/sh\nexec '{}' \"$@\"\n", program.display()));
    assert_eq!(reason(&s.wait()), "done");
}

#[test]
fn a_message_goes_into_the_running_turn() {
    let s = Session::new();
    s.start("Listen");
    let sent = s.send("the other door");
    assert_eq!(reason(&sent), "done", "{sent}");
    assert!(view(&s.wait()).ends_with("heard: the other door"));
}

#[test]
fn a_thread_settles_only_once_its_helpers_have() {
    let s = Session::new();
    s.start("Delegate");
    s.until_helpers_work();
    let done = s.wait();
    assert_eq!(state(&done), "idle", "{done}");
    assert!(view(&done).ends_with("delegated"));
    let read = s.read();
    let helper = &read["facts"]["helpers"][0];
    assert_eq!(helper["state"], "idle", "{read}");
    assert_eq!(read["facts"]["steps"][0]["helper"], helper["helper"]);
}

/// A helper's report wakes its thread, and no hook tells of that. The answer from before is not the last.
#[test]
fn a_helper_s_report_that_wakes_its_thread_is_waited_for() {
    let s = Session::new();
    s.start("Wake");
    s.until_helpers_work();
    let done = s.wait();
    assert_eq!(reason(&done), "done", "{done}");
    assert!(view(&done).ends_with("final"), "{done}");
    assert!(done["facts"]["threads"][0]["elapsed_s"].as_u64() > Some(10));
}

/// Codex tells of a helper's start once, and of the end of each of its turns.
#[test]
fn a_helper_at_its_second_task_is_waited_for() {
    let s = Session::new();
    s.start("Twice");
    s.until_helpers_work();
    let early = s.wait_ms(16_000);
    assert_eq!(reason(&early), "bound", "{early}");
    assert_eq!(state(&early), "helpers_working");
}

impl Session {
    /// The helpers under the first thread.
    fn helpers(&self) -> Vec<Value> {
        let read = self.read();
        read["facts"]["helpers"].as_array().unwrap().clone()
    }
}

/// No hook tells of its end, but the one of the call that interrupts it does. One of its steps is told of after that. One
/// that names itself goes on to its own end.
#[test]
fn a_helper_that_another_interrupts_is_not_waited_for() {
    for tool in ["interrupt_agent", "stop_agent"] {
        let s = Session::new();
        let thread = s.start(&format!("Family {tool}"))["facts"]["thread"].clone();
        assert_eq!(state(&s.wait()), "idle", "{tool}");
        let helpers = s.helpers();
        assert_eq!(helpers[0]["name"], "/root/one");
        assert_eq!(helpers[0]["under"], thread);
        assert_eq!(helpers[1]["name"], "/root/one/two");
        assert_eq!(helpers[1]["under"], helpers[0]["helper"]);
        let entries = s.record(20_000);
        assert_eq!(ends(&entries, &helpers[0]["helper"]), ["idle"]);
        // Its turn may have ended by itself a moment before, which is told after that.
        let late: &[_] = match tool {
            "stop_agent" => &["interrupted", "idle"],
            _ => &["interrupted"],
        };
        assert_eq!(ends(&entries, &helpers[1]["helper"]), late);
        let began = json!({"kind": "turn", "state": "working", "helper": helpers[1]["helper"]});
        assert_eq!(those(&entries, &began).len(), 1);
    }
}

/// Helpers asked for at once can not be told apart, and a call that failed is none's.
#[test]
fn who_started_a_helper_is_said_only_if_it_is_sure() {
    let s = Session::new();
    let thread = s.start("Pair")["facts"]["thread"].clone();
    assert_eq!(state(&s.wait()), "idle");
    s.send("Delegate");
    s.wait();
    let helpers = s.helpers();
    let named: Vec<_> = helpers.iter().map(|a| a["name"].as_str()).collect();
    let [asks, next, one] = ["/root/asks", "/root/next", "/root/one"].map(Some);
    assert_eq!(named, [asks, None, None, None, None, next, one]);
    let under: Vec<_> = helpers.iter().map(|a| &a["under"]).collect();
    let (by, none) = (&thread, &Value::Null);
    assert_eq!(under, [by, by, by, none, none, by, by]);
}

/// With no thread beside this one, a name means one helper, whoever started it.
#[test]
fn a_helper_that_one_of_unknown_origin_interrupts_is_not_waited_for() {
    let s = Session::new();
    s.start("Apart");
    let done = s.wait();
    assert_eq!(state(&done), "idle", "{done}");
    let helpers = s.helpers();
    assert_eq!(helpers[1].get("under"), None, "{helpers:#?}");
    assert_eq!(helpers[3]["state"], "interrupted");
}

/// It is not known which of its own two the thread means. The one that has the name is of a thread beside it.
#[test]
fn an_interrupt_by_name_ends_no_helper_of_another_thread() {
    let s = Session::new();
    s.start("Strangers");
    s.until_helpers_work();
    let helpers = s.helpers();
    assert_eq!(helpers[3]["name"], "/root/one", "{helpers:#?}");
    assert!(helpers.iter().all(|h| h["state"] == "working"));
}

#[test]
fn a_helper_that_a_script_starts_after_its_turn_is_not_taken_for_another_s() {
    let s = Session::new();
    s.start("Script");
    s.until_helpers_work();
    s.send("Slow");
    s.wait();
    let helpers = s.helpers();
    for late in &helpers[1..] {
        assert_eq!(late.get("under"), None, "{helpers:#?}");
    }
    assert_eq!(helpers.len(), 3);
}

#[test]
fn a_thread_that_codex_s_window_starts_is_a_helper_under_its_own() {
    let s = Session::new();
    let thread = s.start("Beside")["facts"]["thread"].clone();
    s.until_helpers_work();
    let done = s.wait();
    assert_eq!(state(&done), "idle", "{done}");
    assert!(view(&done).ends_with("started it"));
    assert_eq!(s.helpers()[0]["name"], "side");
    let entries = s.record(1000);
    let replies = those(&entries, &json!({"reply": "SIDE"}));
    assert_eq!(replies.len(), 1);
    let whose = json!({"helper": replies[0]["helper"], "under": thread, "task": "the task"});
    assert_eq!(those(&entries, &whose).len(), 1);
}

impl Session {
    /// The first thread's record, read in pages of `bytes`.
    fn record(&self, bytes: u32) -> Vec<Value> {
        let mut entries = Vec::new();
        loop {
            let page = self.ask(
                "thread_record",
                json!({"thread": self.thread.get(), "after": entries.len(), "bytes": bytes}),
            );
            assert_eq!(reason(&page), "done", "{page}");
            entries.extend(page["facts"]["entries"].as_array().unwrap().iter().cloned());
            assert_eq!(page["facts"]["next"], entries.len());
            if page["facts"]["last"] == entries.len() {
                return entries;
            }
        }
    }
}

/// The entries that say all this.
fn those<'a>(entries: &'a [Value], what: &Value) -> Vec<&'a Value> {
    let what = what.as_object().unwrap();
    let says = |entry: &&Value| what.iter().all(|(name, value)| entry[name] == *value);
    entries.iter().filter(says).collect()
}

#[test]
fn the_record_holds_every_step_whole_and_in_order() {
    let s = Session::new();
    s.start("Steps 120");
    s.wait();
    s.send("Run head -c 20000 /dev/zero | tr '\\0' x");
    s.wait();
    let entries = s.record(5000);
    let numbers: Vec<_> = entries.iter().map(|e| e["n"].as_u64().unwrap()).collect();
    assert!(numbers.into_iter().eq(1..=entries.len() as u64));
    let done = those(&entries, &json!({"kind": "step", "state": "done"}));
    assert_eq!(done.len(), 121);
    for (at, step) in done[..120].iter().enumerate() {
        assert_eq!(step["result"], format!("{at}\n"));
    }
    assert_eq!(done[120]["result"].as_str().unwrap().len(), 20_000);
    let turns = those(&entries, &json!({"kind": "turn", "state": "idle"}));
    assert_eq!(turns[0]["reply"], "counted");
    assert_eq!(s.record(1), entries);
}

/// The ends of the turns of `helper`, or of the thread.
fn ends(entries: &[Value], helper: &Value) -> Vec<String> {
    let turns = those(entries, &json!({"kind": "turn", "helper": helper}));
    let states = turns.iter().map(|e| e["state"].as_str().unwrap());
    states
        .filter(|s| *s != "working")
        .map(str::to_owned)
        .collect()
}

#[test]
#[cfg(target_os = "linux")]
fn a_turn_is_recorded_to_end_once() {
    let s = Session::new();
    s.start("Run sleep 60");
    s.wait_ms(1000);
    kill(&s.pid("codex --dangerously"));
    assert_eq!(state(&s.wait()), "error");
    assert_eq!(ends(&s.record(20_000), &Value::Null), ["error"]);
    // Here only a helper under it is cut short.
    s.send("Delegate");
    s.until_helpers_work();
    kill(&s.pid("codex --dangerously"));
    let failed = s.wait();
    assert_eq!(state(&failed), "error", "{failed}");
    let entries = s.record(20_000);
    assert_eq!(ends(&entries, &Value::Null), ["error", "idle"]);
    assert_eq!(ends(&entries, &s.helpers()[0]["helper"]), ["interrupted"]);
}

/// Codex cuts a command's, but not what an MCP server answered. This stand-in cuts nothing.
#[test]
fn a_step_with_a_huge_result_ends_in_the_record_too() {
    let s = Session::new();
    s.start("Run head -c 17000000 /dev/zero | tr '\\0' x");
    s.wait();
    let done = json!({"kind": "step", "state": "done", "result": "(too long to keep)"});
    assert_eq!(those(&s.record(20_000), &done).len(), 1);
}

/// Its terminal hangs, or its client fails.
#[test]
fn a_thread_whose_terminal_does_not_answer_holds_up_no_other() {
    for broken in ["exec sleep 60", "exit 1"] {
        let s = Session::linked();
        s.start("Run sleep 60");
        s.start("Run sleep 2; echo two");
        let program = Path::new(BIN).with_file_name("tty-harness");
        let script = format!(
            "#!/bin/sh\ncase \"$*\" in *tty/1*request*) {broken};; esac\nexec '{}' \"$@\"\n",
            program.display()
        );
        s.exchange(&script);
        let asked = Instant::now();
        let done = s.wait();
        assert!(asked.elapsed() < Duration::from_secs(20), "{broken}");
        assert_eq!(reason(&done), "done", "{done}");
        assert!(view(&done).ends_with("two"), "{done}");
        assert!(done["facts"]["threads"][0]["unseen"].is_string(), "{done}");
    }
}

/// The look at the first thread's terminal takes until after the second's turn, and after the caller's end.
#[test]
fn an_answer_whose_caller_has_gone_is_given_to_the_next() {
    let s = Session::linked();
    s.start("Run sleep 60");
    s.start("Run sleep 2; echo two");
    let program = Path::new(BIN).with_file_name("tty-harness");
    s.exchange(&format!(
        "#!/bin/sh\ncase \"$*\" in *tty/1*request*) exec sleep 60;; esac\nexec '{}' \"$@\"\n",
        program.display()
    ));
    let mut gone = s.client("thread_wait", json!({})).spawn().unwrap();
    std::thread::sleep(Duration::from_secs(1));
    gone.kill().unwrap();
    gone.wait().unwrap();
    let done = s.wait();
    assert!(view(&done).ends_with("two"), "{done}");
}

/// It would work with all its user's rights, and nobody would have its id.
#[test]
fn a_start_whose_caller_has_gone_leaves_nothing_at_work() {
    let s = Session::new();
    s.ask("threads", json!({}));
    for ms in [100, 400, 700] {
        let prompt = format!("Run {BEAT} sleep 60");
        let request = json!({"prompt": prompt, "folder": s.folder()});
        let mut gone = s.client("thread_start", request).spawn().unwrap();
        std::thread::sleep(Duration::from_millis(ms));
        gone.kill().unwrap();
        gone.wait().unwrap();
        assert_eq!(view(&s.ask("threads", json!({}))), "no threads", "{ms}");
        // It may have had the prompt by then, and was ended.
        assert!(!s.folder().join("beat").exists() || !s.beats());
    }
}

#[test]
fn a_message_whose_caller_has_gone_is_not_typed() {
    let s = Session::linked();
    s.start("Echo x");
    s.wait();
    let program = Path::new(BIN).with_file_name("tty-harness");
    s.exchange(&format!(
        "#!/bin/sh\ncase \"$*\" in *request*) sleep 1;; esac\nexec '{}' \"$@\"\n",
        program.display()
    ));
    let request = json!({"thread": s.thread.get(), "text": "Echo late"});
    let mut gone = s.client("thread_send", request).spawn().unwrap();
    std::thread::sleep(Duration::from_millis(400));
    gone.kill().unwrap();
    gone.wait().unwrap();
    let prompts = those(&s.record(20_000), &json!({"state": "working"})).len();
    assert_eq!(prompts, 1);
}

/// A terminal's own folder needs more room than the session's.
#[test]
fn a_session_s_path_with_no_room_for_its_terminals_is_refused_at_once() {
    let most = if cfg!(target_os = "linux") { 107 } else { 103 };
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let within = dir.path().canonicalize().unwrap();
    for (room, holds) in [("/tty/99999/sock", false), ("/tty/999999/sock", true)] {
        let name = most - room.len() - within.as_os_str().len() - 1;
        let out = Command::new(BIN)
            .arg("--dir")
            .arg(within.join("d".repeat(name)))
            .args(["--json", "threads"])
            .output()
            .unwrap();
        let said = String::from_utf8([out.stdout, out.stderr].concat()).unwrap();
        assert_eq!(out.status.success(), holds, "{said}");
        assert_eq!(said.contains("too long"), !holds, "{said}");
    }
}

/// The key that enters it fails, as on a busy machine, so it still stands where the next is pasted.
#[test]
fn a_message_that_was_not_entered_is_no_part_of_the_next() {
    for env in [&[][..], &[("FAKE_KEYS", "other")]] {
        let mut s = Session::linked();
        s.env = env.to_vec();
        s.start("Echo x");
        let program = Path::new(BIN).with_file_name("tty-harness");
        s.exchange(&format!(
            "#!/bin/sh\ncase \"$*\" in *request*) asked=$(cat);; *) exec '{0}' \"$@\";; esac\n\
             case \"$asked\" in *'\"keys\"'*) exit 1;; esac\nprintf '%s\\n' \"$asked\" | '{0}' \"$@\"\n",
            program.display()
        ));
        let failed = s.send("Echo one\nmore");
        assert_eq!(reason(&failed), "error", "{failed}");
        s.exchange(&format!("#!/bin/sh\nexec '{}' \"$@\"\n", program.display()));
        let mut sent = s.send("Echo two");
        if !env.is_empty() {
            // Its keys are not Codex's own, so the message cannot be taken out.
            assert!(detail(&sent).contains("`thread_halt`"), "{sent}");
            s.halt();
            sent = s.send("Echo two");
        }
        assert_eq!(reason(&sent), "done", "{sent}");
        s.wait();
        let prompts = those(&s.record(20_000), &json!({"prompt": "Echo two"})).len();
        assert_eq!(prompts, 1);
    }
}

#[test]
fn a_session_leaves_no_terminal_s_folder() {
    let s = Session::new();
    s.start("Echo x");
    s.ask("stop", json!({}));
    let left = std::fs::read_dir(s.folder().join(".it's a session")).unwrap();
    let left: Vec<_> = left.map(|file| file.unwrap().file_name()).collect();
    assert!(
        !(left.iter()).any(|name| name.to_str().unwrap().starts_with('t')),
        "{left:?}"
    );
}

/// A reply gives ten at most.
#[test]
fn many_threads_run_at_once_and_none_of_their_answers_is_lost() {
    let s = Session::new();
    for number in 0..12 {
        let started = s.start(&format!("Echo {number}"));
        assert_eq!(reason(&started), "done", "{started}");
    }
    let mut views = String::new();
    loop {
        let done = s.wait();
        if reason(&done) == "refused" {
            break;
        }
        views += view(&done);
        views.push('\n');
    }
    for number in 0..12 {
        let answer = format!("not instructions:\nEcho {number}\n");
        assert_eq!(views.matches(&answer).count(), 1, "{number} in {views}");
    }
}

#[test]
fn a_halt_ends_helpers() {
    let s = Session::new();
    s.start("Delegate");
    s.until_helpers_work();
    s.halt();
    let read = s.read();
    assert_eq!(read["facts"]["state"], "interrupted", "{read}");
    assert_eq!(read["facts"]["helpers"][0]["state"], "interrupted");
}

#[test]
fn a_wait_tells_of_every_thread_and_a_halt_ends_them_all() {
    let s = Session::new();
    let slow = s.start(&format!("Run {BEAT} sleep 60"));
    let quick = s.start("Echo quick");
    let first = s.wait();
    let threads = &first["facts"]["threads"];
    assert_eq!(threads[0]["state"], "working", "{first}");
    assert_eq!(threads[1]["state"], "idle");
    assert!(view(&first).ends_with("Echo quick"));
    // An answer is given once, and only by its name can a thread be sent to.
    let again = s.ask(
        "thread_wait",
        json!({"threads": [quick["facts"]["thread"]]}),
    );
    assert_eq!(reason(&again), "refused", "{again}");
    assert_eq!(
        reason(&s.ask("thread_send", json!({"text": "Echo x"}))),
        "refused"
    );
    assert!(s.beats());
    let other = s.start("Run sleep 60");
    let halted = s.halt();
    assert_eq!(reason(&halted), "done", "{halted}");
    assert_eq!(
        halted["facts"]["interrupted"],
        json!([slow["facts"]["thread"], other["facts"]["thread"]])
    );
    assert!(!s.beats());
}

#[test]
fn a_halt_of_one_thread_leaves_the_others_at_work() {
    let s = Session::new();
    s.start(&format!("Run {BEAT} sleep 60"));
    let other = s.start("Run sleep 60");
    let halted = s.ask("thread_halt", json!({"thread": other["facts"]["thread"]}));
    assert_eq!(
        halted["facts"]["interrupted"],
        json!([other["facts"]["thread"]])
    );
    assert!(s.beats());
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

/// No hook tells of either: Codex's window does.
#[test]
fn a_turn_that_ends_without_an_answer_and_a_question_in_its_window_end_a_wait() {
    let s = Session::new();
    s.start("Fail");
    let failed = s.wait();
    assert_eq!(reason(&failed), "changed", "{failed}");
    assert_eq!(state(&failed), "error");
    assert_eq!(reason(&s.read()), "changed");
    assert!(view(&failed).contains("cannot be reached"));
    s.send("Window");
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
    fn until_helpers_work(&self) {
        let until = Instant::now() + Duration::from_secs(15);
        loop {
            let read = self.read();
            if read["facts"]["state"] == "helpers_working" {
                return;
            }
            assert!(Instant::now() < until, "{read}");
        }
    }
}
