//! The built harness, driving a stand-in for Codex in a real terminal. `cargo test -p agent-harness -p tty-harness` builds
//! the tty-harness it runs.

use std::cell::OnceCell;
use std::io::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use tempfile::TempDir;

#[path = "threads/claude.rs"]
mod claude;

const BIN: &str = env!("CARGO_BIN_EXE_agent-harness");

struct Session {
    dir: TempDir,
    bin: PathBuf,
    env: Vec<(&'static str, &'static str)>,
    policy: String,
    agent: &'static str,
    options: Value,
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
            policy: "{}".to_owned(),
            agent: "codex",
            options: json!(["model=gpt-x", "effort=low"]),
            thread: OnceCell::new(),
        }
    }

    /// One of a copy of the harness, whose tty-harness can be exchanged.
    fn linked() -> Session {
        Session::new().link()
    }

    fn link(mut self) -> Session {
        self.bin = self.dir.path().join("agent-harness");
        sh("cp \"$1\" \"$2\"", BIN, &self.bin);
        let real = Path::new(BIN).with_file_name("tty-harness");
        std::os::unix::fs::symlink(real, self.dir.path().join("tty-harness")).unwrap();
        self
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
            .args(["--policy", &self.policy])
            .args(["--json", "request", &request.to_string()])
            .env("PATH", format!("{}:{path}", fake.display()))
            .envs(self.env.iter().copied());
        client
    }

    fn start(&self, prompt: &str) -> Value {
        let started = self.try_start(prompt);
        assert_eq!(reason(&started), "done", "{started}");
        let _ = self.thread.set(started["facts"]["thread"].clone());
        started
    }

    fn try_start(&self, prompt: &str) -> Value {
        self.ask(
            "thread_start",
            json!({"agent": self.agent, "prompt": prompt, "folder": self.folder(), "options": self.options}),
        )
    }

    fn send(&self, text: &str) -> Value {
        self.ask(
            "thread_send",
            json!({"thread": self.thread.get(), "text": text}),
        )
    }

    /// Gives the thread other options, and `text` if there is any.
    fn change(&self, options: &[&str], text: Option<&str>) -> Value {
        let mut request = json!({"thread": self.thread.get(), "options": options});
        if let Some(text) = text {
            request["text"] = json!(text);
        }
        self.ask("thread_send", request)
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
    &reply["facts"]["threads"][0]["state"]["value"]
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
    assert_eq!(read["facts"]["state"]["value"], "interrupted");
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
    #[cfg(target_os = "linux")]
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

#[cfg(target_os = "linux")]
fn kill(pid: &str) {
    let killed = Command::new("kill").args(["-9", pid]).status().unwrap();
    assert!(killed.success());
    // Its terminal may take a moment to see that.
    let until = Instant::now() + Duration::from_secs(5);
    while Path::new("/proc").join(pid).exists() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(10));
    }
    std::thread::sleep(Duration::from_millis(100));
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
    // Without its window, where what it worked with may stand.
    let error = &failed["facts"]["threads"][0]["error"];
    assert_eq!(error, "Codex ended before its work did");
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
    // At that effort the row for messages begins otherwise, and those from before do not.
    for env in [&[][..], &[("FAKE_EFFORT", "ultra")]] {
        let s = Session::with(env);
        let prompt = "1. Fix the bug\n2. Add a test";
        s.start("Echo x");
        let sent = s.send(prompt);
        assert_eq!(reason(&sent), "done", "{sent}");
        s.halt();
        let on = s.send("Echo on");
        assert_eq!(reason(&on), "done", "{on}");
        assert!(view(&s.wait()).ends_with("Echo on"));
    }
}

#[test]
fn a_message_that_is_not_taken_yet_is_said_to_be() {
    let s = Session::new();
    s.start("Hold");
    let sent = s.send("Echo mine");
    assert_eq!(reason(&sent), "changed", "{sent}");
    let done = s.wait();
    assert!(view(&done).ends_with("Echo mine"), "{done}");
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

impl Session {
    /// The helpers under the first thread.
    fn helpers(&self) -> Vec<Value> {
        let read = self.read();
        read["facts"]["helpers"].as_array().unwrap().clone()
    }
}

impl Session {
    /// The first thread's record, read in pages of `bytes`.
    fn record(&self, bytes: u32) -> Vec<Value> {
        let mut entries = Vec::new();
        loop {
            let page = self.ask(
                "thread_record",
                json!({"thread": self.thread.get(), "from": entries.len() + 1, "bytes": bytes}),
            );
            assert_eq!(reason(&page), "done", "{page}");
            entries.extend(page["facts"]["entries"].as_array().unwrap().iter().cloned());
            assert_eq!(page["facts"]["next"], entries.len() + 1);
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
    let done = json!({"kind": "step", "state": "done", "does": "command"});
    let done = those(&entries, &done);
    assert_eq!(done.len(), 121);
    for (at, step) in done[..120].iter().enumerate() {
        assert_eq!(step["result"], format!("{at}\n"));
    }
    assert_eq!(done[120]["result"].as_str().unwrap().len(), 20_000);
    let turns = those(&entries, &json!({"kind": "turn", "state": "idle"}));
    assert_eq!(turns[0]["reply"], "counted");
    assert_eq!(s.record(1), entries);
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

/// Each of these waits is shorter than the look at the first thread takes.
#[test]
fn a_terminal_that_hangs_hides_no_question_from_short_waits() {
    let s = Session::linked();
    s.start("Run sleep 60");
    s.start("Window");
    let program = Path::new(BIN).with_file_name("tty-harness");
    s.exchange(&format!(
        "#!/bin/sh\ncase \"$*\" in *tty/1*request*) exec sleep 60;; esac\nexec '{}' \"$@\"\n",
        program.display()
    ));
    let asked = Instant::now();
    while reason(&s.wait_ms(1000)) != "changed" {
        assert!(asked.elapsed() < Duration::from_secs(20));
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

/// As on a busy machine.
#[test]
fn a_look_that_fails_as_an_agent_starts_is_taken_again() {
    let s = Session::linked();
    let (program, asked) = (
        Path::new(BIN).with_file_name("tty-harness"),
        s.dir.path().join("asked"),
    );
    // The first request starts the agent, and the second is the first look.
    s.exchange(&format!(
        "#!/bin/sh\ncase \"$*\" in *request*) echo >>'{0}'; [ $(wc -l <'{0}') -eq 2 ] && exit 1;; esac\nexec '{1}' \"$@\"\n",
        asked.display(),
        program.display()
    ));
    s.start("Echo x");
    assert!(view(&s.wait()).ends_with("Echo x"));
}

/// It would work with all its user's rights, and nobody would have its id.
#[test]
fn a_start_whose_caller_has_gone_leaves_nothing_at_work() {
    let s = Session::linked();
    s.ask("threads", json!({}));
    // The prompt is taken before the harness knows that it was entered.
    s.exchange(&format!(
        "#!/bin/sh\ncase \"$*\" in *request*) asked=$(cat);; *) exec '{0}' \"$@\";; esac\nprintf '%s\\n' \"$asked\" | '{0}' \"$@\"\n\
         case \"$asked\" in *'\"keys\"'*) sleep 2;; esac\n",
        Path::new(BIN).with_file_name("tty-harness").display()
    ));
    let prompt = format!("Run {BEAT} sleep 60");
    let request = json!({"agent": "codex", "prompt": prompt, "folder": s.folder()});
    let mut gone = s.client("thread_start", request).spawn().unwrap();
    let until = Instant::now() + Duration::from_secs(20);
    while !s.folder().join("beat").exists() {
        assert!(Instant::now() < until);
        std::thread::sleep(Duration::from_millis(20));
    }
    gone.kill().unwrap();
    gone.wait().unwrap();
    assert_eq!(view(&s.ask("threads", json!({}))), "no threads");
    assert!(!s.beats());
}

#[test]
fn a_start_whose_caller_has_gone_holds_nobody_up() {
    let s = Session::with(&[("FAKE_START", "30")]);
    s.ask("threads", json!({}));
    let request = json!({"agent": "codex", "prompt": "Echo x", "folder": s.folder()});
    let mut gone = s.client("thread_start", request).spawn().unwrap();
    std::thread::sleep(Duration::from_secs(1));
    gone.kill().unwrap();
    gone.wait().unwrap();
    let began = Instant::now();
    assert_eq!(view(&s.ask("threads", json!({}))), "no threads");
    assert!(began.elapsed() < Duration::from_secs(15));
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
        // It looks like a question then, and is none.
        let failed = s.send("1. one\nmore");
        assert_eq!(reason(&failed), "error", "{failed}");
        s.exchange(&format!("#!/bin/sh\nexec '{}' \"$@\"\n", program.display()));
        assert_eq!(s.read()["facts"]["state"]["value"], "idle");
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
fn a_message_of_the_user_s_own_in_the_window_is_left_alone() {
    let s = Session::new();
    s.start("Echo x");
    let done = s.wait();
    let terminal = &done["facts"]["threads"][0]["terminal"];
    let type_there = |keys: &str| {
        let typed = Command::new(Path::new(BIN).with_file_name("tty-harness"))
            .args(["--dir", terminal.as_str().unwrap(), "--json", "request"])
            .arg(json!({"cmd": "send", "paste": keys}).to_string())
            .output()
            .unwrap();
        assert!(typed.status.success(), "{typed:?}");
    };
    type_there("Echo mine");
    let sent = s.send("Echo two");
    assert!(detail(&sent).ends_with("begins: Echo mine"), "{sent}");
    type_there(" and more");
    // Nor is it lost to a start with other options, which wait.
    let sent = s.change(&["effort=high"], Some("Echo two"));
    assert!(
        detail(&sent).contains("begins: Echo mine and more\nThe new options count"),
        "{sent}"
    );
}

#[test]
fn a_session_opened_again_goes_on_with_its_threads_and_keeps_none_of_their_words() {
    let s = Session::new();
    s.start("Ask");
    let (asked, _) = s.asked();
    s.answer(&asked, &["a secret", "x"]);
    s.past_question();
    let last = s.record(20_000).len();
    s.ask("stop", json!({}));
    let dir = s.folder().join(".it's a session");
    sh(
        "! grep -rq -e Ask -e secret \"$1\"",
        dir.to_str().unwrap(),
        &dir,
    );
    let kept = std::fs::metadata(dir.join("threads.json")).unwrap();
    assert_eq!(kept.permissions().mode() & 0o777, 0o600);

    let listed = s.ask("threads", json!({}));
    assert_eq!(state(&listed), "ended", "{listed}");
    assert_eq!(
        listed["facts"]["threads"][0]["thread"],
        *s.thread.get().unwrap()
    );
    assert!(listed["facts"]["threads"][0]["terminal"].is_null());
    let wait = s.ask("thread_wait", json!({}));
    assert!(detail(&wait).contains("`thread_send` goes on"), "{wait}");
    assert_eq!(reason(&s.send("Ask")), "done");
    let (again, _) = s.asked();
    assert_ne!(asked, again);
    s.answer(&again, &["blue", "x"]);
    s.past_question();
    // Whoever had the last entry asks for those after it.
    let page = s.ask(
        "thread_record",
        json!({"thread": s.thread.get(), "from": last + 1}),
    );
    let first = page["facts"]["first"].as_u64().unwrap();
    let entries = page["facts"]["entries"].as_array().unwrap();
    assert!(first > 1_000_000_000, "{page}");
    assert_eq!(entries[0]["prompt"], "Ask");
    let numbers: Vec<_> = entries
        .iter()
        .map(|entry| entry["n"].as_u64().unwrap())
        .collect();
    assert_eq!(
        numbers,
        (first..first + numbers.len() as u64).collect::<Vec<_>>()
    );
    assert!(view(&page).contains("not here any more"));
}

#[test]
fn a_thread_that_codex_has_no_longer_is_said_to_be_gone() {
    let s = Session::new();
    s.start("Echo x");
    s.wait();
    s.ask("stop", json!({}));
    std::fs::remove_file(s.folder().join(s.thread.get().unwrap().as_str().unwrap())).unwrap();
    let sent = s.send("Echo two");
    assert_eq!(reason(&sent), "error", "{sent}");
    assert!(detail(&sent).contains("No saved session found"), "{sent}");
    assert_eq!(state(&s.ask("threads", json!({}))), "ended");
}

/// As another version of the harness may have left them.
#[test]
fn a_thread_this_version_cannot_go_on_with_holds_up_no_other() {
    let s = Session::new();
    s.start("Echo x");
    s.wait();
    s.ask("stop", json!({}));
    let path = s.folder().join(".it's a session/threads.json");
    let mut list: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    for (id, agent, option) in [("one", "another", "model=x"), ("two", "codex", "mood=x")] {
        let kept = json!({"agent": agent, "thread": id, "folder": "/", "options": [option]});
        list["threads"].as_array_mut().unwrap().push(kept);
    }
    std::fs::write(&path, list.to_string()).unwrap();
    let listed = s.ask("threads", json!({}));
    let listed = listed["facts"]["threads"].as_array().unwrap();
    for (id, why) in [
        ("one", "no agent \"another\""),
        ("two", "no option of Codex"),
    ] {
        let one = listed.iter().find(|one| one["thread"] == id).unwrap();
        assert!(one["unusable"].as_str().unwrap().contains(why), "{one}");
        let sent = s.ask("thread_send", json!({"thread": id, "text": "Echo x"}));
        assert_eq!(reason(&sent), "refused");
        assert!(detail(&sent).contains(why), "{sent}");
    }
    assert_eq!(listed.len(), 3);
    assert_eq!(reason(&s.send("Echo two")), "done");
}

#[test]
fn a_session_leaves_no_terminal_s_folder() {
    let s = Session::new();
    s.start("Echo x");
    s.ask("stop", json!({}));
    let left = std::fs::read_dir(s.folder().join(".it's a session")).unwrap();
    let left: Vec<_> = left.map(|file| file.unwrap().file_name()).collect();
    assert!(!left.iter().any(|name| name == "tty"), "{left:?}");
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
    // Nor does one have to wait until questions are answered.
    let all = s.ask("threads", json!({}));
    let mut ids: Vec<_> = (all["facts"]["threads"].as_array().unwrap().iter())
        .map(|thread| &thread["thread"])
        .collect();
    let last = ids.pop().unwrap();
    for id in &ids {
        s.ask("thread_send", json!({"thread": id, "text": "Ask"}));
    }
    s.ask(
        "thread_send",
        json!({"thread": last, "text": "Run sleep 1; echo late"}),
    );
    let done = s.ask("thread_wait", json!({"threads": [last]}));
    assert!(view(&done).ends_with("late"), "{done}");
    s.ask("thread_send", json!({"thread": last, "text": "Echo on"}));
    std::thread::sleep(Duration::from_secs(1));
    let done = s.wait();
    assert!(view(&done).ends_with("Echo on"), "{done}");
}

#[test]
fn a_halt_ends_helpers() {
    let s = Session::new();
    s.start("Delegate 60");
    s.until_helpers_work();
    s.halt();
    let read = s.read();
    assert_eq!(read["facts"]["state"]["value"], "interrupted", "{read}");
    assert_eq!(read["facts"]["helpers"][0]["state"], "interrupted");
}

#[test]
fn a_wait_tells_of_every_thread_and_a_halt_ends_them_all() {
    let s = Session::new();
    let slow = s.start(&format!("Run {BEAT} sleep 60"));
    let quick = s.start("Echo quick");
    let first = s.wait();
    let threads = &first["facts"]["threads"];
    assert_eq!(threads[0]["state"]["value"], "working", "{first}");
    assert_eq!(threads[1]["state"]["value"], "idle");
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

impl Session {
    /// What is asked, once a wait has told of it: its id, and all of it.
    fn asked(&self) -> (Value, Value) {
        let told = self.wait();
        assert_eq!(reason(&told), "changed", "{told}");
        assert_eq!(state(&told), "asks");
        let open = told["facts"]["threads"][0]["questions"][0].clone();
        (open["question"].clone(), open)
    }

    /// What a wait tells once nothing is asked any more: until then each tells of the question.
    fn past_question(&self) -> Value {
        let until = Instant::now() + Duration::from_secs(20);
        loop {
            let told = self.wait();
            if state(&told) != "asks" {
                return told;
            }
            assert!(Instant::now() < until, "{told}");
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn answer(&self, question: &Value, answers: &[&str]) -> Value {
        self.ask(
            "thread_answer",
            json!({"question": question, "answers": answers}),
        )
    }
}

#[test]
fn a_question_ends_every_wait_and_its_answer_reaches_who_asked() {
    let s = Session::new();
    s.start("Ask");
    let (id, asked) = s.asked();
    let choices =
        json!([{"label": "red", "about": "as before"}, {"label": "blue", "about": "as asked"}]);
    assert_eq!(
        asked["asks"],
        json!([{"kind": "choice", "text": "Which color?", "choices": choices}, {"kind": "text", "text": "And why?"}])
    );
    assert_eq!(s.asked().0, id);
    // A message is no answer, and one answer too few is none.
    let sent = s.send("blue");
    assert_eq!(reason(&sent), "refused", "{sent}");
    assert!(detail(&sent).contains(id.as_str().unwrap()));
    assert_eq!(reason(&s.answer(&id, &["blue"])), "refused");
    let answered = s.answer(&id, &["blue", "It's \"calm\""]);
    assert_eq!(reason(&answered), "done", "{answered}");
    let done = s.wait();
    assert!(
        view(&done).contains("Which color? blue\nAnd why? It's \"calm\""),
        "{done}"
    );
    let late = s.answer(&id, &["red", "x"]);
    assert!(detail(&late).ends_with("answered already"), "{late}");
    let entries = s.record(20_000);
    let asked = those(&entries, &json!({"kind": "question", "question": id}));
    let states: Vec<_> = asked.iter().map(|entry| &entry["state"]).collect();
    assert_eq!(states, ["open", "answered"]);
    assert_eq!(asked[1]["answers"][0], "blue");
}

/// The caller may hold on to the id of one that it did not answer.
#[test]
fn an_answer_reaches_no_question_of_a_later_daemon() {
    let s = Session::new();
    s.start("Ask");
    let (stale, _) = s.asked();
    s.ask("stop", json!({}));
    s.start("Ask");
    let (open, _) = s.asked();
    let sent = s.answer(&stale, &["red", "yes"]);
    assert_eq!(reason(&sent), "refused", "{sent}");
    assert_eq!(s.asked().0, open);
}

#[test]
fn a_helper_s_question_is_its_own_and_may_be_left_without_an_answer() {
    let s = Session::new();
    s.start("Child");
    let (id, asked) = s.asked();
    assert_eq!(asked["helper"], s.helpers()[0]["helper"]);
    s.ask("thread_answer", json!({"question": id, "why": "not now"}));
    s.wait();
    let entries = s.record(20_000);
    let replies = entries.iter().filter_map(|entry| entry["reply"].as_str());
    assert!(
        replies
            .clone()
            .any(|reply| reply.contains("there is no answer: not now")),
        "{entries:#?}"
    );
}

/// Nobody has to ask for anything meanwhile.
#[test]
fn a_question_that_nobody_answers_in_time_is_let_go() {
    let mut s = Session::new();
    s.policy = json!({"answer_s": 2}).to_string();
    s.start("Ask");
    let (id, _) = s.asked();
    let done = s.past_question();
    assert!(
        view(&done).contains("nobody answered it within 2 s"),
        "{done}"
    );
    let late = s.answer(&id, &["red", "x"]);
    assert_eq!(reason(&late), "refused");
    assert!(detail(&late).ends_with("within 2 s"), "{late}");
}

#[test]
fn a_question_ends_with_who_asked_it() {
    let s = Session::new();
    s.start("Esc");
    let (id, _) = s.asked();
    assert_eq!(state(&s.past_question()), "error");
    let late = s.answer(&id, &["red"]);
    assert!(detail(&late).ends_with("not asked any more"), "{late}");
    s.send("Ask");
    let (id, _) = s.asked();
    assert_eq!(reason(&s.halt()), "done");
    assert_eq!(s.read()["facts"]["state"]["value"], "interrupted");
    let late = s.answer(&id, &["red", "x"]);
    assert!(detail(&late).ends_with("halted"), "{late}");
}

/// Codex would ask in its window otherwise, where nobody is.
#[test]
fn a_question_with_no_harness_to_hear_it_has_no_answer() {
    let said = json!({
        "hook_event_name": "PreToolUse",
        "tool_name": "request_user_input",
        "tool_input": {"questions": [{"question": "Which?"}]},
    });
    let mut hook = Command::new(BIN)
        .args(["hook", "/nowhere/hooks", "1", "codex"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = hook.stdin.take().unwrap();
    stdin.write_all(said.to_string().as_bytes()).unwrap();
    drop(stdin);
    let out = hook.wait_with_output().unwrap();
    let printed: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(out.status.success());
    assert_eq!(printed["hookSpecificOutput"]["permissionDecision"], "deny");
}

#[test]
fn an_agent_says_what_it_takes_and_nothing_else_is_passed_on() {
    let s = Session::new();
    let agents = s.ask("agents", json!({}));
    let codex = &agents["facts"]["agents"][0];
    assert_eq!(codex["agent"], "codex", "{agents}");
    assert_eq!(codex["options"][1]["name"], "effort");
    let model = |model: &str, efforts: &[&str]| json!({"model": model, "about": format!("The {model}."), "efforts": efforts, "effort": "medium"});
    let listed = [
        model("gpt-y", &["low", "medium"]),
        model("gpt-x", &["low", "medium", "high"]),
    ];
    assert_eq!(codex["models"], json!(listed));
    let many = Session::with(&[("FAKE_MODELS", "300")]).ask("agents", json!({}));
    let many = &many["facts"]["agents"][0];
    assert_eq!(many["models"].as_array().map(Vec::len), Some(200));
    assert_eq!(many["models_left_out"], 102);
    let started = s.ask(
        "thread_start",
        json!({"agent": "codex", "prompt": "Echo x", "folder": s.folder(), "options": ["sandbox=none"]}),
    );
    assert_eq!(reason(&started), "refused", "{started}");
    let started = s.start("Echo x");
    let options = json!({"model": "gpt-x", "effort": "low"});
    assert_eq!(started["facts"]["options"], options);
}

#[test]
fn other_options_count_from_a_thread_s_next_turn_on() {
    let s = Session::new();
    let started = s.start("Listen");
    let low = json!({"model": "gpt-x", "effort": "low"});
    assert_eq!(started["facts"]["runs"], low, "{started}");
    let changed = s.change(&["model=gpt-y", "effort=medium"], None);
    assert_eq!(reason(&changed), "done", "{changed}");
    let medium = json!({"model": "gpt-y", "effort": "medium"});
    let facts = |reply: &Value| {
        (
            reply["facts"]["options"].clone(),
            reply["facts"]["runs"].clone(),
        )
    };
    assert_eq!(facts(&changed), (medium.clone(), low.clone()));
    // Into the turn at work, which is not cut short.
    let sent = s.send("more");
    assert!(view(&sent).contains("count from the next"), "{sent}");
    assert!(view(&s.wait()).ends_with("heard: more"));
    assert_eq!(facts(&s.read()), (medium.clone(), low));
    let sent = s.send("Echo two");
    assert_eq!(facts(&sent), (medium.clone(), medium.clone()), "{sent}");
    assert_eq!(sent["facts"]["thread"], started["facts"]["thread"]);
    assert!(view(&s.wait()).ends_with("Echo two"));
    let list = std::fs::read(s.folder().join(".it's a session/threads.json")).unwrap();
    let list: Value = serde_json::from_slice(&list).unwrap();
    let options = json!(["effort=medium", "model=gpt-y"]);
    assert_eq!(list["threads"][0]["options"], options);
}

/// Codex takes another effort without a word if its model has not the one it is given.
#[test]
fn an_effort_that_did_not_take_is_an_error_and_the_thread_goes_on_as_before() {
    let s = Session::new();
    s.start("Echo x");
    s.wait();
    let other = s.change(&["model=gpt-z", "effort=high"], Some("Echo two"));
    assert_eq!(reason(&other), "error", "{other}");
    assert!(detail(&other).contains("runs with the effort medium, not with high"));
    assert_eq!(
        s.read()["facts"]["runs"],
        json!({"model": "gpt-x", "effort": "low"})
    );
    assert_eq!(s.send("Echo two")["facts"]["options"]["effort"], "low");
}

#[test]
fn a_message_that_was_taken_is_told_by_its_number_in_the_record() {
    let s = Session::new();
    s.start("Listen");
    let sent = s.send("two\nlines");
    let entries = s.record(20_000);
    let its = |entry: &&Value| entry["n"] == sent["facts"]["entry"];
    let entry = entries.iter().find(its).expect("its entry");
    assert_eq!(entry["prompt"].as_str().map(str::trim), Some("two\nlines"));
}

/// A model of another provider may need no login, so only the version decides.
#[test]
fn a_check_says_what_the_agent_s_program_says_of_itself() {
    let check = |env: &[(&'static str, &'static str)]| {
        Session::with(env).ask("agent_check", json!({"agent": "codex"}))
    };
    let facts = json!({"agent": "codex", "version": "0.180.0", "logged_in": true});
    let well = check(&[]);
    assert_eq!((reason(&well), &well["facts"]), ("done", &facts));
    let facts = json!({"agent": "codex", "version": "0.180.0", "logged_in": false, "login": "Not logged in"});
    let out = check(&[("FAKE_LOGIN", "none")]);
    assert_eq!((reason(&out), &out["facts"]), ("done", &facts));
    let old = check(&[("FAKE_VERSION", "0.179.9")]);
    assert_eq!(reason(&old), "changed", "{old}");
    assert!(view(&old).ends_with("needs Codex 0.180.0 or later"));
    let crash = check(&[("FAKE_VERSION", "crash")]);
    assert_eq!(reason(&crash), "changed", "{crash}");
    assert!(view(&crash).starts_with("`codex --version` failed: Error"));
}

#[test]
fn a_policy_names_agents_there_are() {
    let mut s = Session::new();
    s.policy = json!({"agents": ["another"]}).to_string();
    assert!(detail(&s.ask("agents", json!({}))).contains("another"));
}

#[test]
fn a_state_says_whether_it_was_seen_just_now() {
    let s = Session::new();
    s.start("Echo x");
    let done = s.wait();
    assert_eq!(done["facts"]["threads"][0]["state"]["source"], "seen");
    let listed = s.ask("threads", json!({}));
    let state = &listed["facts"]["threads"][0]["state"];
    assert_eq!(
        (&state["source"], &state["value"]),
        (&json!("remembered"), &json!("idle"))
    );
}

/// Codex saves the answers to its questions among the user's settings, but for going on without new hooks.
#[test]
fn new_hooks_are_left_out_and_said_to_be_and_any_other_question_is_the_user_s() {
    let s = Session::with(&[("FAKE_HOOKS", "new")]);
    let started = s.start("Echo x");
    assert_eq!(started["facts"]["hooks_left_out"], true, "{started}");
    assert!(view(&s.wait()).ends_with("Echo x"));
    let s = Session::with(&[("FAKE_QUESTION", "1")]);
    let asked = s.try_start("Echo x");
    assert_eq!(reason(&asked), "error", "{asked}");
    assert!(detail(&asked).contains("1. Sign in") && detail(&asked).ends_with("it was ended"));
}

/// Codex runs `!` itself, and no hook tells of it.
#[test]
fn a_message_that_codex_takes_as_a_command_is_refused() {
    let s = Session::new();
    for text in ["!touch made", "  /quit", "\u{feff}/quit"] {
        assert_eq!(reason(&s.try_start(text)), "refused");
    }
}

/// Before anything is started or typed, however far into the message it is.
#[test]
fn a_message_with_a_control_character_is_refused() {
    let s = Session::new();
    let text = format!("Echo {}\u{1b}[31m", "word ".repeat(1000));
    let refused = s.try_start(&text);
    assert_eq!(reason(&refused), "refused", "{refused}");
    let threads = s.ask("threads", json!({}));
    assert_eq!(threads["facts"]["threads"], json!([]), "{threads}");
    s.start("Echo one\ttab\nand a line");
    s.wait();
    assert_eq!(reason(&s.send(&text)), "refused");
    // Nothing of it is in the row.
    assert_eq!(reason(&s.send("Echo two")), "done");
    assert!(view(&s.wait()).ends_with("two"));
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
    let reply = mute.try_start("Echo x");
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
            if read["facts"]["state"]["value"] == "helpers_working" {
                return;
            }
            assert!(Instant::now() < until, "{read}");
        }
    }
}

/// The environment of a computer whose minute ends in `seconds`, as no agent says a time more exactly.
fn minute_ends_in(seconds: u64) -> (&'static str, &'static str) {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    let ahead = (120 - seconds - now.as_secs() % 60) % 60;
    ("TZ", format!("HERE-0:00:{ahead:02}").leak())
}

/// Whatever the agent: a wait tells of its usage limit, and the next has it go on.
fn goes_on_after_a_limit(s: &Session) -> Value {
    s.send("Limit 0");
    let limited = s.wait();
    assert_eq!(reason(&limited), "changed", "{limited}");
    assert_eq!(state(&limited), "limited", "{limited}");
    let thread = &limited["facts"]["threads"][0];
    assert!(thread["resets_at"].is_u64(), "{limited}");
    assert_eq!(thread["settled"], true);
    // A slow computer is in the next minute by then.
    let went = s.wait_ms(90_000);
    assert_eq!(reason(&went), "done", "{went}");
    let told = "a usage limit had stopped you, and it is over.";
    assert!(view(&went).ends_with(told), "{went}");
    // Nobody sent that.
    let woken = |one: &Value| one["woken"] == "Its usage limit is over";
    let record = s.record(1_000_000);
    let woken: Vec<_> = record.iter().filter(|one| woken(one)).collect();
    assert!(woken.len() == 1 && woken[0]["prompt"].as_str().unwrap().ends_with(told));
    went
}

#[test]
fn a_thread_goes_on_by_itself_once_its_usage_limit_is_over() {
    let s = Session::with(&[minute_ends_in(12)]);
    let started = s.start("Echo one");
    s.wait();
    let went = goes_on_after_a_limit(&s);
    let terminal = &went["facts"]["threads"][0]["terminal"];
    assert_eq!(*terminal, started["facts"]["terminal"]);
    // With no time known only a message has it go on.
    s.send("Limit");
    assert_eq!(state(&s.wait()), "limited");
    assert_eq!(reason(&s.wait()), "refused");
    s.send("Limit 7200");
    assert_eq!(state(&s.wait()), "limited");
    assert_eq!(reason(&s.wait_ms(1000)), "bound");
    // So does one that was halted.
    s.halt();
    assert_eq!(s.read()["facts"]["state"]["value"], "interrupted");
    assert_eq!(reason(&s.wait_ms(1000)), "refused");
    s.send("Echo two");
    assert!(view(&s.wait()).ends_with("Echo two"));
}

#[test]
fn one_that_cannot_go_on_after_its_limit_says_why() {
    let s = Session::with(&[minute_ends_in(12)]);
    s.start("Limit 0");
    assert_eq!(state(&s.wait()), "limited");
    // What someone typed in its window.
    let terminal = s.read()["facts"]["terminal"].as_str().unwrap().to_owned();
    let tty = Path::new(BIN).with_file_name("tty-harness");
    let typed = Command::new(tty)
        .args(["--dir", &terminal, "--json", "request"])
        .arg(json!({"cmd": "send", "paste": "a draft"}).to_string())
        .output()
        .unwrap();
    assert!(typed.status.success(), "{typed:?}");
    let failed = s.wait_ms(90_000);
    assert_eq!(state(&failed), "error", "{failed}");
    assert!(
        view(&failed).contains("could not go on: another message"),
        "{failed}"
    );
    let record = s.ask("thread_record", json!({"thread": s.thread.get()}));
    let last = record["facts"]["entries"]
        .as_array()
        .unwrap()
        .last()
        .unwrap();
    assert_eq!(
        (&last["kind"], &last["state"]),
        (&json!("turn"), &json!("error")),
        "{last}"
    );
}
