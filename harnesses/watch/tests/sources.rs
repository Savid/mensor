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

    /// Waits until the timeline has `text`, passing nothing.
    fn until(&mut self, text: &str) {
        let read = json!({"match": text, "limit": 1});
        eventually(text, || {
            self.run("read", read.clone()).facts["matching"] != 0
        });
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
    s.until("ready");
    let ready = json!({"match": ["api=^ready$"], "timeout_ms": 5000});
    let (reason, detail, _) = s.wait(ready);
    assert_eq!(reason, "done", "{detail}");
    assert!(detail.ends_with("before this wait"), "{detail}");
    // Passed, it is not found again, and a wait that finds nothing says where it was.
    for wait in [json!({"timeout_ms": 50}), json!({"steady_ms": 50})] {
        let mut wait = wait;
        wait["match"] = json!(["*=ready"]);
        let (reason, detail, _) = s.wait(wait);
        assert_ne!(reason, "changed", "{detail}");
        assert!(detail.contains("the last match was api's #1"), "{detail}");
    }
}

#[test]
fn sources_ready_in_another_order_are_each_waited_for() {
    let mut s = open(json!({}));
    // It ends too, and that a wait for another told so keeps nobody from its lines.
    s.add("db", "echo db ready");
    s.add("api", "sleep 0.2; echo api ready; exec sleep 50");
    let ready = |name: &str| json!({"match": [format!("{name}=ready")], "timeout_ms": 5000});
    assert!(s.wait(ready("api")).1.starts_with("db exited 0"));
    assert_eq!(s.wait(ready("api")).0, "done");
    assert_eq!(s.wait(ready("db")).0, "done");
}

#[test]
fn a_steady_stretch_is_broken_by_a_match_or_an_end() {
    let mut s = open(json!({}));
    s.add("api", "sleep 0.1; echo 'ERROR one'; exec sleep 50");
    s.add("job", "sleep 0.7; echo cannot go on; exit 7");
    let steady = json!({"match": ["api=ERROR"], "steady_ms": 20_000});
    let (reason, detail, _) = s.wait(steady.clone());
    assert_eq!(reason, "changed", "{detail}");
    assert!(detail.starts_with("api matched \"ERROR\""), "{detail}");
    // A source no pattern names ends the stretch too, and what led to its end is told.
    let reply = s.run("wait", steady);
    assert_eq!(reply.code, 2, "{reply:?}");
    assert!(
        reply.stopped.detail.starts_with("job exited 7"),
        "{reply:?}"
    );
    assert!(reply.view.contains("job: cannot go on"), "{reply:?}");
    assert_eq!(reply.facts["exit"], 7);
}

#[test]
fn a_steady_stretch_says_which_sources_were_silent() {
    let mut s = open(json!({}));
    s.add("api", "exec sleep 50");
    s.add("tick", "while :; do echo tick; sleep 0.05; done");
    let began = Instant::now();
    let (reason, detail, _) = s.wait(json!({"match": ["*=ERROR"], "steady_ms": 400}));
    assert_eq!(reason, "done", "{detail}");
    assert!(began.elapsed() >= Duration::from_millis(400));
    assert!(
        detail.contains("printed nothing: api for ") && !detail.contains("tick"),
        "{detail}"
    );
}

#[test]
fn nothing_is_steady_while_a_source_is_down() {
    let mut s = open(json!({}));
    s.add("job", "exit 0");
    s.add("api", "exit 3");
    s.until("exited 3");
    s.until("exited 0");
    let told = s.wait(json!({"timeout_ms": 0}));
    assert_eq!(told.0, "changed", "{told:?}");
    s.wait(json!({"timeout_ms": 300, "match": ["*=never"]}));
    let steady = |ignore: &str| json!({"steady_ms": 200, "timeout_ms": 1500, "ignore": [ignore]});
    let (reason, detail, _) = s.wait(steady("job=none"));
    assert_eq!(reason, "changed", "{detail}");
    assert!(detail.starts_with("not steady: api exited 3"), "{detail}");
    s.add("web", "exec sleep 50");
    assert_eq!(s.wait(steady("api=exited 3")).0, "done");
    // One that restarts all the while never is steady.
    s.add_with("log", "echo connected; exit 1", json!({"restart": true}));
    let (reason, detail, _) = s.wait(steady("api=exited 3"));
    assert_eq!(reason, "bound", "{detail}");
    assert!(detail.contains("log exited 1 at"), "{detail}");
}

#[test]
fn a_steady_wait_waits_until_a_probe_succeeds() {
    let dir = tempfile::tempdir().unwrap();
    let up = dir.path().join("up");
    let mut s = open(json!({}));
    let test = format!("test -e {}", up.display());
    s.add_with("up", &test, json!({"every_ms": 100}));
    let (reason, detail, _) = s.wait(json!({"steady_ms": 200, "timeout_ms": 600}));
    assert_eq!(reason, "bound", "{detail}");
    assert!(detail.contains("up has failed since"), "{detail}");
    s.add(
        "later",
        &format!("sleep 0.3; touch {}; exec sleep 50", up.display()),
    );
    let (reason, detail, _) = s.wait(json!({"steady_ms": 1, "timeout_ms": 5000}));
    assert_eq!(reason, "done", "{detail}");
    assert!(up.exists());
}

#[test]
fn a_probe_that_turned_often_is_told_once_as_it_is_now() {
    let dir = tempfile::tempdir().unwrap();
    let count = dir.path().join("n");
    std::fs::write(&count, "").unwrap();
    let mut s = open(json!({}));
    // Fails on every other run, for 41 runs, and then for good.
    let script = format!(
        "echo >> {0}; n=$(wc -l < {0}); [ $n -lt 41 ] && exit $((n % 2)); exit 1",
        count.display()
    );
    s.add_with("flap", &script, json!({"every_ms": 100}));
    eventually("the runs", || {
        std::fs::read_to_string(&count).unwrap().len() > 42
    });
    let (reason, detail, _) = s.wait(json!({"timeout_ms": 5000}));
    assert_eq!(reason, "changed", "{detail}");
    assert!(
        detail.starts_with("flap turned 40 times and last exited 1 at"),
        "{detail}"
    );
    let (reason, detail, _) = s.wait(json!({"timeout_ms": 200}));
    assert_eq!(reason, "bound", "{detail}");
}

#[test]
fn a_probe_that_hangs_fails_and_what_it_printed_is_compared() {
    let mut s = open(json!({}));
    s.add_with(
        "hung",
        "echo ERROR; exec sleep 50.555",
        json!({"every_ms": 100}),
    );
    let (reason, detail, _) =
        s.wait(json!({"match": ["hung=ERROR"], "steady_ms": 1000, "timeout_ms": 1500}));
    assert_eq!(reason, "bound", "{detail}");
    assert!(
        detail.contains("hung has not ended its first run"),
        "{detail}"
    );
    let (_, detail, _) = s.wait(json!({"match": ["hung=ERROR"], "timeout_ms": 20_000}));
    assert!(detail.starts_with("hung matched"), "{detail}");
    let sources = s.run("sources", json!({})).view;
    assert!(sources.contains("did not end within 10 s"), "{sources}");
}

#[test]
fn lost_lines_keep_a_stretch_from_being_steady() {
    let mut s = open(json!({}));
    s.add("loud", "echo PANIC; seq 1 300000; exec sleep 50");
    s.until("300000");
    let (reason, detail, _) = s.wait(json!({"match": ["*=PANIC"], "steady_ms": 200}));
    assert_eq!(reason, "bound", "{detail}");
    assert!(
        detail.contains("lines of loud, printed faster than they were read"),
        "{detail}"
    );
    s.add("loud", "echo PANIC; seq 1 300000; echo end; exec sleep 50");
    s.until("end");
    let (_, _, view) = s.wait(json!({"match": ["*=PANIC"], "from_now": true, "steady_ms": 200}));
    assert!(view.contains("of them lost before that"), "{view}");
}

#[test]
fn a_flood_does_not_keep_a_wait_from_what_another_source_printed() {
    let mut s = open(json!({}));
    for name in ["l1", "l2", "l3"] {
        s.add(name, "exec yes");
    }
    s.add(
        "quiet",
        "i=0; while :; do sleep 0.03; i=$((i+1)); echo tick $i $(date +%s%N); done",
    );
    let clock = || {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        now.unwrap().as_nanos()
    };
    let mut seen = 0;
    for _ in 0..10 {
        let before = clock() + 100_000_000;
        let (reason, detail, _) = s.wait(json!({"match": ["quiet=no such"], "steady_ms": 100}));
        assert_eq!(reason, "done", "{detail}");
        // What it had printed by then, a wait that said nothing matched has passed.
        let left = s.run("wait", json!({"match": ["quiet=tick"], "timeout_ms": 5000}));
        let line = left
            .view
            .lines()
            .find(|l| l.starts_with("> "))
            .unwrap()
            .to_owned();
        let printed: u128 = line.rsplit(' ').next().unwrap().parse().unwrap();
        seen += u32::from(printed + 1_000_000 > before);
    }
    assert_eq!(seen, 10);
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
fn how_a_run_ended_is_matched_and_ignored_like_a_line() {
    let mut s = open(json!({}));
    s.add("migrate", "exit 0");
    s.add("build", "sleep 0.3; echo built; exit 0");
    let built =
        json!({"match": ["build=exited 0"], "ignore": ["migrate=exited 0"], "timeout_ms": 5000});
    let (reason, detail, _) = s.wait(built);
    assert_eq!(reason, "done", "{detail}");
    assert!(detail.starts_with("build matched"), "{detail}");
}

#[test]
fn what_follows_a_match_is_told_but_still_found() {
    let mut s = open(json!({}));
    let trace = "echo Traceback; sleep 0.05; echo '  File a.py'; echo 'KeyError: b'";
    s.add(
        "api",
        &format!("{trace}; sleep 0.6; echo 'KeyError again'; exec sleep 50"),
    );
    let error = json!({"match": ["api=Traceback|Error"], "timeout_ms": 5000});
    let (_, _, view) = s.wait(error.clone());
    assert!(view.contains("KeyError: b"), "{view}");
    // To the same pattern what was shown is no news, and to another it is.
    let mut t = open(json!({}));
    t.add("api", &format!("{trace}; exec sleep 50"));
    t.wait(error.clone());
    assert_eq!(
        t.wait(json!({"match": ["api=Key"], "timeout_ms": 500})).0,
        "done"
    );
    let (_, _, view) = s.wait(error);
    assert!(view.contains("> #4 "), "{view}");
}

#[test]
fn a_match_that_was_not_shown_is_not_passed() {
    let mut s = open(json!({}));
    let words = "for c in g h i j k l m n o p q r s t u v; do echo info $c$c; done";
    s.add("api", &format!("echo ERROR cache miss; {words}; echo ERROR timeout; echo ERROR disk full; {words}; exec sleep 50"));
    s.until("ERROR disk");
    let error =
        |ignore: &str| json!({"match": ["api=ERROR"], "ignore": [ignore], "timeout_ms": 500});
    let (_, _, view) = s.wait(error("api=timeout"));
    assert!(
        view.contains("> #1 ") && view.contains("1 unread lines after it match too"),
        "{view}"
    );
    assert!(s.wait(error("api=nothing")).2.contains("> #18 "));
    assert_eq!(s.wait(error("api=nothing")).0, "bound");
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
    assert!(view.contains("  6000x #1-#6001 "), "{view}");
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
    s.add(
        "api",
        "seq 1 500 | sed 's/.*/GET 200 in &ms/'; echo started; exec sleep 50",
    );
    s.add(
        "db",
        "sleep 0.8; echo started; echo serving stale prices; exec sleep 50",
    );
    s.until("started");
    // It looks at every source, whichever a pattern names.
    let new = json!({"new": true, "match": ["api=ERROR"], "ignore": ["db=started"], "from_now": true, "steady_ms": 5000});
    let (reason, detail, view) = s.wait(new);
    assert_eq!(reason, "changed", "{detail}");
    assert!(view.contains("500x #1-#500 "), "{view}");
    assert!(view.contains("> #503 "), "{view}");
    assert_eq!(view.matches("serving stale prices").count(), 1, "{view}");
}

#[test]
fn a_source_of_too_many_kinds_blinds_only_the_wait_for_its_own() {
    let mut s = open(json!({}));
    s.add("loud", "seq 1500 | tr 0-9 g-p; exec sleep 50");
    s.add(
        "db",
        "echo up; sleep 0.8; echo FATAL disk gone; exec sleep 50",
    );
    eventually("the kinds", || {
        s.run("read", json!({"source": "loud"})).facts["matching"] == 1500
    });
    let new = json!({"new": true, "from_now": true, "steady_ms": 5000});
    let (_, detail, _) = s.wait(new.clone());
    assert!(
        detail.starts_with("db printed a new kind of line"),
        "{detail}"
    );
    let (reason, detail, _) = s.wait(json!({"new": true, "steady_ms": 100}));
    assert_eq!(reason, "bound", "{detail}");
    assert!(detail.contains("what is new from loud"), "{detail}");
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
    let (_, _, view) =
        s.wait(json!({"new": true, "ignore": ["api=^starting"], "timeout_ms": 5000}));
    assert!(view.contains("> #7 "), "{view}");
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
fn what_became_of_every_source_is_told_with_a_match_and_stops_no_other_wait() {
    let mut s = open(json!({}));
    s.add("api", "echo ready; sleep 1; echo ERROR; exec sleep 50");
    s.until("ready");
    s.add("job", "exit 4");
    s.until("exited 4");
    let ready = json!({"match": ["api=ready"], "ignore": ["job=nothing"], "timeout_ms": 5000});
    let (_, detail, _) = s.wait(ready);
    assert!(
        detail.contains("api matched") && detail.contains("; job exited 4 at"),
        "{detail}"
    );
    let (_, detail, _) = s.wait(json!({"match": ["api=ERROR"], "timeout_ms": 5000}));
    assert!(
        detail.starts_with("api matched \"ERROR\"") && !detail.contains("job"),
        "{detail}"
    );
}

#[test]
fn a_source_that_floods_loses_only_its_own_lines() {
    let mut s = open(json!({}));
    s.add("quiet", "echo keep me; exec sleep 50");
    s.until("keep me");
    s.add("loud", "seq 1 300000; exec sleep 50");
    s.until("300000");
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
fn a_prompt_is_a_line_though_it_does_not_end() {
    let mut s = open(json!({}));
    s.add("install", "printf 'Continue? '; exec sleep 50");
    let (reason, detail, _) = s.wait(json!({"match": ["install=Continue"], "timeout_ms": 5000}));
    assert_eq!(reason, "done", "{detail}");
}

#[test]
fn a_probe_keeps_what_changes_and_shows_what_it_answers() {
    let dir = tempfile::tempdir().unwrap();
    let up = dir.path().join("up");
    std::fs::write(&up, "a up\nb up\nup\nup\n").unwrap();
    let mut s = open(json!({}));
    let script = format!("cat {} 2>/dev/null", up.display());
    s.add_with("pods", &script, json!({"every_ms": 100}));
    let (reason, detail, view) = s.wait(json!({"match": ["pods=down"], "steady_ms": 500}));
    assert_eq!(reason, "done", "{detail}");
    assert!(view.contains(" ago: a up | b up | up | up"), "{view}");
    assert_eq!(
        s.run("read", json!({"match": "a up"})).stopped.detail,
        "all 1"
    );
    // One line of two that were the same goes too.
    std::fs::write(&up, "a down\nup\n").unwrap();
    let (reason, detail, _) = s.wait(json!({"match": ["pods=down"], "timeout_ms": 5000}));
    assert_eq!(reason, "done", "{detail}");
    let read = s.run("read", json!({"match": "no longer"}));
    assert!(
        read.view.contains("no longer: b up") && read.view.contains("no longer: up"),
        "{read:?}"
    );
    std::fs::remove_file(&up).unwrap();
    let (reason, detail, _) = s.wait(json!({"match": ["pods=nothing"], "timeout_ms": 5000}));
    assert_eq!(reason, "changed", "{detail}");
    assert!(detail.starts_with("pods exited 1 at"), "{detail}");
}

#[test]
fn a_restart_stops_no_wait_and_its_gap_is_told() {
    let mut s = open(json!({}));
    let once = "test -e $0 && { echo connected; exec sleep 50; }; touch $0; echo lost; exit 3";
    let dir = tempfile::tempdir().unwrap();
    let script = once.replace("$0", &dir.path().join("f").display().to_string());
    s.add_with("log", &script, json!({"restart": true}));
    let (reason, detail, view) = s.wait(json!({"match": ["log=ERROR"], "steady_ms": 500}));
    assert_eq!(reason, "done", "{detail}");
    assert!(
        detail.contains("what log did while it restarted, 1 times"),
        "{detail}"
    );
    assert!(
        view.contains("-- exited 3") && view.contains("connected"),
        "{view}"
    );
}

#[test]
fn adding_a_name_again_replaces_its_command_and_no_wait_goes_back() {
    let mut s = open(json!({}));
    s.add("api", "echo ERROR old; exec sleep 50.111");
    s.until("old");
    let again =
        json!({"name": "api", "argv": ["sh", "-c", "sleep 0.1; echo ready; exec sleep 50"]});
    let reply = s.run("add", again);
    assert!(
        reply
            .stopped
            .detail
            .contains("; 1 lines of the one before are unread"),
        "{reply:?}"
    );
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
    s.until("old");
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
    s.until("exited 1");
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
fn what_a_command_left_running_has_time_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let clean = dir.path().join("clean");
    let mut s = open(json!({}));
    let child = format!(
        "trap \"sleep 1.2; touch {}; exit\" TERM; echo up; while :; do sleep 0.05; done",
        clean.display()
    );
    s.add("api", &format!("sh -c '{child}' & wait"));
    s.wait(json!({"match": ["api=up"], "timeout_ms": 5000}));
    assert_eq!(s.run("drop", json!({"names": ["api"]})).code, 0);
    assert!(clean.exists());
}

/// Runs the built binary in a session of its own.
fn binary(dir: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(BIN);
    command.arg("--dir").arg(dir.join("s")).args(args);
    command
}

#[test]
fn a_stop_during_a_wait_leaves_nothing_running() {
    let dir = tempfile::tempdir().unwrap();
    let add = binary(dir.path(), &["add", "--name", "a", "sleep", "50.444"]).output();
    assert!(add.unwrap().status.success());
    let mut waiting = binary(dir.path(), &["wait"]).spawn().unwrap();
    eventually("the source", || runs("50.444"));
    let stop = binary(dir.path(), &["stop", "--timeout", "200"])
        .output()
        .unwrap();
    assert!(stop.status.success(), "{stop:?}");
    assert!(!runs("50.444"));
    let _ = waiting.wait();
}

#[test]
fn a_source_dies_with_its_daemon() {
    let dir = tempfile::tempdir().unwrap();
    let add = binary(dir.path(), &["add", "--name", "a", "sleep", "50.666"]).output();
    assert!(add.unwrap().status.success());
    eventually("the source", || runs("50.666"));
    let record = std::fs::read_to_string(dir.path().join("s/daemon.json")).unwrap();
    let record: Value = serde_json::from_str(&record).unwrap();
    let kill = Command::new("kill")
        .arg("-9")
        .arg(record["pid"].to_string())
        .status();
    assert!(kill.unwrap().success());
    eventually("its end", || !runs("50.666"));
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
        "{newest:?}"
    );
    let forward = s.run("read", json!({"from": 10, "limit": 3}));
    assert_eq!(forward.stopped.detail, "3 of 92; the next is #13");
    assert!(forward.view.starts_with("#10 "), "{forward:?}");
}
