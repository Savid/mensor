//! The harness over real commands, and the built binary: its contract, and what its `stop` leaves.

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use harness_kit::{Harness, Reply};
use serde_json::{Value, json};
use watch_harness::Watch;

const BIN: &str = env!("CARGO_BIN_EXE_watch-harness");

/// A session of the harness, ended with its sources when the test is.
struct Session(Watch);

impl Drop for Session {
    fn drop(&mut self) {
        self.0.stop();
    }
}

fn open(policy: Value) -> Session {
    let Value::Object(policy) = policy else {
        panic!("{policy} is not an object")
    };
    let policy = Watch::policy_spec().check(policy).unwrap();
    Session(Watch::open(Path::new("/"), &policy).unwrap())
}

impl Session {
    fn run(&mut self, command: &str, input: Value) -> Reply {
        let Value::Object(input) = input else {
            panic!("{input} is not an object")
        };
        let spec = (Watch::commands().into_iter())
            .find(|s| s.name == command)
            .unwrap();
        self.0.handle(command, &spec.check(input).unwrap())
    }

    /// Adds a source that runs `script` in `sh`.
    fn add(&mut self, name: &str, script: &str) {
        self.add_with(name, script, json!({}));
    }

    fn add_with(&mut self, name: &str, script: &str, mut input: Value) {
        input["name"] = json!(name);
        input["argv"] = json!(["sh", "-c", script]);
        let reply = self.run("add", input);
        assert_eq!(reply.code, 0, "{reply:?}");
    }

    fn wait(&mut self, input: Value) -> (String, String, String) {
        let reply = self.run("wait", input);
        (
            reply.stopped.reason.name().to_owned(),
            reply.stopped.detail,
            reply.view,
        )
    }
}

fn eventually(what: &str, mut done: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(5);
    while !done() {
        assert!(Instant::now() < until, "never: {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Whether a process runs with `word` as one of its arguments.
fn runs(word: &str) -> bool {
    let all = std::fs::read_dir("/proc").unwrap().flatten();
    all.filter_map(|p| std::fs::read(p.path().join("cmdline")).ok())
        .any(|line| line.split(|b| *b == 0).any(|arg| arg == word.as_bytes()))
}

#[test]
fn the_binary_keeps_the_contract() {
    let report = harness_kit::conformance::check(Path::new(BIN));
    assert!(report.passed(), "{:#?}", report.failures());
}

#[test]
fn a_line_printed_between_calls_is_found_once() {
    let mut s = open(json!({}));
    s.add("api", "echo ready; exec sleep 50");
    eventually("the line", || {
        s.run("read", json!({})).view.contains("ready")
    });
    let ready = json!({"match": ["api=^ready$"], "timeout_ms": 5000});
    let (reason, detail, _) = s.wait(ready);
    assert_eq!(reason, "done", "{detail}");
    assert!(detail.ends_with("before this wait"), "{detail}");
    // Passed, it is not found again, and the wait that ran out says where it was.
    let (reason, detail, _) = s.wait(json!({"match": ["*=ready"], "timeout_ms": 50}));
    assert_eq!(reason, "bound", "{detail}");
    assert!(detail.contains("the last match was api's #1"), "{detail}");
}

#[test]
fn sources_ready_in_another_order_are_each_waited_for() {
    let mut s = open(json!({}));
    s.add("db", "echo db ready; exec sleep 50");
    s.add("api", "sleep 0.2; echo api ready; exec sleep 50");
    let ready = |name: &str| json!({"match": [format!("{name}=ready")], "timeout_ms": 5000});
    assert_eq!(s.wait(ready("api")).0, "done");
    assert_eq!(s.wait(ready("db")).0, "done");
}

#[test]
fn a_steady_stretch_is_broken_by_a_match_or_an_end_and_says_what_it_did_not_see() {
    let mut s = open(json!({}));
    s.add("api", "sleep 0.1; echo 'ERROR one'; exec sleep 50");
    s.add("job", "sleep 0.4; echo cannot go on; exit 7");
    let steady = |ms: u64| json!({"match": ["api=ERROR"], "steady_ms": ms});
    let (reason, detail, _) = s.wait(steady(20_000));
    assert_eq!(reason, "changed", "{detail}");
    assert!(detail.starts_with("api matched \"ERROR\""), "{detail}");
    // A source no pattern names ends the stretch too, and what led to its end is told.
    let (reason, detail, view) = s.wait(steady(20_000));
    assert_eq!(reason, "changed", "{detail}");
    assert!(detail.starts_with("job exited 7"), "{detail}");
    assert!(view.contains("job: cannot go on"), "{view}");
    let began = Instant::now();
    let (reason, detail, _) = s.wait(json!({"match": ["*=ERROR"], "steady_ms": 300}));
    assert_eq!(reason, "done", "{detail}");
    assert!(began.elapsed() >= Duration::from_millis(300));
    assert!(detail.contains("job, which exited 7"), "{detail}");
    assert!(detail.contains("; printed nothing: api"), "{detail}");
}

#[test]
fn a_wait_for_a_source_that_has_ended_does_not_run_to_its_timeout() {
    let mut s = open(json!({}));
    s.add("job", "echo nothing of note");
    assert!(s.wait(json!({})).1.starts_with("job exited 0"));
    let (reason, detail, _) = s.wait(json!({"match": ["job=done"], "timeout_ms": 60000}));
    assert_eq!(reason, "ended", "{detail}");
    assert!(detail.contains("job exited 0"), "{detail}");
}

#[test]
fn what_follows_a_match_is_shown_and_passed() {
    let mut s = open(json!({}));
    s.add(
        "api",
        "echo Traceback; sleep 0.05; echo '  File a.py'; echo 'KeyError: b'; sleep 0.5; echo KeyError again; exec sleep 50",
    );
    let error = json!({"match": ["api=Traceback|Error"], "timeout_ms": 5000});
    let (_, _, view) = s.wait(error.clone());
    assert!(view.contains("KeyError: b"), "{view}");
    let (_, _, view) = s.wait(error);
    assert!(
        view.contains("KeyError again") && !view.contains("KeyError: b"),
        "{view}"
    );
}

#[test]
fn a_flood_is_told_by_kind_and_a_kind_once() {
    let mut s = open(json!({}));
    let requests = "seq 1 3000 | sed 's/.*/GET \\/user\\/& 200/'";
    let script = format!(
        "{requests}; echo 'pool low'; {requests}; echo end 1; sleep 0.6; {requests}; echo 'pool gone'; echo end 2; exec sleep 50"
    );
    s.add("api", &script);
    let end = |n: u32| json!({"match": [format!("api=^end {n}")], "timeout_ms": 5000});
    let (_, _, view) = s.wait(end(1));
    assert!(view.contains("6000x #6001 "), "{view}");
    assert!(
        view.contains("  #3001 ") && view.contains("pool low"),
        "{view}"
    );
    // What it told before it only counts, so that what is new stands out.
    let (_, _, view) = s.wait(end(2));
    assert!(view.contains("lines of 1 known kinds\n"), "{view}");
    assert!(
        view.contains("pool gone") && !view.contains("GET"),
        "{view}"
    );
}

#[test]
fn a_wait_for_what_is_new_stops_at_a_line_unlike_those_before() {
    let mut s = open(json!({}));
    s.add("api", "seq 1 500 | sed 's/.*/GET 200 in &ms/'; echo started; sleep 0.5; echo GET 200 in 7ms; echo started; echo GET 503 in 7ms; echo serving stale prices; exec sleep 50");
    eventually("the lines", || {
        s.run("read", json!({})).view.contains("started")
    });
    let new = json!({"new": true, "from_now": true, "steady_ms": 5000});
    let (reason, detail, view) = s.wait(new.clone());
    assert_eq!(reason, "changed", "{detail}");
    assert!(
        view.contains("> #504 ") && view.contains("serving stale prices"),
        "{view}"
    );
    // What was told after it is no news to the next.
    let (reason, detail, _) = s.wait(json!({"new": true, "steady_ms": 200}));
    assert_eq!(reason, "done", "{detail}");
}

#[test]
fn an_ignored_line_is_neither_a_match_nor_new() {
    let mut s = open(json!({}));
    s.add(
        "api",
        "echo started; echo errors: 0; echo error: pool gone; exec sleep 50",
    );
    let (_, _, view) =
        s.wait(json!({"match": ["*=error"], "ignore": ["*=errors: 0"], "timeout_ms": 5000}));
    assert!(view.contains("> #3 "), "{view}");
    s.add("api", "echo starting; echo odd; exec sleep 50");
    let (_, _, view) = s.wait(json!({"new": true, "ignore": ["api=^start"], "timeout_ms": 5000}));
    assert!(
        view.contains("api: odd") && view.contains("> #7 "),
        "{view}"
    );
    let read = s.run("read", json!({"match": "error", "ignore": "gone"}));
    assert_eq!(read.stopped.detail, "all 1");
}

#[test]
fn a_match_comes_with_what_another_source_said_of_it() {
    let mut s = open(json!({}));
    s.add("client", "sleep 0.2; echo 500 for req-7; exec sleep 50");
    s.add(
        "api",
        "sleep 0.22; echo req-7: pool exhausted; exec sleep 50",
    );
    let (_, _, view) = s.wait(json!({"match": ["*=^500"], "timeout_ms": 5000}));
    assert!(view.contains("api: req-7: pool exhausted"), "{view}");
}

#[test]
fn what_another_pattern_matches_or_an_end_after_a_match_is_left_for_the_next_wait() {
    let mut s = open(json!({}));
    s.add("api", "echo ready; echo ERROR; exec sleep 50");
    s.add("job", "sleep 0.05; exit 4");
    let either = json!({"match": ["*=ready", "*=ERROR"], "timeout_ms": 5000});
    assert!(s.wait(either.clone()).1.contains("\"ready\""));
    assert!(s.wait(either.clone()).1.contains("\"ERROR\""));
    assert!(s.wait(either).1.starts_with("job exited 4"));
}

#[test]
fn an_end_told_with_a_match_does_not_stop_the_next_wait() {
    let mut s = open(json!({}));
    s.add("api", "echo panic: no pool; exit 1");
    let (_, _, view) = s.wait(json!({"match": ["api=panic"]}));
    assert!(view.contains("-- exited 1"), "{view}");
    s.add("job", "sleep 0.2; exit 4");
    assert!(s.wait(json!({})).1.starts_with("job exited 4"));
}

#[test]
fn a_source_that_floods_loses_only_its_own_lines_and_says_so() {
    let mut s = open(json!({}));
    s.add("quiet", "echo keep me; exec sleep 50");
    eventually("the line", || {
        s.run("read", json!({})).view.contains("keep")
    });
    s.add("loud", "seq 1 300000; exec sleep 50");
    eventually("the flood", || {
        s.run("read", json!({"limit": 1})).view.contains("300000")
    });
    let (_, detail, _) = s.wait(json!({"match": ["*=no such"], "timeout_ms": 0}));
    assert!(
        detail.contains("lines of loud, printed faster than they were read"),
        "{detail}"
    );
    assert!(!detail.contains("quiet"), "{detail}");
    assert!(
        s.run("read", json!({"source": "quiet"}))
            .view
            .contains("keep me")
    );
}

#[test]
fn a_probe_keeps_only_what_changes_and_a_wait_stops_when_it_begins_to_fail() {
    let dir = tempfile::tempdir().unwrap();
    let up = dir.path().join("up");
    std::fs::write(&up, "pod-a up\npod-b up\n").unwrap();
    let mut s = open(json!({}));
    let script = format!("cat {} 2>/dev/null", up.display());
    s.add_with("pods", &script, json!({"every_ms": 100}));
    let (reason, detail, view) = s.wait(json!({"match": ["pods=down"], "steady_ms": 500}));
    assert_eq!(reason, "done", "{detail}");
    assert_eq!(view.matches("pod-a up").count(), 1, "{view}");
    std::fs::write(&up, "pod-a down\n").unwrap();
    let (reason, detail, view) = s.wait(json!({"match": ["pods=down"], "timeout_ms": 5000}));
    assert_eq!(reason, "done", "{detail}");
    assert!(view.contains("no longer: pod-b up"), "{view}");
    std::fs::remove_file(&up).unwrap();
    let (reason, detail, _) = s.wait(json!({"match": ["pods=nothing"], "timeout_ms": 5000}));
    assert_eq!(reason, "changed", "{detail}");
    assert!(
        detail.contains("pods exited 1; the run before exited 0"),
        "{detail}"
    );
}

#[test]
fn a_restart_stops_no_wait_and_its_gap_is_told() {
    let mut s = open(json!({}));
    s.add_with(
        "log",
        "echo connected; sleep 0.1; exit 3",
        json!({"restart": true}),
    );
    let (reason, detail, view) = s.wait(json!({"match": ["log=ERROR"], "steady_ms": 1500}));
    assert_eq!(reason, "done", "{detail}");
    assert!(
        detail.contains("what log did while it restarted, 1 times"),
        "{detail}"
    );
    assert!(view.contains("-- exited 3"), "{view}");
}

#[test]
fn adding_a_name_again_replaces_its_command_and_no_wait_goes_back() {
    let mut s = open(json!({}));
    s.add("api", "echo ERROR old; exec sleep 50.111");
    eventually("the line", || s.run("read", json!({})).view.contains("old"));
    s.add("api", "sleep 0.1; echo ready; exec sleep 50");
    assert!(!runs("50.111"));
    let (_, detail, view) = s.wait(json!({"match": ["api=ERROR|ready"], "timeout_ms": 5000}));
    assert!(view.contains("> #4 "), "{view}");
    assert!(detail.contains("api matched"), "{detail}");
    assert!(
        s.run("read", json!({"match": "ERROR old"}))
            .view
            .contains("#1 ")
    );
}

#[test]
fn from_now_passes_over_lines_but_not_an_end() {
    let mut s = open(json!({}));
    s.add(
        "api",
        "echo ERROR old; sleep 1; echo ERROR new; exec sleep 50",
    );
    s.add("job", "sleep 1.5; exit 1");
    eventually("the line", || s.run("read", json!({})).view.contains("old"));
    let new = json!({"match": ["api=ERROR"], "from_now": true, "timeout_ms": 5000});
    let (_, _, view) = s.wait(new.clone());
    assert!(
        view.starts_with("  1 unread lines passed over, 1 of them matching\n"),
        "{view}"
    );
    assert!(
        view.contains("> #2 ") && view.contains("ERROR new"),
        "{view}"
    );
    eventually("the end", || {
        s.run("sources", json!({})).view.contains("exited 1")
    });
    assert!(s.wait(new).1.starts_with("job exited 1"));
}

#[test]
fn a_dropped_source_leaves_nothing_running() {
    let mut s = open(json!({}));
    // Neither the command nor what it left in the background minds a SIGTERM.
    s.add(
        "stubborn",
        "trap '' TERM; sleep 50.222 & echo up; while :; do sleep 50.333; done",
    );
    s.wait(json!({"match": ["*=up"], "timeout_ms": 5000}));
    assert!(runs("50.222"));
    let reply = s.run("drop", json!({"names": ["stubborn"]}));
    assert_eq!(reply.code, 0, "{reply:?}");
    assert!(!runs("50.222") && !runs("50.333"));
    assert_eq!(s.run("sources", json!({})).stopped.detail, "0 sources");
}

#[test]
fn a_stop_during_a_wait_leaves_nothing_running() {
    let dir = tempfile::tempdir().unwrap();
    let harness = |args: &[&str]| {
        let mut command = Command::new(BIN);
        command.arg("--dir").arg(dir.path().join("s")).args(args);
        command
    };
    let add = harness(&["add", "--name", "a", "sleep", "50.444"]).output();
    assert!(add.unwrap().status.success());
    let mut waiting = harness(&["wait"]).spawn().unwrap();
    eventually("the source", || runs("50.444"));
    let stop = harness(&["stop", "--timeout", "200"]).output().unwrap();
    assert!(stop.status.success(), "{stop:?}");
    assert!(!runs("50.444"));
    let _ = waiting.wait();
}

#[test]
fn the_policy_names_the_commands_that_may_be_sources() {
    let mut s = open(json!({"allow": ["sleep 0", "echo hi *"]}));
    let mut add = |argv: &[&str]| s.run("add", json!({"name": "a", "argv": argv})).code;
    assert_eq!(add(&["sleep", "0"]), 0);
    assert_eq!(add(&["echo", "hi", "there"]), 0);
    assert_eq!(add(&["echo", "hi"]), 0);
    assert_eq!(add(&["sleep", "0", "0"]), 64);
    assert_eq!(add(&["echo", "ho", "hi"]), 64);
    assert_eq!(add(&["echo"]), 64);
}

#[test]
fn a_read_goes_forward_from_a_number_and_says_where_the_rest_is() {
    let mut s = open(json!({}));
    s.add("a", "seq 1 100");
    s.wait(json!({}));
    let newest = s.run("read", json!({"match": "0$", "limit": 2}));
    assert_eq!(newest.stopped.detail, "the newest 2 of 11");
    assert!(
        newest.view.contains("a: 100\n") && newest.view.ends_with("-- exited 0\n"),
        "{}",
        newest.view
    );
    let forward = s.run("read", json!({"from": 10, "limit": 3}));
    assert_eq!(forward.stopped.detail, "3 of 92; the next is #13");
    assert!(forward.view.starts_with("#10 "), "{}", forward.view);
}
