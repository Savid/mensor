//! The harness over real commands, and the built binary: its contract, and what its `stop` leaves.

use std::fs::Permissions;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use harness_kit::{Harness, Reply};
use serde_json::{Value, json};
use watch_harness::Watch;

const BIN: &str = env!("CARGO_BIN_EXE_watch-harness");

/// A session of the harness, ended with its sources when the test is.
struct Session(Watch);

impl Drop for Session {
    fn drop(&mut self) {
        // Without a daemon nothing else kills what does not mind a SIGTERM.
        let sources = self.run("sources", json!({})).facts["sources"].clone();
        let names = sources.as_array().into_iter().flatten().map(|s| &s["name"]);
        let names: Vec<&Value> = names.collect();
        if !names.is_empty() {
            self.run("drop", json!({"names": names}));
        }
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

/// A time to sleep that no other test, of this run or another, sleeps for.
fn nap(id: u32) -> String {
    format!("50.{}{id:03}", std::process::id())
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
    // It ended well: that stops no wait for another, which tells it, and keeps nobody from its lines.
    s.add("db", "echo db ready");
    s.add("api", "sleep 0.2; echo api ready; exec sleep 50");
    let ready = |name: &str| json!({"match": [format!("{name}=ready")], "timeout_ms": 5000});
    let (reason, detail, _) = s.wait(ready("api"));
    assert_eq!(reason, "done", "{detail}");
    assert!(detail.contains("; db exited 0 at"), "{detail}");
    assert_eq!(s.wait(ready("db")).0, "done");
}

#[test]
fn a_name_with_a_star_stands_for_the_sources_that_begin_so() {
    let mut s = open(json!({}));
    s.add("my-web", "echo ready; exec sleep 50");
    s.until("ready");
    s.add("web-1", "exec sleep 50");
    s.add("web-2", "sleep 0.2; echo ready; exec sleep 50");
    let (reason, detail, _) = s.wait(json!({"match": ["web-*=ready"], "timeout_ms": 5000}));
    assert_eq!(reason, "done", "{detail}");
    assert!(detail.starts_with("web-2 matched"), "{detail}");
    assert_eq!(s.wait(json!({"match": ["my-web=ready"]})).0, "done");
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
    s.add("web", "exec sleep 50");
    let steady = |ignore: &str| json!({"steady_ms": 200, "timeout_ms": 1500, "ignore": [ignore]});
    let (reason, detail, _) = s.wait(steady("job=none"));
    assert_eq!(reason, "changed", "{detail}");
    assert!(detail.starts_with("not steady: api exited 3"), "{detail}");
    assert_eq!(s.wait(steady("api=exited 3")).0, "done");
    // One that restarts all the while never is steady.
    s.add_with("log", "echo connected; exit 1", json!({"restart": true}));
    let (reason, detail, _) = s.wait(steady("api=exited 3"));
    assert_eq!(reason, "bound", "{detail}");
    assert!(
        detail.contains("log exited 1 at") || detail.contains("only since"),
        "{detail}"
    );
}

#[test]
fn a_source_has_ended_once_its_command_has_whatever_it_left_running() {
    let mut s = open(json!({}));
    s.add("api", "trap '' TERM; sleep 100 & sleep 0.3; exit 1");
    let (reason, detail, _) = s.wait(json!({"steady_ms": 1000}));
    assert_eq!(reason, "changed", "{detail}");
    assert!(detail.starts_with("api exited 1 at 0.3"), "{detail}");
}

#[test]
fn a_steady_wait_waits_until_a_probe_succeeds() {
    let dir = tempfile::tempdir().unwrap();
    let up = dir.path().join("up");
    let mut s = open(json!({}));
    let test = format!("test -e {}", up.display());
    s.add_with("up", &test, json!({"every_ms": 100}));
    // That its failure is ignored makes it no success.
    for ignore in ["up=nothing", "up=exited"] {
        let wait = json!({"steady_ms": 200, "timeout_ms": 500, "ignore": [ignore]});
        let (reason, detail, _) = s.wait(wait);
        assert_eq!(reason, "bound", "{detail}");
        assert!(detail.contains("up has failed since"), "{detail}");
    }
    s.add(
        "later",
        &format!("sleep 0.3; touch {}; exec sleep 50", up.display()),
    );
    let (reason, detail, _) = s.wait(json!({"steady_ms": 1, "timeout_ms": 5000}));
    assert_eq!(reason, "done", "{detail}");
    assert!(up.exists());
}

#[test]
fn a_run_that_began_before_a_wait_makes_nothing_steady() {
    let dir = tempfile::tempdir().unwrap();
    let up = dir.path().join("up");
    std::fs::write(&up, "").unwrap();
    let mut s = open(json!({}));
    // Each run looks at once, and says a second later what it saw.
    let script = format!("test -e {}; r=$?; sleep 1; exit $r", up.display());
    s.add_with("health", &script, json!({"every_ms": 1100}));
    s.until("exited 0");
    std::thread::sleep(Duration::from_millis(300));
    std::fs::remove_file(&up).unwrap();
    let steady = json!({"steady_ms": 1, "from_now": true, "timeout_ms": 5000});
    let (_, detail, _) = s.wait(steady);
    assert!(detail.starts_with("health exited 1"), "{detail}");
}

#[test]
fn a_restart_that_is_ignored_hides_none_before_it() {
    let dir = tempfile::tempdir().unwrap();
    let count = dir.path().join("n");
    std::fs::write(&count, "").unwrap();
    let mut s = open(json!({}));
    let script = format!(
        "echo >> {0}; case $(wc -l < {0}) in 1) sleep 0.2; exit 1;; 2) exit 0;; esac; exec sleep 50",
        count.display()
    );
    s.add_with("log", &script, json!({"restart": true}));
    // It failed, and began again after 1.2 s: the stretch is steady 2 s after that.
    let wait = json!({"ignore": ["log=exited 0"], "steady_ms": 2000, "timeout_ms": 9000});
    let reply = s.run("wait", wait);
    assert_eq!(reply.code, 0, "{reply:?}");
    assert!(reply.facts["now"].as_u64() > Some(3200), "{reply:?}");
}

#[test]
fn a_probe_that_hangs_ends_no_steady_stretch() {
    let dir = tempfile::tempdir().unwrap();
    let up = dir.path().join("up");
    std::fs::write(&up, "").unwrap();
    let mut s = open(json!({}));
    let script = format!("test -e {} || exec sleep 60", up.display());
    s.add_with("health", &script, json!({"every_ms": 100}));
    s.add(
        "later",
        &format!("sleep 0.4; rm {}; exec sleep 50", up.display()),
    );
    let (reason, detail, _) = s.wait(json!({"steady_ms": 1000, "timeout_ms": 1500}));
    assert_eq!(reason, "bound", "{detail}");
    assert!(detail.contains("health has run since"), "{detail}");
}

#[test]
fn a_probe_is_matched_by_what_it_says_now_changed_or_not() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    std::fs::write(&state, "degraded\n").unwrap();
    let mut s = open(json!({}));
    s.add_with(
        "health",
        &format!("cat {}", state.display()),
        json!({"every_ms": 100}),
    );
    let degraded = |steady: u64| match steady {
        0 => json!({"match": ["health=degraded"], "timeout_ms": 5000}),
        ms => json!({"match": ["*=degraded"], "steady_ms": ms, "timeout_ms": 600}),
    };
    for _ in 0..3 {
        assert_eq!(s.wait(degraded(0)).0, "done");
    }
    let (reason, detail, _) = s.wait(degraded(200));
    assert_eq!(reason, "bound", "{detail}");
    assert!(
        detail.contains("health still prints \"degraded\""),
        "{detail}"
    );
    std::fs::write(&state, "fine\n").unwrap();
    assert_eq!(s.wait(degraded(200)).0, "done");
    // What it said before is no answer, though no wait passed it.
    for said in ["odd", "slow"] {
        std::fs::write(&state, said).unwrap();
        s.until(said);
    }
    let odd = json!({"match": ["health=odd"], "timeout_ms": 300});
    let (reason, detail, _) = s.wait(odd);
    assert_eq!(reason, "bound", "{detail}");
    assert_eq!(
        s.wait(json!({"match": ["health=exited 0"], "timeout_ms": 5000}))
            .0,
        "done"
    );
}

#[test]
fn a_run_that_cannot_start_fails_and_the_next_is_tried() {
    let dir = tempfile::tempdir().unwrap();
    let (program, away) = (dir.path().join("p"), dir.path().join("away"));
    std::fs::copy("/bin/true", &program).unwrap();
    let mut s = open(json!({}));
    let add = json!({"name": "p", "argv": [program], "every_ms": 100});
    assert_eq!(s.run("add", add).code, 0);
    assert_eq!(
        s.wait(json!({"steady_ms": 1, "timeout_ms": 5000})).0,
        "done"
    );
    std::fs::rename(&program, &away).unwrap();
    let (_, detail, _) = s.wait(json!({"timeout_ms": 5000}));
    assert!(detail.starts_with("p could not be started at"), "{detail}");
    std::fs::rename(&away, &program).unwrap();
    assert_eq!(
        s.wait(json!({"steady_ms": 1, "timeout_ms": 5000})).0,
        "done"
    );
}

#[test]
fn a_probe_that_turned_often_is_told_once_as_it_is_now() {
    let dir = tempfile::tempdir().unwrap();
    let count = dir.path().join("n");
    std::fs::write(&count, "").unwrap();
    let mut s = open(json!({}));
    // Fails on every other run, for 41 runs, and then for good.
    let script = format!(
        "echo >> {0}; n=$(wc -l < {0}); [ $n -lt 41 ] && exit $((n % 2 * 7)); exit 1",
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
        "echo ERROR; exec sleep 50",
        json!({"every_ms": 100}),
    );
    let (reason, detail, _) =
        s.wait(json!({"match": ["hung=ERROR"], "steady_ms": 1000, "timeout_ms": 1500}));
    assert_eq!(reason, "bound", "{detail}");
    assert!(
        detail.contains("hung has not ended its first run"),
        "{detail}"
    );
    let (_, detail, _) = s.wait(json!({"match": ["*=ERROR"], "timeout_ms": 20_000}));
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
    s.add("migrate", "exit 5");
    s.add("build", "sleep 0.3; echo built; exit 0");
    let built =
        json!({"match": ["build=exited 0"], "ignore": ["migrate=exited 5"], "timeout_ms": 5000});
    let (reason, detail, _) = s.wait(built);
    assert_eq!(reason, "done", "{detail}");
    assert!(detail.starts_with("build matched"), "{detail}");
    // The status told is that of the run that matched, not of a later one.
    let dir = tempfile::tempdir().unwrap();
    let script = "test -e $0 && exit 0; touch $0; exit 9"
        .replace("$0", &dir.path().join("f").display().to_string());
    s.add_with("log", &script, json!({"restart": true}));
    eventually("two runs", || {
        s.run("read", json!({"source": ["log"], "match": "exited 0"}))
            .facts["matching"]
            == 1
    });
    let reply = s.run(
        "wait",
        json!({"match": ["log=exited 9"], "ignore": ["migrate=exited"], "timeout_ms": 5000}),
    );
    assert_eq!(reply.facts["exit"], 9, "{reply:?}");
}

#[test]
fn many_are_waited_for_by_ignoring_that_each_ends_well() {
    let mut s = open(json!({}));
    let all = json!({"ignore": ["*=exited 0"], "timeout_ms": 5000});
    s.add("a", "sleep 0.1");
    s.add("b", "sleep 0.3");
    assert_eq!(s.wait(all.clone()).0, "ended");
    s.add("a", "exec sleep 50");
    s.add("b", "sleep 0.1; exit 1");
    assert!(s.wait(all).1.starts_with("b exited 1"));
}

#[test]
fn what_went_wrong_in_a_later_run_is_told_and_not_what_did_before() {
    let mut s = open(json!({}));
    for line in [2, 4, 6] {
        s.add(
            "tsc",
            &format!("echo 'a.ts({line},14): error TS2322'; exit 1"),
        );
        let (_, _, view) = s.wait(json!({"timeout_ms": 5000}));
        assert_eq!(view.matches("error").count(), 1, "{view}");
        assert!(view.contains(&format!("a.ts({line},14)")), "{view}");
    }
    s.add("tsc", "exit 0");
    let (_, _, view) = s.wait(json!({"timeout_ms": 5000}));
    assert!(!view.contains("error"), "{view}");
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
    let (_, _, view) = s.wait(end(2));
    assert!(view.contains("  3000x #") && view.contains("GET"), "{view}");
    assert!(
        view.contains("pool gone") && !view.contains("pool low"),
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
fn a_source_of_many_kinds_blinds_no_wait_for_what_is_new() {
    let mut s = open(json!({}));
    s.add(
        "loud",
        "seq 1500 | tr 0-9 g-p; sleep 4; echo PANIC; exec sleep 50",
    );
    s.add(
        "db",
        "echo up; sleep 2; echo FATAL disk gone; exec sleep 50",
    );
    eventually("the kinds", || {
        s.run("read", json!({"source": ["loud"]})).facts["matching"] == 1500
    });
    s.until("^up");
    let (_, detail, _) = s.wait(json!({"new": true, "from_now": true, "steady_ms": 5000}));
    assert!(
        detail.starts_with("db printed a new kind of line"),
        "{detail}"
    );
    let (_, _, view) = s.wait(json!({"new": true, "steady_ms": 5000}));
    assert!(view.contains("loud: PANIC"), "{view}");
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
fn lines_that_are_ignored_are_only_counted() {
    let mut s = open(json!({}));
    s.add("noisy", "seq -f 'beat %g' 1 30; exec sleep 50");
    s.until("beat 30");
    s.add("api", "echo odd; exec sleep 50");
    let (_, _, view) = s.wait(json!({"new": true, "ignore": ["noisy=."], "timeout_ms": 5000}));
    assert!(view.contains("  30 lines ignored\n"), "{view}");
    assert!(
        view.contains("api: odd") && !view.contains("beat"),
        "{view}"
    );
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
fn a_failure_no_wait_told_is_told_when_its_source_goes() {
    let dir = tempfile::tempdir().unwrap();
    let up = dir.path().join("up");
    std::fs::write(&up, "").unwrap();
    let mut s = open(json!({}));
    let script = format!("test -e {}", up.display());
    s.add_with("health", &script, json!({"every_ms": 100}));
    s.until("exited 0");
    std::fs::remove_file(&up).unwrap();
    s.until("exited 1");
    // It has ended, though what it left is given time to.
    s.add("api", "(trap '' TERM; sleep 9; sleep 9) & exit 3");
    s.until("exited 3");
    for (name, exit) in [("health", "health exited 1 at"), ("api", "api exited 3 at")] {
        let again = json!({"name": name, "argv": ["sleep", "50"]});
        let detail = s.run("add", again).stopped.detail;
        assert!(detail.contains(exit), "{detail}");
    }
}

#[test]
fn a_failure_that_is_ignored_hides_no_other() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    std::fs::write(&state, "0").unwrap();
    let mut s = open(json!({}));
    let script = format!("exit $(cat {})", state.display());
    s.add_with("health", &script, json!({"every_ms": 100}));
    for exit in ["0", "22", "0", "7"] {
        // In place at once, as a run may read it.
        let next = dir.path().join("next");
        std::fs::write(&next, exit).unwrap();
        std::fs::rename(&next, &state).unwrap();
        std::thread::sleep(Duration::from_millis(300));
    }
    let ignore = |exit: &str| json!({"ignore": [format!("health={exit}")], "timeout_ms": 200});
    assert_eq!(s.wait(ignore("exited 7|exited 22")).0, "bound");
    let (reason, detail, _) = s.wait(ignore("exited 7"));
    assert_eq!(reason, "changed", "{detail}");
    assert!(detail.contains("exited 22 at"), "{detail}");
}

#[test]
fn what_a_failure_printed_is_told_with_it_and_is_not_new_after() {
    let mut s = open(json!({}));
    s.add("web", "exec sleep 50");
    s.add("job", "echo no route to host; exit 1");
    s.until("exited 1");
    let (_, detail, _) = s.wait(json!({"match": ["web=ready"], "timeout_ms": 5000}));
    assert!(detail.starts_with("job exited 1"), "{detail}");
    let (reason, detail, _) = s.wait(json!({"new": true, "timeout_ms": 100}));
    assert_eq!(reason, "bound", "{detail}");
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
        s.run(
            "read",
            json!({"source": ["quiet", "loud"], "match": "keep"})
        )
        .view
        .contains("keep me")
    );
}

#[test]
fn a_line_that_does_not_end_is_looked_at_though_more_of_it_comes() {
    let mut s = open(json!({}));
    s.add("install", "printf 'Continue? '; exec sleep 50");
    s.add(
        "api",
        "printf 'ERROR disk gone '; while :; do printf .; sleep 0.1; done",
    );
    for pattern in ["install=Continue", "api=ERROR"] {
        let (reason, detail, _) = s.wait(json!({"match": [pattern], "timeout_ms": 5000}));
        assert_eq!(reason, "done", "{detail}");
    }
}

#[test]
fn a_long_line_is_cut_around_what_matched() {
    let mut s = open(json!({}));
    s.add(
        "api",
        "echo $(printf '%09000d' 0) ERROR here $(printf '%09000d' 0); exec sleep 50",
    );
    let (_, _, view) = s.wait(json!({"match": ["api=ERROR"], "timeout_ms": 5000}));
    assert!(
        view.contains(" bytes)… 0") && view.contains("0 ERROR here 0") && view.contains("0 …("),
        "{view}"
    );
    assert!(view.len() < 3000, "{} bytes", view.len());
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
        view.contains(" log exited 3\n") && view.contains("connected"),
        "{view}"
    );
}

#[test]
fn adding_a_name_again_replaces_its_command_and_no_wait_goes_back() {
    let mut s = open(json!({}));
    let old = nap(3);
    s.add("api", &format!("echo ERROR old; exec sleep {old}"));
    s.until("old");
    // A mistake ends nothing.
    let typo = s.run("add", json!({"name": "api", "argv": ["no-such-program"]}));
    assert!(
        typo.stopped
            .detail
            .ends_with("nothing was started or ended"),
        "{typo:?}"
    );
    assert!(runs(&old));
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
    assert!(!runs(&old));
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
fn from_now_tells_what_was_before_apart_and_how_any_probe_turned() {
    let dir = tempfile::tempdir().unwrap();
    let up = dir.path().join("up");
    std::fs::write(&up, "").unwrap();
    let mut s = open(json!({}));
    s.add_with(
        "health",
        &format!("test -e {}", up.display()),
        json!({"every_ms": 100}),
    );
    s.until("exited 0");
    std::fs::remove_file(&up).unwrap();
    s.until("exited 1");
    let slower =
        "seq -f 'took %g us' 1 30; echo old; sleep 1; seq -f 'took %g us' 901 930; echo end";
    s.add("api", slower);
    s.until("old");
    let end = json!({"match": ["api=end"], "from_now": true, "timeout_ms": 5000});
    let (_, detail, view) = s.wait(end);
    assert!(detail.starts_with("api matched"), "{detail}");
    assert!(view.contains("  health exited 1 at"), "{view}");
    assert!(
        view.contains("    30x ") && view.contains("took 30 us"),
        "{view}"
    );
    assert!(
        view.contains("\n  30x ") && view.contains("took 930 us"),
        "{view}"
    );
}

#[test]
fn a_dropped_source_leaves_nothing_running() {
    let mut s = open(json!({}));
    let (left, own) = (nap(1), nap(2));
    // Neither the command nor what it left in the background minds a SIGTERM.
    let script = format!("trap '' TERM; sleep {left} & echo up; while :; do sleep {own}; done");
    s.add("stubborn", &script);
    s.wait(json!({"match": ["*=up"], "timeout_ms": 5000}));
    assert!(runs(&left));
    let reply = s.run("drop", json!({"names": ["stubborn"]}));
    assert_eq!(reply.code, 0, "{reply:?}");
    assert!(
        reply.stopped.detail.contains("so killed: stubborn"),
        "{reply:?}"
    );
    assert!(!runs(&left) && !runs(&own));
    assert_eq!(s.run("sources", json!({})).stopped.detail, "0 sources");
}

#[test]
fn a_process_of_any_name_ends_with_its_source() {
    let dir = tempfile::tempdir().unwrap();
    // The kernel cuts this name within a character. It starts nothing else, and waits for good.
    let script = dir.path().join("überprüfer-für-logs");
    std::fs::write(&script, "#!/bin/sh\nread x < \"$1\"\n").unwrap();
    std::fs::set_permissions(&script, Permissions::from_mode(0o755)).unwrap();
    let fifo = dir.path().join("fifo").display().to_string();
    let mut s = open(json!({}));
    // In a process group of its own, so that only a look at every process finds it.
    let job = format!(
        "mkfifo {fifo}; set -m; {} {fifo} & exec sleep 50",
        script.display()
    );
    s.run("add", json!({"name": "a", "argv": ["bash", "-c", job]}));
    eventually("the job", || runs(&fifo));
    s.run("drop", json!({"names": ["a"]}));
    assert!(!runs(&fifo));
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

/// Starts a wait of a minute as another process, and leaves it time to begin.
fn waiting(dir: &Path, args: &[&str]) -> Child {
    let args = [&["--json", "wait"], args].concat();
    let waiting = binary(dir, &args).stdout(Stdio::piped()).spawn().unwrap();
    std::thread::sleep(Duration::from_millis(300));
    waiting
}

fn output(command: &mut Command) -> String {
    String::from_utf8(command.output().unwrap().stdout).unwrap()
}

#[test]
fn a_stop_during_a_wait_ends_both_and_leaves_a_source_its_time() {
    let dir = tempfile::tempdir().unwrap();
    let bye = dir.path().join("bye");
    let script = format!(
        "trap 'echo > {}; exit' TERM\necho up\nwhile :; do sleep 0.1; done",
        bye.display()
    );
    let add = binary(dir.path(), &["add", "--name", "a", "sh", "-c", &script]).output();
    assert!(add.unwrap().status.success());
    let waiting = waiting(dir.path(), &["--match", "a=never"]);
    let stop = output(&mut binary(dir.path(), &["stop"]));
    assert!(stop.contains("ended 1 sources"), "{stop}");
    assert!(bye.exists());
    // Its caller is still there, and is told what it passed.
    let waited = waiting.wait_with_output().unwrap();
    let waited = String::from_utf8(waited.stdout).unwrap();
    assert!(
        waited.contains("cut short") && waited.contains("a: up"),
        "{waited}"
    );
}

#[test]
fn a_wait_whose_caller_has_gone_ends_and_has_told_nothing() {
    let dir = tempfile::tempdir().unwrap();
    for (name, script) in [("api", "echo odd; exec sleep 50"), ("job", "exit 0")] {
        let add = binary(dir.path(), &["add", "--name", name, "sh", "-c", script]).output();
        assert!(add.unwrap().status.success());
    }
    let mut waiting = waiting(dir.path(), &["--match", "api=never"]);
    waiting.kill().unwrap();
    waiting.wait().unwrap();
    let began = Instant::now();
    let next = output(&mut binary(dir.path(), &["--json", "wait", "--new"]));
    assert!(began.elapsed() < Duration::from_secs(20));
    assert!(next.contains("api printed a new kind of line"), "{next}");
    assert!(next.contains("job exited 0 at"), "{next}");
    output(&mut binary(dir.path(), &["stop"]));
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
fn what_could_not_be_as_meant_is_refused() {
    let policy = json!({"allow": ["kubectl logs * -n prod"]});
    let policy = Watch::policy_spec()
        .check(policy.as_object().unwrap().clone())
        .unwrap();
    assert!(Watch::open(Path::new("/"), &policy).is_err());
    let mut s = open(json!({}));
    s.add("api", "exec sleep 50");
    for wait in [
        json!({"match": ["apl=ERROR"]}),
        json!({"steady_ms": 2000, "timeout_ms": 1000}),
    ] {
        assert_eq!(s.wait(wait).0, "refused");
    }
}

#[test]
fn a_read_goes_forward_from_a_number_and_says_where_the_rest_is() {
    let mut s = open(json!({}));
    s.add("a", "seq 1 100");
    s.wait(json!({}));
    let newest = s.run("read", json!({"match": "0$", "limit": 2}));
    assert_eq!(newest.stopped.detail, "the newest 2 of 11");
    assert!(
        newest.view.contains("a: 100\n") && newest.view.ends_with(" a exited 0\n"),
        "{newest:?}"
    );
    let forward = s.run("read", json!({"from": 10, "limit": 3}));
    assert_eq!(forward.stopped.detail, "3 of 92; the next is #13");
    assert!(forward.view.starts_with("#10 "), "{forward:?}");
}
