//! tty-harness end to end, against real bash (and zsh when installed): each test drives its own session through the
//! client binary, as a caller would.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_tty-harness");

/// A session with its own directory and a home whose startup files set a plain prompt.
struct Session(tempfile::TempDir);

impl Session {
    fn new() -> Session {
        // In /tmp, not TMPDIR, so that the socket's path fits.
        let root = tempfile::tempdir_in("/tmp").unwrap();
        let home = root.path().join("home");
        std::fs::create_dir(&home).unwrap();
        std::fs::write(home.join(".bashrc"), "PS1='$ '\nunset PROMPT_COMMAND\n").unwrap();
        std::fs::write(home.join(".zshrc"), "PS1='$ '\n").unwrap();
        // Ubuntu's /etc/zsh/zshrc runs compinit, which stops at a prompt about insecure directories.
        std::fs::write(home.join(".zshenv"), "skip_global_compinit=1\n").unwrap();
        Session(root)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }

    /// Runs one client command with `--json`; returns its exit code and reply.
    fn call(&self, args: &[&str]) -> (i32, Value) {
        let out = Command::new(BIN)
            .env("HOME", self.path("home"))
            // Exported, it is the prompt of a shell started in this one too.
            .env_remove("PS1")
            .arg("--dir")
            .arg(self.path("s"))
            .arg("--json")
            .args(args)
            .output()
            .unwrap();
        let reply = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|e| panic!("{args:?}: {e}: {}", String::from_utf8_lossy(&out.stdout)));
        (out.status.code().unwrap_or(-1), reply)
    }

    fn start_bash(&self) {
        let (code, reply) = self.call(&[
            "start",
            "--rows",
            "8",
            "--cols",
            "40",
            "bash",
            "--noprofile",
        ]);
        assert_eq!(
            (code, detail(&reply)),
            (0, "ready at its prompt".to_owned()),
            "{reply}"
        );
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = Command::new(BIN)
            .arg("--dir")
            .arg(self.path("s"))
            .arg("stop")
            .output();
    }
}

fn detail(reply: &Value) -> String {
    reply["stopped"]["detail"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

fn reason(reply: &Value) -> &str {
    reply["stopped"]["reason"].as_str().unwrap_or_default()
}

fn view(reply: &Value) -> &str {
    reply["view"].as_str().unwrap_or_default()
}

fn goldens() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/goldens")
}

#[test]
fn run_reports_exit_status_and_keeps_the_directory() {
    let s = Session::new();
    s.start_bash();
    let (code, hi) = s.call(&["run", "echo", "hi"]);
    assert_eq!((code, detail(&hi)), (0, "exit 0".to_owned()));
    assert_eq!(hi["facts"]["last_exit"]["value"], 0);
    assert_eq!(hi["facts"]["last_exit"]["source"], "seen");
    let (code, no) = s.call(&["run", "false"]);
    assert_eq!(
        (
            code,
            detail(&no),
            no["facts"]["last_exit"]["value"].as_i64()
        ),
        (0, "exit 1".to_owned(), Some(1))
    );
    s.call(&["run", "cd", "/tmp"]);
    let (_, pwd) = s.call(&["run", "pwd"]);
    assert!(view(&pwd).contains("\n/tmp\n"), "{}", view(&pwd));
    assert_eq!(
        pwd["facts"]["cwd"],
        serde_json::json!({"source": "seen", "value": "/tmp", "at": pwd["facts"]["cwd"]["at"]})
    );
    // A later action that sees no new mark remembers the last one.
    let (_, look) = s.call(&["look"]);
    assert_eq!(look["facts"]["cwd"]["source"], "remembered");
    harness_kit::golden::check(&goldens(), "run.view", view(&pwd)).unwrap();
}

#[test]
fn a_guarded_prompt_stops_the_action_and_stays_open() {
    let s = Session::new();
    s.start_bash();
    let (code, r) = s.call(&[
        "run",
        "--guard",
        "are you sure",
        "read -p 'Are you sure? ' x",
    ]);
    assert_eq!((code, reason(&r)), (2, "guard"), "{r}");
    assert_eq!(r["facts"]["at_prompt"], false);
    // With the guard still given, nothing is typed into the prompt.
    let (code, r) = s.call(&["send", "--guard", "Are you sure", "y\\r"]);
    assert_eq!((code, reason(&r)), (2, "guard"));
    assert!(detail(&r).contains("nothing was sent"));
    // Without it, the caller answers.
    let (code, r) = s.call(&["send", "y\\r"]);
    assert_eq!(code, 0, "{r}");
    let (_, r) = s.call(&["wait", "--ready"]);
    assert_eq!(r["facts"]["at_prompt"], true, "{r}");
}

#[test]
fn keys_after_a_guarded_prompt_are_not_sent() {
    let s = Session::new();
    s.start_bash();
    let (code, r) = s.call(&[
        "send",
        "--guard",
        "password",
        "read -s -p 'Password: ' p\\rhunter2\\recho typed\\r",
    ]);
    assert_eq!((code, reason(&r)), (2, "guard"), "{r}");
    let sent: Vec<&str> = r["trace"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["event"] == "sent")
        .filter_map(|e| e["text"].as_str())
        .collect();
    assert_eq!(sent, ["read -s -p 'Password: ' p\\r"]);
    assert!(!view(&r).contains("typed"));
    s.call(&["send", "\\x03"]);
}

#[test]
fn run_does_not_answer_a_question() {
    let s = Session::new();
    let kept = s.path("kept");
    std::fs::write(&kept, "").unwrap();
    s.call(&["start", "rm", "-i", kept.to_str().unwrap()]);
    let (_, r) = s.call(&["run", "--guard", "remove", "yes"]);
    assert_eq!(reason(&r), "guard", "{r}");
    assert!(kept.exists());
    s.call(&["stop"]);
    // One of the shell's own, with a line editor, looks much like a prompt.
    s.start_bash();
    for asks in ["read -e -p 'Delete? ' a", "if true; then"] {
        s.call(&["run", "--timeout_ms", "3000", asks]);
        let (code, r) = s.call(&["run", "ls"]);
        assert_eq!(code, 64, "{asks}: {r}");
        s.call(&["send", "\\x03"]);
    }
    // Another program's, whatever its editor or its modes.
    for program in [
        "bash --norc -c \"read -e -p 'Delete? ' x\"",
        "bash -c \"read -n1 -p 'Delete? ' x\"",
        r#"bash -c 'printf "\e[?1049h\e[?2004h"; read -n1; printf "\e[?2004l\e[?1049l"'"#,
    ] {
        s.call(&["run", "--timeout_ms", "3000", program]);
        let (code, r) = s.call(&["run", "ls"]);
        assert_eq!(code, 64, "{program}: {r}");
        s.call(&["send", "x\\r"]);
    }
}

#[test]
fn a_refusal_leaves_the_last_output_to_be_told() {
    let s = Session::new();
    s.start_bash();
    s.call(&["send", "--quiet_ms", "10", "sleep 0.3; seq 100; exit 3\\r"]);
    std::thread::sleep(Duration::from_millis(700));
    let (code, _) = s.call(&["run", "ls"]);
    assert_eq!(code, 64);
    let (_, r) = s.call(&["wait"]);
    assert!(
        view(&r).starts_with("1\n2\n") && view(&r).contains("\n100\n"),
        "{r}"
    );
}

#[test]
fn a_guarded_prompt_that_is_slow_to_come_is_waited_for() {
    let s = Session::new();
    s.start_bash();
    let asks = "bash -c 'read a; sleep 0.5; read -p \"Overwrite? \" b; echo b=$b'\\rfirst\\ry\\r";
    let (_, r) = s.call(&["send", "--timeout_ms", "5000", "--guard", "Overwrite", asks]);
    if cfg!(target_os = "macos") {
        // Nothing shows that the program asks for the second line, which could answer a question.
        assert!(
            detail(&r).ends_with("sent 1 of 3 lines, and not the rest"),
            "{r}"
        );
    } else {
        assert_eq!(reason(&r), "guard", "{r}");
    }
    assert!(!view(&r).contains("b=y"), "{r}");
}

#[test]
fn a_long_command_stops_at_its_bound_and_keeps_running() {
    let s = Session::new();
    s.start_bash();
    let (code, r) = s.call(&["run", "--timeout_ms", "300", "sleep", "30"]);
    assert_eq!((code, reason(&r)), (2, "bound"), "{r}");
    assert!(detail(&r).contains("still runs"));
    assert_eq!(
        (
            r["facts"]["running"].as_bool(),
            r["facts"]["at_prompt"].as_bool()
        ),
        (Some(true), Some(false))
    );
    let (code, _) = s.call(&["run", "true"]);
    assert_eq!(code, 64, "run while a command runs is refused");
    let (code, r) = s.call(&["send", "\\x03"]);
    assert_eq!(code, 0, "{r}");
    let (_, r) = s.call(&["wait", "--ready"]);
    assert_eq!(r["facts"]["at_prompt"], true, "{r}");
}

#[test]
fn a_command_that_waits_for_input_is_told_from_one_that_works() {
    for shell in ["bash", "zsh"] {
        let s = Session::new();
        s.call(&["start", shell]);
        for (line, waiting, answer) in [
            ("sh -c 'printf \"Name? \"; read x'", "line", "bob\\r"),
            (
                "stty -echo; sh -c 'read x'; stty echo",
                "hidden",
                "secret\\r",
            ),
            ("bash --norc", "keys", "exit\\r"),
            // The rest of a command.
            ("if true; then", "keys", "fi\\x03"),
        ] {
            // macOS shows only that a line is hidden.
            let (why, waiting) = match waiting {
                "line" | "keys" if cfg!(target_os = "macos") => ("bound", "unknown"),
                seen => ("changed", seen),
            };
            let (_, r) = s.call(&["run", "--timeout_ms", "3000", line]);
            assert_eq!(reason(&r), why, "{line}: {r}");
            assert_eq!(r["facts"]["waiting"], waiting, "{line}: {r}");
            assert_eq!(r["facts"]["at_prompt"], false, "{line}: {r}");
            // The shell may take a moment to be back, which `send` does not wait for.
            s.call(&["send", answer]);
            let (_, r) = s.call(&["wait", "--ready"]);
            assert_eq!(r["facts"]["at_prompt"], true, "{line}: {r}");
        }
        let (_, r) = s.call(&["run", "--timeout_ms", "700", "sleep 1; (exit 3)"]);
        assert_eq!(reason(&r), "bound", "{r}");
        let waiting = &r["facts"]["waiting"];
        if cfg!(target_os = "macos") {
            assert_eq!(waiting, "unknown", "{r}");
        } else {
            assert!(waiting.is_null(), "{r}");
        }
        let (_, r) = s.call(&["wait", "--ready"]);
        assert_eq!(detail(&r), "exit 3", "{r}");
    }
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "macOS does not show what a program waits for"
)]
fn what_a_program_does_with_its_terminal_is_not_always_a_question() {
    let s = Session::new();
    s.start_bash();
    for line in [
        ": $(sleep 0.5)",
        "read -t 0.5 x < <(sleep 1)",
        "stty -echo; sleep 0.5; stty echo",
        "sleep 0.5 | python3 -c 'import os; os.splice(0, 1, 1)'",
    ] {
        let (_, r) = s.call(&["run", line]);
        assert_eq!(reason(&r), "done", "{line}: {r}");
    }
    // One whose first thread does not read asks all the same.
    let threaded = "python3 -c 'import threading; threading.Thread(target=input).start()'";
    let (_, r) = s.call(&["run", threaded]);
    assert_eq!(r["facts"]["waiting"], "line", "{r}");
    s.call(&["send", "bob\\r"]);
    // So does one that splices what is typed into a pipe, as `cat` of coreutils 9.12 does.
    let splice = "python3 -c 'import os; os.splice(0, os.pipe()[1], 99)'";
    let (_, r) = s.call(&["run", splice]);
    assert_eq!(r["facts"]["waiting"], "line", "{r}");
    s.call(&["send", "bob\\r"]);
    // One that takes keys may work meanwhile, as one that passes them on does: a wait for its text goes on.
    let relay = "sh -c 'stty raw; (sleep 1; echo DO\"\"NE; kill $$) & exec cat'; stty sane";
    let (_, r) = s.call(&["run", relay]);
    assert_eq!(r["facts"]["waiting"], "keys", "{r}");
    let (_, r) = s.call(&["wait", "--text", "DONE"]);
    assert_eq!(reason(&r), "done", "{r}");
}

#[test]
fn a_program_runs_on_while_no_request_does() {
    let s = Session::new();
    s.start_bash();
    let made = s.path("made");
    let line = format!("sleep 0.3; seq 20000; touch {}", made.display());
    let (_, r) = s.call(&["run", "--timeout_ms", "100", &line]);
    assert_eq!(reason(&r), "bound", "{r}");
    // More than a terminal holds: the program would stop there if no one read it.
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while !made.exists() {
        assert!(std::time::Instant::now() < deadline, "it stopped");
        std::thread::sleep(Duration::from_millis(20));
    }
    let (_, r) = s.call(&["wait", "--ready"]);
    assert_eq!(detail(&r), "exit 0", "{r}");
    assert!(view(&r).contains("\n20000\n"), "{r}");
}

#[test]
fn the_last_output_of_a_program_that_ends_is_shown() {
    let s = Session::new();
    for _ in 0..5 {
        let (_, r) = s.call(&["start", "sh", "-c", "seq 20000; echo LAST"]);
        assert_eq!(reason(&r), "ended", "{r}");
        assert!(view(&r).ends_with("LAST\n"), "{r}");
    }
}

#[test]
fn a_line_the_shell_does_not_run_has_no_exit_status() {
    for shell in ["bash", "zsh"] {
        let s = Session::new();
        s.call(&["start", shell]);
        s.call(&["run", "false"]);
        let (code, r) = s.call(&["run", "echo \"no!such\""]);
        assert_eq!((code, reason(&r)), (2, "changed"), "{r}");
        assert!(detail(&r).contains("ran no command"), "{r}");
    }
}

#[test]
fn a_paste_goes_whole_to_a_program_that_tells_it_from_typing() {
    let s = Session::new();
    s.start_bash();
    // Typed, the tabs would complete and each line would run by itself.
    let (_, r) = s.call(&[
        "send",
        "--paste",
        "for i in 1 2; do\n\techo \"<\\t$i>\"\ndone",
        "\\r",
    ]);
    assert!(view(&r).ends_with("done\n<\\t1>\n<\\t2>\n$\n"), "{r}");
    let sent = r["trace"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["event"] == "sent");
    assert_eq!(sent.count(), 2, "{r}");
    // To any other it is typed, at once, but with a guard line by line: one of them could answer a question.
    let got = s.path("got");
    let cat = format!("cat > {}", got.display());
    s.call(&["run", "--timeout_ms", "3000", &cat]);
    let lines = "line\n".repeat(200);
    let (_, r) = s.call(&["send", "--timeout_ms", "3000", "--paste", &lines, "\\x04"]);
    assert_eq!(reason(&r), "done", "{r}");
    assert_eq!(std::fs::read_to_string(got).unwrap(), lines);
    s.call(&["run", "--timeout_ms", "3000", "bash --norc --noediting"]);
    let asks = "read -p 'Sure? ' x\necho \"answered $x\"\n";
    let (_, r) = s.call(&["send", "--guard", "sure", "--paste", asks, "\\r"]);
    assert_eq!(reason(&r), "guard", "{r}");
}

#[test]
fn wait_for_text_and_for_quiet() {
    let s = Session::new();
    s.start_bash();
    s.call(&["send", "sleep 0.4; echo REA''DY\\r"]);
    let (code, r) = s.call(&["wait", "--text", "READY", "--timeout_ms", "5000"]);
    assert_eq!(
        (code, detail(&r)),
        (0, "\"READY\" is on the screen".to_owned()),
        "{r}"
    );
    let (code, r) = s.call(&["wait", "--quiet_ms", "100"]);
    assert_eq!((code, detail(&r)), (0, "quiet".to_owned()), "{r}");
    let (code, r) = s.call(&["wait", "--text", "NEVER", "--timeout_ms", "200"]);
    assert_eq!((code, reason(&r)), (2, "bound"));
    let (code, r) = s.call(&["wait", "--text", "NEVER", "--quiet_ms", "100"]);
    assert_eq!((code, detail(&r)), (0, "quiet".to_owned()), "{r}");
    // With nothing named: at once at a prompt with nothing new, and at once with what came since the last reply.
    let (code, r) = s.call(&["wait"]);
    let at_prompt = "the shell is at its prompt".to_owned();
    assert_eq!((code, detail(&r)), (0, at_prompt), "{r}");
    s.call(&["send", "--quiet_ms", "10", "sleep 0.3; echo LATE\\r"]);
    std::thread::sleep(Duration::from_millis(600));
    let (_, r) = s.call(&["wait"]);
    assert_eq!(reason(&r), "changed", "{r}");
    assert!(view(&r).contains("LATE\n"), "{r}");
    // A text that scrolled off before its command ended came all the same.
    s.call(&[
        "send",
        "--quiet_ms",
        "10",
        "sleep 0.3; echo NEE''DLE; seq 60\\r",
    ]);
    std::thread::sleep(Duration::from_millis(600));
    let (_, r) = s.call(&["wait", "--text", "NEEDLE"]);
    assert_eq!(reason(&r), "done", "{r}");
    // The command that was to write the text ends without it.
    s.call(&["send", "echo OLD; sleep 0.4; (exit 4)\\r"]);
    let (_, r) = s.call(&["wait", "--text", "NEVER "]);
    let ended = "the command ended: exit 4".to_owned();
    assert_eq!((reason(&r), detail(&r)), ("changed", ended), "{r}");
    // A text that a reply showed is not waited for again: the next one is.
    s.call(&["send", "--quiet_ms", "10", "sleep 0.4; echo O''LD\\r"]);
    let (_, r) = s.call(&["wait", "--text", "OLD"]);
    assert_eq!(reason(&r), "done", "{r}");
    assert!(view(&r).starts_with("OLD\n"), "{r}");
    s.call(&["wait", "--ready"]);
    let (_, r) = s.call(&["wait", "--text", "OLD", "--timeout_ms", "100"]);
    assert!(detail(&r).contains("did not come again"), "{r}");
    // One on a row that says something else meanwhile came again.
    let again =
        r"printf 'up'; sleep 0.4; printf '\r\033[Kdown'; sleep 0.4; printf '\r\033[Kup'; sleep 0.4";
    s.call(&["run", "--timeout_ms", "200", again]);
    let (_, r) = s.call(&["wait", "--text", "up"]);
    assert_eq!(reason(&r), "done", "{r}");
    s.call(&["wait", "--ready"]);
    // A program that has ended still shows its text.
    s.call(&["send", "--quiet_ms", "10", "sleep 0.3; echo B''YE; exit\\r"]);
    std::thread::sleep(Duration::from_millis(600));
    let (_, r) = s.call(&["wait", "--text", "BYE"]);
    assert_eq!(reason(&r), "done", "{r}");
    let (_, r) = s.call(&["wait", "--text", "NEVER"]);
    assert_eq!(reason(&r), "ended", "{r}");
}

#[test]
fn keys_a_program_does_not_read_are_given_up_on_in_time() {
    let s = Session::new();
    s.call(&["start", "sh", "-c", "stty raw -echo; sleep 100"]);
    let keys = "k".repeat(4096);
    let began = std::time::Instant::now();
    // The terminal holds some 64 KiB for it first.
    let cut = (0..40)
        .map(|_| s.call(&["send", "--quiet_ms", "10", "--timeout_ms", "300", &keys]))
        .find(|(code, _)| *code != 0);
    let (code, r) = cut.expect("the terminal took every key");
    assert_eq!((code, reason(&r)), (2, "bound"), "{r}");
    assert!(detail(&r).contains("were not sent"), "{r}");
    assert!(began.elapsed() < Duration::from_secs(5));
}

#[test]
fn output_that_never_stops_holds_up_nothing_else() {
    let s = Session::new();
    s.start_bash();
    let started = std::time::Instant::now();
    let (_, r) = s.call(&["run", "(while sleep 0.005; do echo noise; done) &"]);
    assert_eq!(detail(&r), "exit 0", "{r}");
    let (code, r) = s.call(&["wait", "--text", "noise", "--quiet_ms", "5000"]);
    assert_eq!(
        (code, detail(&r)),
        (0, "\"noise\" is on the screen".to_owned())
    );
    assert!(started.elapsed() < Duration::from_secs(3));
}

#[test]
fn a_guard_sees_a_prompt_that_wrapped_and_one_that_is_open_already() {
    let s = Session::new();
    s.start_bash();
    let question = format!("read -p 'Overwrite {}? ' answer", "x".repeat(50));
    let (_, r) = s.call(&["run", "--guard", "overwrite", &question]);
    assert_eq!(reason(&r), "guard", "{r}");
    let (_, r) = s.call(&["send", "--guard", "overwrite", "y\\r"]);
    assert_eq!(reason(&r), "guard", "{r}");
    let started = std::time::Instant::now();
    let (_, r) = s.call(&["wait", "--guard", "overwrite"]);
    assert_eq!(reason(&r), "guard", "{r}");
    assert!(started.elapsed() < Duration::from_secs(3));
}

#[test]
fn a_guard_lets_output_that_passes_by_pass() {
    let s = Session::new();
    s.start_bash();
    let log = "seq -f 'line %.0f will overwrite' 1 20000";
    for _ in 0..3 {
        let (_, r) = s.call(&["run", "--guard", "overwrite", log]);
        assert_eq!(detail(&r), "exit 0", "{r}");
    }
}

#[test]
fn run_adds_nothing_to_keys_typed_ahead_of_the_prompt() {
    let s = Session::new();
    s.start_bash();
    s.call(&["send", "--quiet_ms", "10", "sleep 0.3\\r"]);
    s.call(&["send", "--quiet_ms", "10", "ls"]);
    std::thread::sleep(Duration::from_millis(600));
    let (code, r) = s.call(&["run", "echo hi"]);
    assert_eq!(code, 64, "{r}");
    s.call(&["send", "\\x03"]);
    let (_, r) = s.call(&["run", "echo hi"]);
    assert_eq!(detail(&r), "exit 0", "{r}");
    // Nor to those of a prompt that is drawn again.
    s.call(&["send", "echo a\\x0c"]);
    let (code, r) = s.call(&["run", "echo hi"]);
    assert_eq!(code, 64, "{r}");
    s.call(&["send", "\\x03"]);
    // A background job that writes at the prompt types nothing.
    s.call(&["run", "(sleep 0.2; echo $((40+2)) up) &"]);
    let (_, r) = s.call(&["wait", "--text", "42 up"]);
    assert_eq!(reason(&r), "done", "{r}");
    let (_, r) = s.call(&["run", "echo hi"]);
    assert_eq!(detail(&r), "exit 0", "{r}");
    // Nor does one that writes after a question was answered.
    s.call(&["run", "(sleep 2; echo $((40+3)) up) &"]);
    s.call(&["run", "--timeout_ms", "300", "read x"]);
    s.call(&["send", "--quiet_ms", "10", "y\\r"]);
    let (_, r) = s.call(&["wait", "--text", "43 up"]);
    assert_eq!(reason(&r), "done", "{r}");
    let (_, r) = s.call(&["run", "echo hi"]);
    assert_eq!(detail(&r), "exit 0", "{r}");
    // A terminal's answer that no one read is at the prompt too.
    s.call(&["run", "printf '\\033[6n'; sleep 0.1"]);
    let (code, r) = s.call(&["run", "echo hi"]);
    assert_eq!(code, 64, "{r}");
}

#[test]
fn a_prompt_the_users_own_hook_writes_each_time_is_still_marked() {
    for (shell, hook, plain) in [
        ("bash", "PROMPT_COMMAND='hook;'\n", "--norc"),
        ("zsh", "precmd_functions=(hook)\n", "-f"),
    ] {
        let s = Session::new();
        let rc = format!("hook() {{ PS1=\"<$?> \"; }}\n{hook}");
        std::fs::write(s.path(&format!("home/.{shell}rc")), rc).unwrap();
        let (_, r) = s.call(&["start", shell]);
        assert_eq!(detail(&r), "ready at its prompt", "{r}");
        let (_, r) = s.call(&["run", "false"]);
        assert_eq!(detail(&r), "exit 1", "{r}");
        assert!(view(&r).contains("<1>"), "{r}");
        // A shell it starts is not taken for this one, though it may inherit its prompt. macOS does not show that a
        // zsh, which inherits no mark with it, is at one.
        if !cfg!(target_os = "macos") || shell == "bash" {
            let (_, r) = s.call(&["run", &format!("export PS1; {shell} {plain}")]);
            assert_eq!(reason(&r), "changed", "{r}");
            let (_, r) = s.call(&["run", "(exit 9)"]);
            assert_eq!(r["facts"]["last_exit"]["value"], 1, "{r}");
            s.call(&["send", "\\x04"]);
        }
        // Nor is what another program marks.
        let (_, r) = s.call(&["run", r"printf '\033]133;D;5\007\033]133;B\007'; false"]);
        assert_eq!(detail(&r), "exit 1", "{r}");
    }
}

#[test]
fn commands_are_told_after_the_startup_files_are_read_again() {
    for (shell, rc) in [
        (
            "bash",
            "PS1='> '\nPROMPT_COMMAND=\"true; $PROMPT_COMMAND\"\n",
        ),
        ("bash", "PS1='> '\nPROMPT_COMMAND=true\n"),
        ("bash", "PS1='> '\nPS0='run '\n"),
        ("zsh", "PS1='> '\nmine() { :; }\npreexec_functions=(mine)\n"),
        (
            "zsh",
            "PS1='> '\nmine() { :; }\nzle -N zle-line-init mine\n",
        ),
    ] {
        // macOS's bash, before 5.1, has one hook, and here the user's own takes its place.
        if cfg!(target_os = "macos") && rc.contains("PROMPT_COMMAND=true") {
            continue;
        }
        let s = Session::new();
        std::fs::write(s.path(&format!("home/.{shell}rc")), rc).unwrap();
        s.call(&["start", shell]);
        let (_, r) = s.call(&["run", &format!(". ~/.{shell}rc")]);
        assert_eq!(detail(&r), "exit 0", "{rc}: {r}");
        let (_, r) = s.call(&["run", "(exit 3)"]);
        assert_eq!(detail(&r), "exit 3", "{rc}: {r}");
    }
}

#[test]
fn run_takes_its_line_as_it_is() {
    for shell in ["bash", "zsh"] {
        let s = Session::new();
        // A key of the user's that writes something else, as one that pairs quotes does.
        std::fs::write(s.path("home/.inputrc"), "\"x\": \"rewritten\"\n").unwrap();
        std::fs::write(s.path("home/.zshrc"), "bindkey -s x rewritten\n").unwrap();
        s.call(&["start", shell]);
        let (_, r) = s.call(&["run", "cat <<'E'\n\tx\nE\n(exit 5)"]);
        // macOS's bash, before 5.1, takes no paste.
        if cfg!(target_os = "macos") && shell == "bash" {
            assert_eq!(reason(&r), "refused", "{r}");
            continue;
        }
        assert_eq!(detail(&r), "exit 5", "{r}");
        assert!(view(&r).contains("\n        x\n"), "{r}");
    }
}

#[test]
fn a_reply_shows_what_no_reply_showed_before() {
    let s = Session::new();
    s.start_bash();
    let (_, r) = s.call(&["run", "seq", "1", "12"]);
    harness_kit::golden::check(&goldens(), "scroll.view", view(&r)).unwrap();
    let (_, r) = s.call(&["run", "echo hi"]);
    assert_eq!(view(&r), "$ echo hi\nhi\n$\n", "{r}");
    let (_, r) = s.call(&["look"]);
    assert_eq!(view(&r), "8\n9\n10\n11\n12\n$ echo hi\nhi\n$\n", "{r}");
    // A full-screen program's screen is shown whole each time, and what came before it once it is over.
    let full = r"printf 'before\n\033[?1049h\033[Hone\ntwo\n'; read -n1; printf '\033[2;1HTWO'; read -n1; printf '\033[?1049l'";
    let (_, r) = s.call(&["run", full]);
    assert!(view(&r) == "one\ntwo\n", "{r}");
    let (_, r) = s.call(&["send", "x"]);
    assert!(view(&r).starts_with("one\nTWO"), "{r}");
    let (_, r) = s.call(&["send", "x"]);
    assert!(view(&r).ends_with("\nbefore\n$\n"), "{r}");
}

#[test]
fn run_works_where_a_program_marks_its_prompt() {
    let s = Session::new();
    // A REPL that reads whole lines, and is slow.
    let repl =
        r#"while printf '> \033]133;B\007' && read -r line; do sleep 0.3; echo "got $line"; done"#;
    s.call(&["start", "bash", "-c", repl]);
    let (_, r) = s.call(&["run", "one"]);
    assert_eq!(
        (reason(&r), view(&r)),
        ("done", "> one\ngot one\n>\n"),
        "{r}"
    );
    // What the line was is on the screen: the trace has no need of it.
    assert_eq!(r["trace"], serde_json::json!([]), "{r}");
    let (code, _) = s.call(&["send", "tw"]);
    assert_eq!(code, 0);
    let (code, r) = s.call(&["run", "three"]);
    assert_eq!(code, 64, "{r}");
}

#[test]
fn run_works_in_python_and_leaves_its_questions_alone() {
    for basic in ["0", "1"] {
        let s = Session::new();
        let user = s.path("home/startup.py");
        std::fs::write(&user, "import os\nmine = 40\n").unwrap();
        s.start_bash();
        s.call(&[
            "run",
            &format!("[ {basic} = 0 ] || export PYTHON_BASIC_REPL=1"),
        ]);
        let (_, r) = s.call(&["run", "python3 -q"]);
        assert_eq!(r["facts"]["at_prompt"], true, "{r}");
        let (_, r) = s.call(&["run", "import time; time.sleep(0.4); 40 + 2"]);
        assert_eq!(reason(&r), "done", "{r}");
        assert!(view(&r).contains("\n42\n"), "{r}");
        // The rest of a block is no prompt, and neither is a question.
        for asks in ["if True:", "\n\nx = input('Delete? ')"] {
            s.call(&["send", "--paste", asks, "\\r"]);
            let (code, r) = s.call(&["run", "y"]);
            assert_eq!(code, 64, "{asks}: {r}");
            s.call(&["send", "\\x03"]);
        }
        s.call(&["send", "\\x04"]);
        // What the user has Python read as it starts is read too.
        s.call(&["stop"]);
        let out = Command::new(BIN)
            .env("HOME", s.path("home"))
            .env("PYTHONSTARTUP", &user)
            .env("PYTHON_BASIC_REPL", if basic == "0" { "" } else { "1" })
            .arg("--dir")
            .arg(s.path("s"))
            .args(["start", "python3", "-q"])
            .output()
            .unwrap();
        assert!(out.status.success());
        let (_, r) = s.call(&["run", "mine + 2, os.environ['PYTHONSTARTUP']"]);
        assert!(
            view(&r).contains("(42, '") && view(&r).contains("startup.py"),
            "{r}"
        );
        // A prompt in colours, as Python's own manual has them written, or as they often are.
        for prompt in [r"\1\33[32m\2py> \1\33[0m\2", r"\33[32mpy> \33[0m"] {
            std::fs::write(&user, format!("import sys\nsys.ps1 = '{prompt}'\n")).unwrap();
            s.call(&["stop"]);
            let out = Command::new(BIN)
                .env("HOME", s.path("home"))
                .env("PYTHONSTARTUP", &user)
                .env("PYTHON_BASIC_REPL", if basic == "0" { "" } else { "1" })
                .arg("--dir")
                .arg(s.path("s"))
                .args(["start", "python3", "-q"])
                .output()
                .unwrap();
            assert!(out.status.success());
            let (_, r) = s.call(&["run", "40 + 2"]);
            assert_eq!(reason(&r), "done", "{prompt}: {r}");
            assert!(view(&r).ends_with("\n42\npy>\n"), "{prompt}: {r}");
        }
    }
}

#[test]
fn any_program_and_its_end() {
    let s = Session::new();
    let (code, r) = s.call(&["start", "--rows", "6", "--cols", "30", "cat"]);
    assert_eq!((code, r["facts"]["shell"].is_null()), (0, true), "{r}");
    let (_, r) = s.call(&["send", "abc\\r"]);
    assert_eq!(view(&r), "abc\nabc\n");
    let (code, r) = s.call(&["send", "\\x04"]);
    assert_eq!(
        (code, reason(&r), r["facts"]["exit_status"].as_i64()),
        (3, "ended", Some(0)),
        "{r}"
    );
    // An ended program may be replaced; one that ends on its own ends the start.
    let (code, r) = s.call(&["start", "sh", "-c", "echo bye; exit 3"]);
    assert_eq!(
        (code, view(&r), r["facts"]["exit_status"].as_i64()),
        (3, "bye\n", Some(3)),
        "{r}"
    );
}

#[test]
fn a_program_gets_the_signals_its_launcher_ignored_at_their_defaults() {
    let s = Session::new();
    for (signal, status) in [("HUP", 129), ("INT", 130)] {
        // As under nohup, or a shell that traps ^C: the daemon the client starts inherits both ignored.
        let out = Command::new("sh")
            .args(["-c", "trap '' HUP INT; exec \"$0\" \"$@\""])
            .arg(BIN)
            .env("HOME", s.path("home"))
            .arg("--dir")
            .arg(s.path("s"))
            .args(["--json", "start", "sh", "-c"])
            .arg(format!("kill -{signal} $$; echo ignored"))
            .output()
            .unwrap();
        let r: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(r["facts"]["exit_status"], status, "{r}");
    }
}

#[test]
fn a_prompt_that_runs_commands_does_not_change_the_status() {
    let s = Session::new();
    std::fs::write(s.path("home/.bashrc"), "PS1='$(exit 7)> '\n").unwrap();
    s.call(&["start", "bash"]);
    let (_, r) = s.call(&["run", "(exit 3)"]);
    assert_eq!(detail(&r), "exit 3", "{r}");
}

/// Starts a plain job, a disowned one and a nohup one, which bash passes its hangup to none of but the first: their
/// pids.
fn start_jobs(s: &Session) -> Vec<String> {
    s.start_bash();
    let (_, r) = s.call(&[
        "run",
        "sleep 100 & a=$! ; sleep 101 & disown; b=$! ; nohup sleep 102 >/dev/null 2>&1 & c=$! ; echo pids=$a,$b,$c",
    ]);
    let pids: Vec<String> = view(&r)
        .lines()
        .find_map(|l| l.strip_prefix("pids="))
        .unwrap_or_else(|| panic!("{}", view(&r)))
        .split(',')
        .map(str::to_owned)
        .collect();
    assert_eq!(pids.len(), 3);
    pids
}

fn assert_ended(pids: &[String]) {
    std::thread::sleep(Duration::from_millis(200));
    for pid in pids {
        let state = Command::new("ps").args(["-o", "stat=", "-p", pid]).output();
        let state = String::from_utf8(state.unwrap().stdout).unwrap();
        let alive = !state.is_empty() && !state.starts_with('Z');
        assert!(!alive, "job {pid} outlived stop");
    }
}

#[test]
fn stop_during_a_command_ends_both_and_tells_what_it_wrote() {
    let s = Session::new();
    let pids = start_jobs(&s);
    std::thread::scope(|scope| {
        let run = scope.spawn(|| s.call(&["run", "echo halfway; sleep 100"]));
        std::thread::sleep(Duration::from_millis(300));
        let (code, r) = s.call(&["stop"]);
        assert_eq!(code, 0, "{r}");
        assert!(detail(&r).starts_with("stopped"), "{r}");
        let (code, r) = run.join().unwrap();
        assert_eq!(code, 2, "{r}");
        assert!(detail(&r).contains("cut short"), "{r}");
        assert!(view(&r).contains("\nhalfway"), "{r}");
    });
    assert_ended(&pids);
}

#[test]
fn a_command_whose_caller_has_gone_runs_on_and_the_next_wait_tells_of_it() {
    let s = Session::new();
    s.start_bash();
    let line = "echo halfway; sleep 5; (exit 3)";
    let mut run = Command::new(BIN)
        .arg("--dir")
        .arg(s.path("s"))
        .args(["run", line])
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(500));
    run.kill().unwrap();
    run.wait().unwrap();
    let began = Instant::now();
    let (_, r) = s.call(&["wait", "--text", "halfway"]);
    assert!(began.elapsed() < Duration::from_secs(4), "{r}");
    assert!(view(&r).contains("\nhalfway"), "{r}");
    let (_, r) = s.call(&["wait", "--ready"]);
    assert_eq!(detail(&r), "exit 3", "{r}");
}

#[test]
fn a_flood_of_output_is_bounded_and_leaves_the_session_working() {
    let s = Session::new();
    s.start_bash();
    let started = std::time::Instant::now();
    let (code, r) = s.call(&["run", "--timeout_ms", "1000", "yes"]);
    assert_eq!((code, reason(&r)), (2, "bound"), "{r}");
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "{:?}",
        started.elapsed()
    );
    let started = std::time::Instant::now();
    let (code, r) = s.call(&["send", "\\x03"]);
    assert_eq!(code, 0, "{r}");
    let (code, r) = s.call(&["look"]);
    assert_eq!(code, 0, "{r}");
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "{:?}",
        started.elapsed()
    );
    // Keys are counted as typed, not as bytes.
    let (_, r) = s.call(&["send", "é"]);
    assert!(detail(&r).contains("sent 1 key"), "{r}");
}

#[test]
fn clean_shells_skip_user_prompt_hooks_and_keep_command_tracking() {
    for shell in ["bash", "zsh"] {
        let s = Session::new();
        let home = s.path("home");
        std::fs::write(home.join(format!(".{shell}rc")), "exit 33\n").unwrap();
        let start = ["start", shell];
        let (_, reply) = s.call(&start);
        assert_eq!(reason(&reply), "ended", "{reply}");
        // The same daemon can start a clean shell after the first one exits.
        let (code, reply) = s.call(&["start", "--clean", shell]);
        assert_eq!((code, reason(&reply)), (0, "done"), "{reply}");
        let (_, reply) = s.call(&["run", r#"echo "$HOME"; false"#]);
        assert_eq!(detail(&reply), "exit 1", "{reply}");
        assert!(view(&reply).contains(home.to_str().unwrap()), "{reply}");
    }
}

#[test]
fn clean_start_refuses_login_and_unintegrated_programs_before_spawn() {
    let s = Session::new();
    let marker = s.path("home/started");
    let script = r#"touch "$HOME/started"; exit 0"#;
    std::fs::write(s.path("home/.bash_profile"), script).unwrap();
    for start in [
        &["start", "--clean", "bash", "-l"][..],
        &["start", "--clean", "bash", "--login"],
        &["start", "--clean", "bash", "-il"],
        &["start", "--clean", "zsh", "-f"],
        &["start", "--clean", "bash", "-c", script],
        &["start", "--clean", "sh", "-c", script],
        &["start", "--clean", "--plain", "bash"],
    ] {
        let (code, reply) = s.call(start);
        assert_eq!((code, reason(&reply)), (64, "refused"), "{reply}");
        assert!(!marker.exists());
    }
}

#[test]
fn clean_bash_does_not_append_commands_to_home_history() {
    let s = Session::new();
    let history = s.path("home/.bash_history");
    std::fs::write(&history, "previous command\n").unwrap();
    let (code, reply) = s.call(&["start", "--clean", "bash", "--noprofile"]);
    assert_eq!(code, 0, "{reply}");
    let (_, reply) = s.call(&["run", "echo synthetic"]);
    assert_eq!(detail(&reply), "exit 0", "{reply}");
    let (_, reply) = s.call(&["run", "exit"]);
    assert_eq!(reason(&reply), "ended", "{reply}");
    assert_eq!(
        std::fs::read_to_string(history).unwrap(),
        "previous command\n"
    );
}

#[test]
fn clean_zsh_skips_global_rc_and_keeps_its_startup_directory_local() {
    let s = Session::new();
    let (code, reply) = s.call(&["start", "--clean", "zsh", "-i"]);
    assert_eq!(code, 0, "{reply}");
    let (_, reply) = s.call(&[
        "run",
        "[[ ! -o GLOBAL_RCS && -z ${ZDOTDIR-} && -z ${HISTFILE-} ]]",
    ]);
    assert_eq!(detail(&reply), "exit 0", "{reply}");
}

#[test]
fn tty_harness_conforms() {
    let report = harness_kit::conformance::check(Path::new(BIN));
    assert!(report.passed(), "{:#?}", report.failures());
}
