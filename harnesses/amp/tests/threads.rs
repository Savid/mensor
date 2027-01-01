//! The harness against a fake Amp: what it starts, sends and reads, what it refuses, and what it keeps across a
//! restart.

mod fake;

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use amp_harness::Amp;
use fake::{Fake, Trouble};
use harness_kit::{Harness, Reason, Reply};
use serde_json::{Map, Value, json};
use tempfile::TempDir;

const KEY: &str = "sgamp_user_SECRET0123456789";

/// A session's directory, in /tmp, not TMPDIR, so that its socket's path fits.
fn session_dir() -> TempDir {
    tempfile::tempdir_in("/tmp").unwrap()
}

fn object(value: Value) -> Map<String, Value> {
    let Value::Object(map) = value else {
        panic!("{value} is not an object")
    };
    map
}

fn open(dir: &Path, fake: &Fake, policy: Value) -> Amp {
    let mut policy = object(policy);
    policy.insert("api".into(), json!(fake.url));
    let policy = Amp::policy_spec().check(policy).unwrap();
    Amp::connect(dir, &policy, Some(KEY.to_owned()))
        .unwrap()
        .with_quiet(Duration::from_millis(300))
}

fn policy() -> Value {
    json!({"sandbox": "isolated"})
}

fn run(amp: &mut Amp, command: &str, input: Value) -> Value {
    let spec = Amp::commands()
        .into_iter()
        .find(|s| s.name == command)
        .unwrap();
    let args = spec.check(object(input)).unwrap();
    let reply: Reply = amp.handle(command, &args);
    serde_json::to_value(&reply).unwrap()
}

fn start(amp: &mut Amp, key: &str) -> Value {
    run(
        amp,
        "thread_start",
        json!({"prompt": "fix the build", "project": "acme/web", "key": key}),
    )
}

fn started(amp: &mut Amp, key: &str) -> String {
    let reply = start(amp, key);
    assert_eq!(reason(&reply), "done", "{reply}");
    reply["facts"]["thread"].as_str().unwrap().to_owned()
}

/// A fake Amp, and a session that has started one thread there.
fn begun() -> (Fake, TempDir, Amp, String) {
    let (fake, dir) = (Fake::start(), session_dir());
    let mut amp = open(dir.path(), &fake, policy());
    let thread = started(&mut amp, "a");
    (fake, dir, amp, thread)
}

fn reason(reply: &Value) -> &str {
    reply["stopped"]["reason"].as_str().unwrap()
}

fn view(reply: &Value) -> &str {
    reply["view"].as_str().unwrap()
}

fn send(amp: &mut Amp, thread: &str, text: &str) -> Value {
    run(amp, "thread_send", json!({"thread": thread, "text": text}))
}

#[test]
fn the_binary_keeps_the_contract_and_shares_its_account() {
    let bin = Path::new(env!("CARGO_BIN_EXE_amp-harness"));
    let report = harness_kit::conformance::check(bin);
    assert!(report.passed(), "{:#?}", report.failures());
    let out = std::process::Command::new(bin)
        .arg("schema")
        .output()
        .unwrap();
    let schema: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(schema["sessions"], "shared");
}

#[test]
fn a_key_never_starts_a_second_thread_not_again_not_after_a_restart_not_with_the_ledger_lost() {
    let fake = Fake::start();
    let dir = session_dir();
    let empty = || json!({});
    let mut amp = open(dir.path(), &fake, empty());
    let thread = started(&mut amp, "build-fix");
    assert_eq!(reason(&send(&mut amp, &thread, "more")), "done");

    // A new daemon on the same session: the ledger gives the thread back without asking Amp.
    let mut amp = open(dir.path(), &fake, empty());
    let asked = fake.state().requests.len();
    let again = start(&mut amp, "build-fix");
    assert_eq!(again["facts"]["thread"], thread.as_str());
    assert!(view(&again).contains("nothing was sent"), "{again}");
    assert_eq!(fake.state().requests.len(), asked);

    // The ledger lost: the thread is found by its key's label, at the API's host, with its follow-ups.
    std::fs::remove_file(dir.path().join("ledger.json")).unwrap();
    let mut amp = open(dir.path(), &fake, empty());
    let again = start(&mut amp, "build-fix");
    assert_eq!(again["facts"]["thread"], thread.as_str(), "{again}");
    assert!(view(&again).contains("nothing was sent"), "{again}");
    assert_eq!(
        again["facts"]["url"],
        format!("{}/threads/{thread}", fake.origin())
    );
    assert_eq!(fake.creates(), 1);
    assert_eq!(reason(&send(&mut amp, &thread, "more")), "done");
    assert_eq!(
        fake.messages(&thread).len(),
        3,
        "the same text later is a new message"
    );

    // The key in another project is another thread, with the first in the ledger and with it lost.
    let other = json!({"prompt": "p", "project": "acme/app", "key": "build-fix"});
    for _ in 0..2 {
        let reply = run(&mut amp, "thread_start", other.clone());
        assert_eq!(reply["facts"]["thread"], "T-fake2", "{reply}");
        std::fs::remove_file(dir.path().join("ledger.json")).unwrap();
        amp = open(dir.path(), &fake, empty());
    }
    assert_eq!(fake.creates(), 2);
}

#[test]
fn a_create_whose_answer_was_lost_is_found_by_its_label_not_made_twice() {
    let fake = Fake::start();
    let dir = session_dir();
    let mut amp = open(dir.path(), &fake, policy());
    fake.fail("POST /threads", Trouble::Lost);
    let reply = start(&mut amp, "l");
    assert_eq!(reason(&reply), "done", "{reply}");
    assert!(view(&reply).contains("found by its label"), "{reply}");
    assert_eq!(
        reply["facts"]["thread"],
        fake.state().threads[0].id.as_str()
    );
    assert_eq!(fake.creates(), 1);
}

#[test]
fn a_start_with_no_answer_holds_its_key_and_its_place_until_its_thread_appears() {
    let fake = Fake::start();
    let dir = session_dir();
    let two = || json!({"max_threads": 2, "max_concurrent": 1});
    let unlisted = || fake.fail("GET /user/threads", Trouble::Page(json!({"threads": []})));
    let mut amp = open(dir.path(), &fake, two());
    let settled = started(&mut amp, "s");
    fake.answer(&settled, "done");
    run(&mut amp, "thread_wait", json!({}));
    // Its key, those that work, and its key again are looked for.
    unlisted();
    unlisted();
    fake.fail("POST /threads", Trouble::Lost);
    unlisted();
    let reply = start(&mut amp, "u");
    assert_eq!(reason(&reply), "error", "{reply}");
    let detail = reply["stopped"]["detail"].as_str().unwrap();
    assert!(detail.contains("may have started"), "{detail}");

    // Not listed yet: its key starts no second thread, after a restart too, and its places are taken.
    for policy in [
        two(),
        json!({"max_threads": 2}),
        json!({"max_concurrent": 1}),
    ] {
        let mut amp = open(dir.path(), &fake, policy);
        for key in ["u", "v"] {
            unlisted();
            assert_eq!(reason(&start(&mut amp, key)), "refused", "{key}");
        }
    }
    let mut amp = open(dir.path(), &fake, two());
    assert_eq!(reason(&send(&mut amp, &settled, "more")), "refused");
    let reply = start(&mut amp, "u");
    assert_eq!(reply["facts"]["thread"], "T-fake2", "{reply}");
    assert_eq!(fake.creates(), 2);

    // A proxy's 408 does not say that nothing was started.
    fake.fail("POST /threads", Trouble::Status(408, "no".into()));
    assert_eq!(
        reason(&start(&mut open(dir.path(), &fake, json!({})), "t")),
        "error"
    );
    assert_eq!(
        reason(&start(&mut open(dir.path(), &fake, json!({})), "t")),
        "refused"
    );

    // An answer that says nothing was started frees the key at once.
    let dir = session_dir();
    let mut amp = open(dir.path(), &fake, json!({}));
    for (status, key) in [(400, "w"), (503, "x")] {
        fake.fail("POST /threads", Trouble::Status(status, "no".into()));
        assert_eq!(reason(&start(&mut amp, key)), "error");
        assert_eq!(reason(&start(&mut amp, key)), "done");
    }
}

#[test]
fn a_key_finds_its_own_thread_and_not_one_below_it_that_inherited_its_label() {
    let fake = Fake::start();
    let mut sessions = 0;
    // Each is another session, which has no ledger of the thread.
    let mut found = || {
        sessions += 1;
        let dir = session_dir();
        let reply = start(&mut open(dir.path(), &fake, policy()), "p");
        reply["facts"]["thread"].as_str().unwrap().to_owned()
    };
    let root = found();
    {
        let mut state = fake.state();
        let labels = state.threads[0].labels.clone();
        // It is in a Space, which is its parent and has none of its labels.
        state.threads[0].body["parentThreadID"] = json!("T-space");
        state.threads.insert(0, child("T-above", "T-space"));
        state.threads.extend([
            fake::Thread {
                labels: labels.clone(),
                ..child(&root, "T-child")
            },
            fake::Thread {
                labels,
                ..child("T-child", "T-grand")
            },
        ]);
    }
    assert_eq!(found(), root);
    assert_eq!(fake.creates(), 1);

    // Archived, it is left out, though what it started runs on: the key starts another, and finds that.
    let archive = |id: &str| {
        let mut state = fake.state();
        let thread = state.threads.iter_mut().find(|t| t.id == id).unwrap();
        thread.archived = true;
    };
    archive(&root);
    let next = found();
    assert_ne!(next, root);
    let mut state = fake.state();
    let newest = state.threads.pop().unwrap();
    state.threads.insert(0, newest);
    drop(state);
    assert_eq!(found(), next);
    assert_eq!(fake.creates(), 2);
}

#[test]
fn a_key_is_not_looked_for_among_threads_without_their_labels() {
    let fake = Fake::start();
    let dir = session_dir();
    let mut amp = open(dir.path(), &fake, policy());
    let threads = json!({"threads": [{"id": "T-x", "creatorUserID": "U-1"}]});
    fake.fail("GET /user/threads", Trouble::Page(threads));
    let reply = start(&mut amp, "n");
    assert_eq!(reason(&reply), "error", "{reply}");
    let detail = reply["stopped"]["detail"].as_str().unwrap();
    assert!(detail.contains("threads.contents:read"), "{detail}");
    assert_eq!(fake.creates(), 0);
}

#[test]
fn a_thread_starts_private_labelled_and_prefaced_by_the_policy_in_its_project_size_and_sandbox() {
    let fake = Fake::start();
    let dir = session_dir();
    let mut prefaced = object(policy());
    prefaced.insert("preamble".into(), json!("Do not push.\n\n"));
    prefaced.insert("labels".into(), json!(["harness"]));
    let mut amp = open(dir.path(), &fake, Value::Object(prefaced));
    let reply = start(&mut amp, "k1");
    assert_eq!(reason(&reply), "done", "{reply}");
    let facts = &reply["facts"];
    assert_eq!(
        (&facts["project"], &facts["model"]),
        (&json!("acme/web"), &json!("m"))
    );
    assert_eq!(facts["state"]["source"], "seen", "{facts}");
    let body = fake.state().threads[0].body.clone();
    assert_eq!(body["project"], "acme/web");
    assert_eq!(body["visibility"], "private");
    assert!(
        body.get("orbSize").is_none(),
        "the project's size unless asked"
    );
    assert_eq!(body["orbSandbox"], "isolated");
    assert!(body.get("model").is_none(), "no model unless asked");
    assert_eq!(body["message"], "Do not push.\n\nfix the build");
    let labels = body["labels"].as_array().unwrap();
    assert_eq!(labels.len(), 2);
    assert_eq!(labels[0], "harness");
    assert!(labels[1].as_str().unwrap().starts_with("mk-"));

    // Without a preamble or labels in the policy, the prompt alone and the key's label alone.
    let other = session_dir();
    let mut plain = open(other.path(), &fake, policy());
    let reply = run(
        &mut plain,
        "thread_start",
        json!({"prompt": "p", "project": "acme/web", "key": "k2", "size": "a1.medium"}),
    );
    assert_eq!(reason(&reply), "done");
    let body = fake.state().threads[1].body.clone();
    assert_eq!(body["orbSize"], "a1.medium");
    assert_eq!(body["message"], "p");
    assert_eq!(body["labels"].as_array().unwrap().len(), 1);
}

/// What Amp is asked for when a start gives `field`, and when it does not.
fn asked_with(field: &str, value: &str) -> (Value, Value) {
    let (fake, _dir, mut amp, _) = begun();
    let mut input = json!({"prompt": "p", "project": "acme/web", "key": "k"});
    input[field] = json!(value);
    let reply = run(&mut amp, "thread_start", input);
    assert_eq!(reason(&reply), "done", "{reply}");
    let state = fake.state();
    (state.threads[1].body.clone(), state.threads[0].body.clone())
}

#[test]
fn a_thread_runs_on_the_orb_provider_asked_for() {
    let (given, without) = asked_with("provider", "my-machines");
    assert_eq!(given["orbProvider"], "my-machines");
    assert!(without.get("orbProvider").is_none(), "Amp's default");
}

#[test]
fn a_model_reasons_at_the_effort_asked_for() {
    let (given, without) = asked_with("effort", "xhigh");
    assert_eq!(given["reasoningEffort"], "xhigh");
    assert!(without.get("reasoningEffort").is_none(), "Amp's default");
}

#[test]
fn threads_past_the_policys_counts_are_refused() {
    let fake = Fake::start();
    let dir = session_dir();
    let policy = json!({"max_concurrent": 1, "max_threads": 2});
    let mut amp = open(dir.path(), &fake, policy);
    let one = started(&mut amp, "one");
    assert_eq!(
        reason(&start(&mut amp, "two")),
        "refused",
        "one is still working"
    );
    fake.answer(&one, "done");
    assert_eq!(reason(&run(&mut amp, "thread_wait", json!({}))), "done");
    let two = started(&mut amp, "two");
    // A follow-up would make one work again, past the most at once.
    assert_eq!(reason(&send(&mut amp, &one, "and then")), "refused");
    fake.answer(&two, "done");
    run(&mut amp, "thread_wait", json!({}));
    assert_eq!(reason(&send(&mut amp, &one, "and then")), "done");
    assert_eq!(
        reason(&start(&mut amp, "three")),
        "refused",
        "two today is the most"
    );
    assert_eq!(fake.creates(), 2);
}

#[test]
fn a_gone_thread_is_reported_once_and_counts_against_no_cap() {
    let fake = Fake::start();
    let dir = session_dir();
    let mut amp = open(
        dir.path(),
        &fake,
        json!({"max_concurrent": 1, "max_threads": 1}),
    );
    let t = started(&mut amp, "g");
    fake.state().threads.retain(|thread| thread.id != t);
    let reply = run(&mut amp, "thread_wait", json!({}));
    assert_eq!(reason(&reply), "changed", "{reply}");
    assert!(
        view(&reply).contains(&format!("{t} (g) is gone")),
        "{reply}"
    );
    assert_eq!(reply["facts"]["threads"][0]["settled"], true);
    assert_eq!(
        reason(&run(&mut amp, "thread_wait", json!({"timeout_ms": 1000}))),
        "refused",
        "nothing left to wait for"
    );
    // Neither the day's count nor the concurrent one holds it.
    started(&mut amp, "h");
    // A read or a halt of it says it is gone, as does one too long to read.
    let reply = run(&mut amp, "thread_read", json!({"thread": t}));
    assert_eq!(reason(&reply), "changed", "{reply}");
}

#[test]
fn a_403_leaves_a_running_thread_and_its_slot_as_they_were() {
    let fake = Fake::start();
    let dir = session_dir();
    let mut amp = open(dir.path(), &fake, json!({"max_concurrent": 1}));
    let t = started(&mut amp, "a");
    fake.report(&t, "working", &fake::now());
    let forbid = |route| fake.fail(route, Trouble::Status(403, "missing scope".into()));
    forbid("POST /messages");
    assert_eq!(reason(&send(&mut amp, &t, "more")), "error");
    forbid("GET /metadata");
    let reply = run(&mut amp, "thread_wait", json!({"timeout_ms": 1000}));
    assert_eq!(reason(&reply), "error", "{reply}");
    let detail = reply["stopped"]["detail"].as_str().unwrap();
    assert!(
        detail.contains(&t) && detail.contains("missing scope"),
        "{detail}"
    );
    assert_eq!(reason(&start(&mut amp, "b")), "refused");
}

#[test]
fn a_thread_archived_at_work_settles_and_frees_its_slot() {
    let fake = Fake::start();
    let dir = session_dir();
    let mut amp = open(dir.path(), &fake, json!({"max_concurrent": 1}));
    let t = started(&mut amp, "a");
    fake.progress(&t);
    fake.report(&t, "working", &fake::now());
    fake.state().threads[0].archived = true;
    let reply = run(&mut amp, "thread_wait", json!({"timeout_ms": 1000}));
    assert_eq!(reason(&reply), "changed", "{reply}");
    let fact = &reply["facts"]["threads"][0];
    assert_eq!(
        (&fact["state"]["value"], &fact["settled"]),
        (&json!("archived"), &json!(true))
    );
    let b = started(&mut amp, "b");
    // Archived after its answer, it has its answer, though Amp still reports it working.
    fake.answer(&b, "all done");
    fake.report(&b, "working", "2026-01-01T00:00:00Z");
    fake.state().threads[1].archived = true;
    let reply = run(&mut amp, "thread_wait", json!({"timeout_ms": 1000}));
    assert_eq!(reason(&reply), "done", "{reply}");
    // A queued follow-up it never took is not that answer's, and nothing failed.
    let c = started(&mut amp, "c");
    send(&mut amp, &c, "then this");
    fake.state().threads[2].messages.pop();
    fake.answer(&c, "first part");
    fake.report(&c, "working", &fake::now());
    fake.state().threads[2].archived = true;
    for command in ["thread_wait", "thread_read"] {
        let input = if command == "thread_read" {
            json!({"thread": c})
        } else {
            json!({"timeout_ms": 1000})
        };
        let reply = run(&mut amp, command, input);
        let detail = reply["stopped"]["detail"].as_str().unwrap();
        assert!(detail.contains("archived"), "{command}: {reply}");
    }
}

#[test]
fn a_turn_idle_for_a_minute_with_no_answer_settles_incomplete() {
    let (fake, dir, _, t) = begun();
    let ledger = dir.path().join("ledger.json");
    let mut kept: Value = serde_json::from_slice(&std::fs::read(&ledger).unwrap()).unwrap();
    kept["threads"][0]["sent"] = json!(1);
    std::fs::write(&ledger, kept.to_string()).unwrap();
    let mut amp = open(dir.path(), &fake, policy());
    let wait = |amp: &mut Amp| run(amp, "thread_wait", json!({"timeout_ms": 1000}));
    fake.report(&t, "idle", &fake::now());
    assert_eq!(reason(&wait(&mut amp)), "bound");
    fake.report(&t, "idle", "2026-01-01T00:00:00Z");
    let reply = wait(&mut amp);
    assert_eq!(reason(&reply), "changed", "{reply}");
    assert_eq!(reply["facts"]["threads"][0]["state"]["value"], "incomplete");
}

#[test]
fn a_thread_too_long_to_read_is_gone_not_asked_again() {
    // Amp gives the length first: `curl --max-filesize` refuses it at once, exiting 63.
    let (fake, _dir, mut amp, t) = begun();
    fake.fail("GET /metadata", Trouble::Big);
    let reply = run(&mut amp, "thread_read", json!({"thread": t}));
    assert_eq!(reason(&reply), "changed", "{reply}");
    assert!(
        reply["stopped"]["detail"]
            .as_str()
            .unwrap()
            .contains("more than 8388608 bytes"),
        "{reply}"
    );
}

#[test]
fn a_wait_ends_when_the_first_thread_settles_with_its_answer_after_every_status() {
    let (fake, _dir, mut amp, a) = begun();
    let b = started(&mut amp, "b");
    fake.report(&a, "working", &fake::now());
    fake.answer(&b, "Fixed it in build.rs.");
    let reply = run(&mut amp, "thread_wait", json!({"timeout_ms": 1000}));
    assert_eq!(reason(&reply), "done", "{reply}");
    let text = view(&reply);
    let still = text.find(&format!("{a} (a) is still working")).unwrap();
    let words = text.find("Fixed it in build.rs.").unwrap();
    assert!(still < words, "{text}");
    let threads = reply["facts"]["threads"].as_array().unwrap();
    assert_eq!(threads.iter().filter(|t| t["settled"] == true).count(), 1);
    assert!(threads.iter().all(|t| t["state"]["source"] == "seen"));

    // A settled thread named again is skipped: nothing settles, and the wait ends at its bound.
    let started_at = Instant::now();
    let reply = run(
        &mut amp,
        "thread_wait",
        json!({"threads": [b, a], "timeout_ms": 1000}),
    );
    assert_eq!(reason(&reply), "bound", "{reply}");
    assert!(started_at.elapsed() >= Duration::from_secs(1));
    let named = run(&mut amp, "thread_wait", json!({"threads": [b]}));
    assert_eq!(reason(&named), "refused", "{named}");
    let listed = run(&mut amp, "threads", json!({}));
    assert_eq!(
        listed["facts"]["threads"][0]["state"]["source"],
        "remembered"
    );
}

#[test]
fn a_wait_and_a_read_hold_their_time_against_a_slow_amp() {
    let (fake, _dir, mut amp, thread) = begun();
    fake.state().delay = Some(("GET /metadata", Duration::from_secs(5)));
    for (command, input) in [
        ("thread_wait", json!({"timeout_ms": 1500})),
        ("thread_read", json!({"thread": thread, "timeout_ms": 1500})),
    ] {
        let began = Instant::now();
        let reply = run(&mut amp, command, input);
        assert_eq!(reason(&reply), "bound", "{command}: {reply}");
        assert!(
            began.elapsed() < Duration::from_millis(2500),
            "{command}: {:?}",
            began.elapsed()
        );
    }
}

#[test]
fn an_answer_that_a_waits_caller_did_not_stay_for_is_the_next_waits() {
    let fake = Fake::start();
    let dir = session_dir();
    let policy = json!({"api": fake.url, "sandbox": "isolated"}).to_string();
    let command = |args: &[&str]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_amp-harness"));
        command
            .env("AMP_API_KEY", KEY)
            .arg("--dir")
            .arg(dir.path().join("s"))
            .args(["--policy", &policy])
            .args(args)
            .stdout(Stdio::piped());
        command
    };
    let start = command(&["thread_start", "--project", "acme/web", "--key", "k", "go"]).output();
    assert!(start.unwrap().status.success());
    let thread = fake.state().threads[0].id.clone();
    fake.answer(&thread, "Fixed it.");
    // It goes while the harness asks for the state that settles the thread.
    fake.state().delay = Some(("GET /metadata", Duration::from_secs(1)));
    let mut wait = command(&["thread_wait"]).spawn().unwrap();
    std::thread::sleep(Duration::from_millis(500));
    wait.kill().unwrap();
    wait.wait().unwrap();
    let next = command(&["thread_wait"]).output().unwrap();
    let next = String::from_utf8(next.stdout).unwrap();
    assert!(next.contains("Fixed it."), "{next}");
    assert!(command(&["stop"]).status().unwrap().success());
}

#[test]
fn a_state_reported_before_a_follow_up_does_not_answer_it() {
    let (fake, _dir, mut amp, t) = begun();
    fake.answer(&t, "first answer");
    assert_eq!(reason(&run(&mut amp, "thread_wait", json!({}))), "done");
    assert_eq!(reason(&send(&mut amp, &t, "now add a test")), "done");
    // Its first answer is not an answer to the follow-up.
    let read = run(&mut amp, "thread_read", json!({"thread": t}));
    assert!(view(&read).ends_with("no answer yet"), "{read}");
    // Still idle from before, its first answer the last message: not an answer to the follow-up.
    let reply = run(&mut amp, "thread_wait", json!({"timeout_ms": 1000}));
    assert_eq!(reason(&reply), "bound", "{reply}");
    // A later external prompt has no answer yet. Do not attribute earlier progress to it.
    fake.progress(&t);
    let reply = run(&mut amp, "thread_wait", json!({"timeout_ms": 1000}));
    assert_eq!(reason(&reply), "bound", "{reply}");
    let read = run(&mut amp, "thread_read", json!({"thread": t}));
    assert!(view(&read).contains("outside this session"), "{read}");
    assert!(!view(&read).contains("On it."), "{read}");
    // Waiting on a person, reported before the follow-up: no answer either.
    fake.report(&t, "awaiting_approval", "2020-01-01T00:00:00Z");
    assert_eq!(
        reason(&run(&mut amp, "thread_wait", json!({"timeout_ms": 1000}))),
        "bound"
    );
    // A new tool call after the external prompt now needs approval.
    fake.state().threads[0]
        .messages
        .push(json!({"role":"assistant",
        "content":[{"type":"tool_use", "name":"Edit"}]}));
    fake.report(&t, "awaiting_approval", &fake::now());
    let reply = run(&mut amp, "thread_wait", json!({}));
    assert_eq!(reason(&reply), "changed", "{reply}");
    let text = view(&reply);
    assert!(
        text.contains("awaiting_approval") && text.contains("approve at https://"),
        "{text}"
    );
    assert!(text.contains("[its last tool call] Edit"), "{text}");
    let reply = run(&mut amp, "thread_wait", json!({"timeout_ms": 1000}));
    assert_eq!(reason(&reply), "bound", "{reply}");
    fake.answer(&t, "added the test");
    let reply = run(&mut amp, "thread_wait", json!({"threads": [t]}));
    assert_eq!(reason(&reply), "done", "{reply}");
    assert!(view(&reply).contains("added the test"), "{reply}");
}

#[test]
fn a_second_read_keeps_the_answer_the_first_gave() {
    let fake = Fake::start();
    let dir = session_dir();
    let mut amp = open(dir.path(), &fake, policy());
    fake.state().page = Some(2);
    let t = started(&mut amp, "r");
    fake.answer(&t, "first");
    run(&mut amp, "thread_wait", json!({}));
    send(&mut amp, &t, "go on");
    fake.progress(&t);
    fake.answer(&t, "the real answer");
    // The follow-up is on one page and the answer two pages on.
    let reply = run(&mut amp, "thread_wait", json!({}));
    assert!(view(&reply).contains("the real answer"), "{reply}");
    for _ in 0..2 {
        let pages = || {
            fake.state()
                .requests
                .iter()
                .filter(|r| r.path.ends_with("/messages"))
                .count()
        };
        let before = pages();
        let read = run(&mut amp, "thread_read", json!({"thread": t}));
        assert!(view(&read).contains("the real answer"), "{read}");
        assert_eq!(pages() - before, 3, "from the follow-up's page to the end");
    }
}

#[test]
fn a_follow_up_sent_again_is_one_message() {
    let (fake, dir, mut amp, t) = begun();
    // Taken, but the answer lost: the harness sends it again under the same id.
    fake.fail("POST /messages", Trouble::Lost);
    assert_eq!(reason(&send(&mut amp, &t, "more")), "done");
    // Failed three times: the call fails, and a restarted daemon sending the same text uses the same id.
    fake.fail("POST /messages", Trouble::Lost);
    for _ in 0..2 {
        fake.fail("POST /messages", Trouble::Status(503, "busy".into()));
    }
    assert_eq!(reason(&send(&mut amp, &t, "again")), "error");
    let mut amp = open(dir.path(), &fake, policy());
    assert_eq!(reason(&send(&mut amp, &t, "again")), "done");
    // The same text later is a new message.
    assert_eq!(reason(&send(&mut amp, &t, "more")), "done");
    let texts: Vec<Value> = fake
        .messages(&t)
        .iter()
        .skip(1)
        .map(|m| m["content"].clone())
        .collect();
    assert_eq!(texts, [json!("more"), json!("again"), json!("more")]);
}

#[test]
fn a_follow_up_that_may_have_arrived_is_never_called_refused() {
    for last in [429, 503] {
        let (fake, _dir, mut amp, thread) = begun();
        fake.fail("POST /messages", Trouble::Lost);
        for _ in 0..2 {
            fake.fail("POST /messages", Trouble::Status(last, "busy".into()));
        }
        let reply = send(&mut amp, &thread, "more");
        assert_eq!(reason(&reply), "error", "{reply}");
        let detail = reply["stopped"]["detail"].as_str().unwrap();
        assert!(detail.contains("may have arrived"), "{detail}");
    }
}

#[test]
fn a_follow_up_whose_ledger_was_not_saved_is_one_message_when_sent_again() {
    use std::os::unix::fs::PermissionsExt;
    let (fake, dir, mut amp, t) = begun();
    let mode = |mode| std::fs::Permissions::from_mode(mode);
    std::fs::set_permissions(dir.path(), mode(0o500)).unwrap();
    assert_eq!(reason(&send(&mut amp, &t, "more")), "error");
    std::fs::set_permissions(dir.path(), mode(0o700)).unwrap();
    assert_eq!(reason(&send(&mut amp, &t, "more")), "done");
    assert_eq!(fake.messages(&t).len(), 2);
}

#[test]
fn an_idle_cancelled_tool_ends_a_wait_without_an_assistant_reply() {
    let (fake, dir, mut amp, t) = begun();
    fake.state().threads[0].messages.extend([
        json!({"role":"assistant","content":[{"type":"tool_use","name":"shell_command"}]}),
        json!({"role":"user","content":[{"type":"tool_result","run":{"status":"cancelled","reason":"User canceled"}}],"createdAt":fake::now()}),
    ]);
    fake.report(&t, "working", &fake::now());
    assert_eq!(
        run(&mut amp, "thread_read", json!({"thread":t}))["facts"]["settled"],
        false
    );
    fake.report(&t, "idle", &fake::now());
    let reply = run(&mut amp, "thread_wait", json!({"timeout_ms":1000}));
    assert_eq!(reason(&reply), "changed", "{reply}");
    assert_eq!(
        reply["facts"]["threads"][0]["state"]["value"],
        "interrupted"
    );
    assert_eq!(reply["facts"]["threads"][0]["settled"], true);
    let mut amp = open(dir.path(), &fake, policy());
    assert_eq!(
        reason(&run(&mut amp, "thread_read", json!({"thread":t}))),
        "changed"
    );
    send(&mut amp, &t, "resume");
    fake.answer(&t, "resumed");
    // A note of Amp's own after it ends nothing and hides nothing.
    fake.state().threads[0]
        .messages
        .push(json!({"role": "info", "content": [], "createdAt": "2100-01-01T00:00:00Z"}));
    let reply = run(&mut amp, "thread_wait", json!({"timeout_ms":1000}));
    assert_eq!(reason(&reply), "done");
    assert!(view(&reply).contains("resumed"));
}

#[test]
fn only_a_newer_idle_report_can_end_a_partial_reply() {
    let (fake, _dir, mut amp, t) = begun();
    fake.state().threads[0]
        .messages
        .push(json!({"role":"assistant","createdAt":fake::now(),
      "content":[{"type":"text","text":"part","blockState":"streaming"}]}));
    fake.report(&t, "idle", "2020-01-01T00:00:00Z");
    assert_eq!(
        run(&mut amp, "thread_read", json!({"thread":t}))["facts"]["settled"],
        false
    );
    fake.report(&t, "idle", &fake::now());
    let reply = run(&mut amp, "thread_read", json!({"thread":t}));
    assert_eq!(reason(&reply), "changed");
    assert_eq!(reply["facts"]["state"]["value"], "incomplete");
    assert!(view(&reply).ends_with("part"));
    // Marked cancelled, its text is no answer though it is whole.
    for mark in [
        json!({"stopReason": "cancelled"}),
        json!({"state": {"type": "cancelled"}}),
    ] {
        let last = fake.state().threads[0].messages.pop().unwrap();
        let mut message = json!({"role": "assistant", "createdAt": last["createdAt"],
            "content": [{"type": "text", "text": "part"}]});
        for (name, value) in mark.as_object().unwrap() {
            message[name] = value.clone();
        }
        fake.state().threads[0].messages.push(message);
        let reply = run(&mut amp, "thread_read", json!({"thread":t}));
        assert_eq!(reason(&reply), "changed", "{mark}");
        assert_eq!(reply["facts"]["state"]["value"], "interrupted", "{mark}");
    }
}

#[test]
fn a_later_prompt_outside_the_session_supersedes_a_cancelled_turn() {
    let (fake, _dir, mut amp, t) = begun();
    fake.state().threads[0].messages.extend([
        json!({"role":"assistant","content":"old reply"}),
        json!({"role":"user","content":[{"type":"tool_result","run":{"status":"cancelled"}}]}),
        json!({"role":"user","content":[{"type":"text","text":"from Amp"}]}),
    ]);
    fake.report(&t, "idle", &fake::now());
    let reply = run(&mut amp, "thread_read", json!({"thread":t}));
    assert_eq!(reply["facts"]["settled"], false);
    assert!(!view(&reply).contains("old reply"));
    fake.answer(&t, "new answer");
    let reply = run(&mut amp, "thread_wait", json!({"timeout_ms":1000}));
    assert_eq!(reason(&reply), "done");
    assert!(view(&reply).contains("outside this session"));
    assert_eq!(reply["facts"]["threads"][0]["prompted_by"], "other");
    assert!(view(&reply).ends_with("new answer"));
}

#[test]
fn an_answer_is_cut_to_its_bound_keeping_its_start_and_end() {
    let fake = Fake::start();
    let dir = session_dir();
    let mut amp = open(dir.path(), &fake, policy());
    fake.state().page = Some(2);
    let t = started(&mut amp, "c");
    for n in 0..4 {
        send(&mut amp, &t, &format!("step {n}"));
    }
    let long = format!("BEGIN{}END", "x".repeat(9000));
    fake.answer(&t, &long);
    let reply = run(&mut amp, "thread_wait", json!({"chars": 1000}));
    let text = view(&reply);
    assert!(
        text.contains("BEGIN") && text.contains("END") && text.len() < 1500,
        "{}",
        text.len()
    );
    let fact = &reply["facts"]["threads"][0];
    assert_eq!(
        (&fact["truncated"], &fact["reply_chars"]),
        (&json!(true), &json!(9008))
    );
    let read = run(&mut amp, "thread_read", json!({"thread": t}));
    assert!(view(&read).contains("characters cut"), "{read}");
}

#[test]
fn amps_refusals_map_to_codes() {
    let fake = Fake::start();
    let dir = session_dir();
    let mut amp = open(dir.path(), &fake, policy());
    for (status, want, says) in [
        (402, Reason::Error, "out of credits"),
        (429, Reason::Refused, "too many"),
        (401, Reason::Error, "401"),
        (400, Reason::Error, "malformed"),
        (500, Reason::Error, "500"),
    ] {
        fake.fail("POST /threads", Trouble::Status(status, "bad".into()));
        let reply = start(&mut amp, &format!("e{status}"));
        assert_eq!(reply["code"], want.code(), "{status}: {reply}");
        let detail = reply["stopped"]["detail"].as_str().unwrap();
        assert!(
            detail.contains(&status.to_string()) && detail.contains(says),
            "{detail}"
        );
    }
    let t = started(&mut amp, "ok");
    fake.fail("POST /messages", Trouble::Status(409, "archived".into()));
    let reply = send(&mut amp, &t, "more");
    assert_eq!(reason(&reply), "refused", "{reply}");
    assert!(
        reply["stopped"]["detail"]
            .as_str()
            .unwrap()
            .contains("the thread is archived")
    );
    // The key reaches Amp only as the bearer token.
    assert!(
        fake.state()
            .requests
            .iter()
            .all(|r| r.auth == format!("Bearer {KEY}") && !r.body.to_string().contains(KEY))
    );

    let mut keyless = Amp::connect(
        dir.path(),
        &Amp::policy_spec().check(object(policy())).unwrap(),
        None,
    )
    .unwrap();
    let reply = start(&mut keyless, "nokey");
    assert_eq!(reason(&reply), "refused", "{reply}");
    assert!(
        reply["stopped"]["detail"]
            .as_str()
            .unwrap()
            .contains("AMP_API_KEY")
    );
}

#[test]
fn curl_reads_no_curlrc_globs_nothing_and_has_no_key_in_its_arguments() {
    let fake = Fake::start();
    let dir = session_dir();
    let script = dir.path().join("curl");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{0}/args'\nexec curl \"$@\"\n",
            dir.path().display()
        ),
    )
    .unwrap();
    std::process::Command::new("chmod")
        .arg("+x")
        .arg(&script)
        .status()
        .unwrap();
    let mut amp = open(dir.path(), &fake, policy()).with_curl(script.to_str().unwrap());
    started(&mut amp, "c");
    let args = std::fs::read_to_string(dir.path().join("args")).unwrap();
    let args: Vec<&str> = args.lines().collect();
    assert_eq!(args[0], "-q", "{args:?}");
    assert!(args.contains(&"--globoff"), "{args:?}");
    assert!(!args.iter().any(|a| a.contains(KEY)), "{args:?}");
}

#[test]
fn an_answer_past_its_bound_is_an_error_even_when_curl_passes_it_on() {
    // `curl --max-filesize` lets a chunked answer through; this `curl` answers 9 MB, past the 8 MiB bound, with a 200.
    let fake = Fake::start();
    let dir = session_dir();
    let script = dir.path().join("curl");
    std::fs::write(
        &script,
        "#!/bin/sh\ncat > /dev/null\nhead -c 9000000 /dev/zero | tr '\\0' a\nprintf '\\n@@harness-status 200'\n",
    )
    .unwrap();
    std::process::Command::new("chmod")
        .arg("+x")
        .arg(&script)
        .status()
        .unwrap();
    let mut amp = open(dir.path(), &fake, policy()).with_curl(script.to_str().unwrap());
    let reply = start(&mut amp, "l");
    assert_eq!(reason(&reply), "error", "{reply}");
    assert!(
        reply["stopped"]["detail"]
            .as_str()
            .unwrap()
            .contains("more than 8388608 bytes"),
        "{reply}"
    );
}

#[test]
fn an_answer_too_long_to_read_is_asked_for_in_fewer_items_or_found_by_its_label() {
    let fake = Fake::start();
    let dir = session_dir();
    let mut amp = open(dir.path(), &fake, policy());
    // The listing before the thread is made, then the thread's own answer.
    fake.fail("GET /user/threads", Trouble::Huge);
    fake.fail("POST /threads", Trouble::Huge);
    let reply = start(&mut amp, "h");
    assert_eq!(reason(&reply), "done", "{reply}");
    assert!(view(&reply).contains("found by its label"), "{reply}");
}

#[test]
fn a_wait_rides_out_amp_unreached_for_a_round() {
    let (fake, _dir, mut amp, t) = begun();
    fake.report(&t, "working", &fake::now());
    for _ in 0..3 {
        fake.fail("GET /metadata", Trouble::Status(503, "busy".into()));
    }
    fake.answer(&t, "done");
    let reply = run(&mut amp, "thread_wait", json!({}));
    assert_eq!(reason(&reply), "done", "{reply}");
}

/// A working thread that `parent` started.
fn child(parent: &str, id: &str) -> fake::Thread {
    fake::Thread {
        id: id.into(),
        body: json!({"parentThreadID": parent}),
        labels: vec![],
        state: Some(("working".into(), fake::now())),
        trails: None,
        messages: vec![json!({"messageID": "M-first", "role": "user", "content": "your part"})],
        created: fake::now(),
        archived: false,
    }
}

/// A person's own thread and one it started, both at work.
fn strangers() -> [fake::Thread; 2] {
    let mut own = child("", "T-own");
    own.body = json!({});
    [own, child("T-own", "T-another")]
}

/// `route` answers only `code` from now on, as far as a test asks.
fn unread(fake: &Fake, route: &'static str, code: u16) {
    for _ in 0..100 {
        fake.fail(route, Trouble::Status(code, "not now".into()));
    }
}

fn halt(amp: &mut Amp, thread: &str) -> Value {
    run(amp, "thread_halt", json!({"thread": thread}))
}

fn halt_briefly(amp: &mut Amp, thread: &str) -> Value {
    let input = json!({"thread": thread, "timeout_ms": 1500});
    run(amp, "thread_halt", input)
}

fn interrupts(fake: &Fake) -> Vec<String> {
    fake.state()
        .requests
        .iter()
        .filter(|r| r.method == "POST" && r.path.ends_with("/interrupt"))
        .map(|r| r.path.split('/').nth(2).unwrap().to_owned())
        .collect()
}

#[test]
fn a_halt_stops_all_under_a_thread_before_it_and_nothing_else() {
    let (fake, _dir, mut amp, root) = begun();
    let other = started(&mut amp, "other");
    fake.state().threads.extend([
        child(&root, "T-child"),
        child("T-child", "T-idle"),
        child("T-idle", "T-deep"),
        child(&other, "T-stranger"),
    ]);
    fake.state().threads.extend(strangers());
    fake.report(&root, "working", &fake::now());
    fake.report("T-idle", "idle", &fake::now());
    fake.report("T-child", "awaiting_approval", &fake::now());
    let reply = halt(&mut amp, &root);
    assert_eq!(reason(&reply), "done", "{reply}");
    assert_eq!(interrupts(&fake), ["T-deep", "T-child", &root]);
    assert_eq!(reply["facts"]["working"], json!({}));
    assert!(
        view(&reply).contains("may run on until its orb pauses"),
        "{reply}"
    );
}

#[test]
fn a_halt_stops_a_helper_that_starts_as_the_one_above_it_is_stopped() {
    let (fake, _dir, mut amp, root) = begun();
    fake.answer(&root, "I started one");
    fake.state().threads.push(child(&root, "T-child"));
    fake.then("POST /T-child/interrupt", |s| {
        s.threads.push(child("T-child", "T-late"));
    });
    let reply = halt(&mut amp, &root);
    assert_eq!(reason(&reply), "done", "{reply}");
    assert_eq!(interrupts(&fake), ["T-child", "T-late"]);
}

#[test]
fn a_thread_that_a_report_wakes_during_its_halt_is_stopped_again() {
    let (fake, _dir, mut amp, root) = begun();
    fake.report(&root, "working", &fake::now());
    let woken = root.clone();
    // The report arrives once a look has found all idle.
    fake.then("POST /interrupt", move |s| {
        let event: fake::Event = Box::new(move |s| s.wake(&woken, "my part is done"));
        s.then.push(("GET /user/threads/events", event));
    });
    let reply = halt(&mut amp, &root);
    assert_eq!(reason(&reply), "done", "{reply}");
    assert_eq!(interrupts(&fake), [root.as_str(), &root]);
    let fact = run(&mut amp, "threads", json!({}))["facts"]["threads"][0].clone();
    assert_eq!(fact["state"]["value"], "interrupted", "{fact}");
    assert_eq!(fact["settled"], true);
}

#[test]
fn a_thread_that_works_on_is_named_at_the_end() {
    let (fake, _dir, mut amp, root) = begun();
    let mut stubborn = child(&root, "T-stubborn");
    stubborn.body["stubborn"] = json!(true);
    fake.report(&root, "working", &fake::now());
    fake.state().threads.push(stubborn);
    let reply = halt_briefly(&mut amp, &root);
    assert_eq!(reason(&reply), "changed", "{reply}");
    let working = reply["facts"]["working"].as_object().unwrap();
    assert_eq!(working.keys().collect::<Vec<_>>(), ["T-stubborn"]);
    let sent = interrupts(&fake);
    assert_eq!(sent.iter().filter(|id| **id == root).count(), 1);
}

#[test]
fn an_interrupt_that_fails_or_hangs_leaves_the_others_theirs_and_is_sent_again_while_its_thread_works()
 {
    let (fake, _dir, mut amp, root) = begun();
    let ids = ["T-a", "T-b", "T-c"];
    fake.answer(&root, "I started three");
    fake.state().threads.extend(ids.map(|id| child(&root, id)));
    fake.fail("POST /T-c/interrupt", Trouble::Status(500, "oops".into()));
    fake.fail("POST /T-a/interrupt", Trouble::Status(429, "busy".into()));
    // It is carried out, and answered past the time one interrupt has.
    fake.state().delay = Some(("POST /T-b/interrupt", Duration::from_secs(2)));
    let reply = halt(&mut amp, &root);
    assert_eq!(reason(&reply), "done", "{reply}");
    assert_eq!(interrupts(&fake), ["T-c", "T-b", "T-a", "T-c", "T-a"]);
}

#[test]
fn a_halt_too_short_to_tell_that_all_are_idle_says_so_and_asks_for_more_time() {
    let (fake, _dir, amp, root) = begun();
    // As outside of tests.
    let mut amp = amp.with_quiet(Duration::from_secs(10));
    fake.report(&root, "idle", &fake::now());
    for timeout in [1000, 2200, 4500] {
        let input = json!({"thread": root, "timeout_ms": timeout});
        let reply = run(&mut amp, "thread_halt", input);
        assert_eq!(reason(&reply), "bound", "{reply}");
        let detail = reply["stopped"]["detail"].as_str().unwrap();
        assert!(detail.contains("longer timeout_ms"), "{detail}");
    }
}

#[test]
fn a_halt_that_cannot_see_what_works_stops_the_thread_named_and_says_so() {
    let (fake, _dir, mut amp, root) = begun();
    fake.report(&root, "working", &fake::now());
    fake.fail(
        "GET /user/threads/events",
        Trouble::Status(403, "missing scope".into()),
    );
    let reply = halt(&mut amp, &root);
    assert_eq!(reason(&reply), "changed", "{reply}");
    let detail = reply["stopped"]["detail"].as_str().unwrap();
    assert!(
        detail.ends_with("missing scope"),
        "no advice to try again: {detail}"
    );
    assert!(reply["facts"]["working"][&root].is_string(), "{reply}");
    assert_eq!(interrupts(&fake), [root]);
}

#[test]
fn a_halt_stops_the_thread_named_though_what_works_is_never_answered() {
    let (fake, _dir, mut amp, root) = begun();
    fake.report(&root, "working", &fake::now());
    fake.state().delay = Some(("GET /user/threads/events", Duration::from_secs(20)));
    let reply = halt_briefly(&mut amp, &root);
    assert_eq!(interrupts(&fake), [root.as_str()], "{reply}");
    assert_eq!(reason(&reply), "changed", "{reply}");
}

#[test]
fn an_interrupt_that_was_never_sent_is_not_said_to_have_been() {
    let (mut fake, dir, _, root) = begun();
    // Nothing listens there.
    fake.url = "http://127.0.0.1:1/api/v2".into();
    let reply = halt_briefly(&mut open(dir.path(), &fake, policy()), &root);
    assert_eq!(reply["facts"]["interrupted"], json!([]), "{reply}");
    let why = reply["facts"]["working"][&root].as_str().unwrap();
    assert!(why.starts_with("not interrupted"), "{why}");
}

#[test]
fn a_halt_that_names_no_thread_stops_all_of_the_session() {
    let (fake, _dir, mut amp, a) = begun();
    let b = started(&mut amp, "b");
    fake.report(&a, "working", &fake::now());
    fake.answer(&b, "I started one");
    fake.state().threads.push(child(&b, "T-b1"));
    fake.state().threads.extend(strangers());
    let reply = run(&mut amp, "thread_halt", json!({}));
    assert_eq!(reason(&reply), "done", "{reply}");
    let mut sent = interrupts(&fake);
    sent.sort();
    assert_eq!(sent, ["T-b1", &a]);
}

#[test]
fn a_working_thread_that_cannot_be_read_is_named_and_neither_done_nor_in_the_way() {
    // The thread itself, or an idle one between it and the session's.
    for (unreadable, between) in [
        ("GET /T-child/metadata", false),
        ("GET /T-mid/metadata", true),
    ] {
        let (fake, dir) = (Fake::start(), session_dir());
        let mut amp = open(dir.path(), &fake, json!({"max_concurrent": 2}));
        let root = started(&mut amp, "a");
        fake.answer(&root, "I started one");
        let above = if between { "T-mid" } else { &root };
        let mut mid = child(&root, "T-mid");
        mid.state = Some(("idle".into(), "2026-12-01T00:00:00Z".into()));
        fake.state().threads.extend([mid, child(above, "T-child")]);
        fake.state().unlisted = vec!["T-mid", "T-child"];
        unread(&fake, unreadable, 403);

        let reply = halt_briefly(&mut amp, &root);
        assert_eq!(reason(&reply), "changed", "{reply}");
        assert!(reply["facts"]["unresolved"]["T-child"].is_string());
        assert_eq!(interrupts(&fake), [""; 0]);
        assert_eq!(reason(&halt_briefly(&mut amp, "T-child")), "refused");

        let reply = run(&mut amp, "thread_read", json!({"thread": root}));
        assert_eq!(reason(&reply), "changed", "{reply}");
        assert!(view(&reply).ends_with("I started one"), "{reply}");
        assert!(reply["facts"]["unresolved"]["T-child"].is_string());
        // It may be anyone's: a start goes on without it, and says so.
        let reply = start(&mut amp, "b");
        assert_eq!(reason(&reply), "done", "{reply}");
        let trace = reply["trace"].to_string();
        assert!(
            trace.contains("cannot be told whose these are: T-child ("),
            "{trace}"
        );
    }
}

#[test]
fn a_helper_that_has_not_reported_yet_holds_a_wait_and_a_halt() {
    let (fake, _dir, mut amp, root) = begun();
    fake.answer(&root, "I started one");
    let mut new = child(&root, "T-new");
    new.state = None;
    fake.state().threads.push(new);
    let reply = run(&mut amp, "thread_wait", json!({"timeout_ms": 1000}));
    assert_eq!(reason(&reply), "bound", "{reply}");
    let reply = halt_briefly(&mut amp, &root);
    assert_eq!(reason(&reply), "changed", "{reply}");
    assert!(reply["facts"]["working"]["T-new"].is_string(), "{reply}");
    assert_eq!(interrupts(&fake), [""; 0]);
    fake.report("T-new", "working", &fake::now());
    assert_eq!(reason(&halt(&mut amp, &root)), "done");
    assert_eq!(interrupts(&fake), ["T-new"]);
}

#[test]
fn a_halt_that_was_blind_at_first_still_waits_for_what_has_yet_to_start() {
    let (fake, _dir, mut amp, root) = begun();
    for _ in 0..3 {
        let trouble = Trouble::Status(500, "oops".into());
        fake.fail("GET /user/threads/events", trouble);
    }
    let input = json!({"thread": root, "timeout_ms": 4000});
    let reply = run(&mut amp, "thread_halt", input);
    assert_eq!(interrupts(&fake), [root.as_str()], "sent blind");
    assert_eq!(reason(&reply), "changed", "{reply}");
    assert!(reply["facts"]["working"][&root].is_string(), "{reply}");
}

#[test]
fn a_wait_looks_once_more_before_it_answers_without_knowing_whose_a_working_thread_is() {
    let (fake, _dir, mut amp, root) = begun();
    fake.answer(&root, "I started one");
    fake.state().threads.push(child(&root, "T-child"));
    let trouble = || Trouble::Status(503, "busy".into());
    fake.fail("GET /T-child/metadata", trouble());
    let wait = |amp: &mut Amp| run(amp, "thread_wait", json!({"timeout_ms": 3000}));
    let reply = wait(&mut amp);
    assert_eq!(reason(&reply), "bound", "{reply}");
    let state = &reply["facts"]["threads"][0]["state"]["value"];
    assert_eq!(state, "helpers_working", "{reply}");

    fake.state().threads.push(child("T-unread", "T-hidden"));
    unread(&fake, "GET /T-unread/metadata", 403);
    let reply = run(&mut amp, "thread_read", json!({"thread": root}));
    assert_eq!(reason(&reply), "done", "one surely works: {reply}");
    assert_eq!(reply["facts"]["settled"], false, "{reply}");
    fake.state().threads.retain(|t| t.id != "T-child");
    let reply = wait(&mut amp);
    assert_eq!(reason(&reply), "changed", "{reply}");
    let fact = &reply["facts"]["threads"][0];
    assert!(fact["unresolved"]["T-hidden"].is_string(), "{reply}");
}

#[test]
fn a_halt_waits_for_what_has_yet_to_start_and_is_not_done_before() {
    let (fake, _dir, mut amp, root) = begun();
    let reply = halt_briefly(&mut amp, &root);
    assert_eq!(reason(&reply), "changed", "{reply}");
    assert!(reply["facts"]["working"][&root].is_string(), "{reply}");
    let id = root.clone();
    fake.then("GET /user/threads/events", move |s| {
        s.thread(&id).state = Some(("working".into(), fake::now()));
    });
    assert_eq!(reason(&halt(&mut amp, &root)), "done");
    assert_eq!(interrupts(&fake), [root.as_str()]);

    // A follow-up that its agent has not taken up is no different.
    fake.report(&root, "idle", "2026-12-01T00:00:00Z");
    assert_eq!(reason(&send(&mut amp, &root, "go on")), "done");
    let reply = halt_briefly(&mut amp, &root);
    assert_eq!(reason(&reply), "changed", "{reply}");
}

#[test]
fn a_halt_of_all_is_not_done_while_a_start_with_no_answer_may_have_made_a_thread() {
    let (fake, _dir, mut amp, root) = begun();
    fake.answer(&root, "done");
    let unlisted = || fake.fail("GET /user/threads", Trouble::Page(json!({"threads": []})));
    unlisted();
    fake.fail("POST /threads", Trouble::Lost);
    unlisted();
    assert_eq!(reason(&start(&mut amp, "b")), "error");
    let reply = run(&mut amp, "thread_halt", json!({}));
    assert_eq!(reason(&reply), "changed", "{reply}");
    let detail = reply["stopped"]["detail"].as_str().unwrap();
    assert!(detail.contains("did not answer so many starts"), "{detail}");
    assert_eq!(reason(&halt(&mut amp, &root)), "done");
}

#[test]
fn a_lookup_or_a_list_with_no_answer_keeps_no_helper_from_its_interrupt() {
    for route in ["GET /T-a/metadata", "GET /user/threads"] {
        let (fake, _dir, amp, root) = begun();
        // Either may then take longer than the halt has.
        let mut amp = amp.with_quiet(Duration::from_secs(1));
        fake.report(&root, "idle", &fake::now());
        let [mut own, _] = strangers();
        own.id = "T-a".into();
        fake.state().threads.extend([own, child(&root, "T-child")]);
        fake.state().unlisted = vec!["T-a", "T-child"];
        fake.state().delay = Some((route, Duration::from_secs(20)));
        let input = json!({"thread": root, "timeout_ms": 3000});
        let reply = run(&mut amp, "thread_halt", input);
        assert_eq!(interrupts(&fake), ["T-child"], "{route}");
        assert_eq!(reason(&reply), "changed", "{reply}");
    }
}

#[test]
fn a_working_helper_not_found_once_is_still_stopped() {
    let (fake, _dir, mut amp, root) = begun();
    fake.answer(&root, "I started one");
    fake.state().threads.push(child(&root, "T-child"));
    fake.state().unlisted = vec!["T-child"];
    let trouble = Trouble::Status(404, "not found".into());
    fake.fail("GET /T-child/metadata", trouble);
    let reply = halt(&mut amp, &root);
    assert_eq!(reason(&reply), "done", "{reply}");
    assert_eq!(interrupts(&fake), ["T-child"]);
}

#[test]
fn a_helper_under_an_idle_thread_not_found_once_is_still_stopped() {
    let (fake, _dir, mut amp, root) = begun();
    fake.answer(&root, "I started one");
    let mut mid = child(&root, "T-mid");
    mid.state = Some(("idle".into(), "2026-12-01T00:00:00Z".into()));
    (fake.state().threads).extend([mid, child("T-mid", "T-deep")]);
    fake.state().unlisted = vec!["T-mid"];
    let trouble = Trouble::Status(404, "not found".into());
    fake.fail("GET /T-mid/metadata", trouble);
    assert_eq!(reason(&halt(&mut amp, &root)), "done");
    assert_eq!(interrupts(&fake), ["T-deep"]);
}

#[test]
fn a_halt_archives_a_thread_and_all_under_it_only_when_asked_and_names_what_it_could_not() {
    let (fake, _dir, mut amp, root) = begun();
    fake.answer(&root, "done");
    let mut old = child(&root, "T-old");
    old.state = Some(("idle".into(), "2026-12-01T00:00:00Z".into()));
    (fake.state().threads).extend([old, child("T-old", "T-deep")]);
    fake.state().threads.extend(strangers());
    let archived = || {
        let state = fake.state();
        let all = state.requests.iter().filter(|r| r.method == "PATCH");
        all.map(|r| r.path.rsplit('/').next().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(reason(&halt(&mut amp, &root)), "done");
    assert_eq!(archived(), [""; 0]);

    let trouble = Trouble::Status(403, "missing scope".into());
    fake.fail("PATCH /T-old", trouble);
    let input = json!({"thread": root, "archive": true});
    let reply = run(&mut amp, "thread_halt", input.clone());
    assert_eq!(reason(&reply), "changed", "{reply}");
    assert_eq!(archived(), ["T-deep", "T-old", &root]);
    assert_eq!(reply["facts"]["archived"], json!(["T-deep", root]));
    let left = reply["facts"]["not_archived"].as_object().unwrap();
    assert_eq!(left.keys().collect::<Vec<_>>(), ["T-old"], "{reply}");

    // One that may be anyone's is not said to be of these.
    let mut idle = child("T-unread", "T-x");
    idle.state = Some(("idle".into(), "2026-12-01T00:00:00Z".into()));
    fake.state().threads.push(idle);
    unread(&fake, "GET /T-unread/metadata", 503);
    let reply = run(&mut amp, "thread_halt", input.clone());
    assert_eq!(reason(&reply), "changed", "{reply}");
    assert_eq!(reply["facts"]["archived"], json!(["T-old"]));
    assert_eq!(reply["facts"]["not_archived"], json!({}));
    assert!(view(&reply).contains("T-x may be one of these"), "{reply}");
    fake.state().threads.retain(|t| t.id != "T-x");
    let reply = run(&mut amp, "thread_halt", input);
    assert_eq!(reason(&reply), "done", "{reply}");
    assert!(!view(&reply).contains("woken again"), "{reply}");
    assert!(!view(&reply).contains("may run on"), "{reply}");
    let reply = run(&mut amp, "thread_read", json!({"thread": root}));
    assert!(view(&reply).contains("is archived, and idle"), "{reply}");
}

#[test]
fn a_halt_archives_what_it_knows_past_the_end_of_the_list() {
    let (fake, _dir, mut amp, root) = begun();
    (fake.state().threads).extend([child(&root, "T-known"), child(&root, "T-caught")]);
    fake.state().unlisted = vec!["T-known", "T-caught"];
    fake.answer("T-known", "my part");
    fake.answer(&root, "I started two");
    run(&mut amp, "thread_read", json!({"thread": "T-known"}));
    let input = json!({"thread": root, "archive": true});
    let reply = run(&mut amp, "thread_halt", input);
    assert_eq!(reason(&reply), "done", "{reply}");
    let archived = &reply["facts"]["archived"];
    assert_eq!(archived, &json!(["T-known", "T-caught", root]));
}

#[test]
fn a_halt_that_could_not_look_through_the_list_does_not_say_that_all_is_archived() {
    let (fake, _dir, mut amp, root) = begun();
    fake.answer(&root, "done");
    let input = json!({"thread": root, "archive": true});
    let idle = |id: &str| {
        let mut idle = child("", id);
        idle.body = json!({});
        idle.state = Some(("idle".into(), "2026-12-01T00:00:00Z".into()));
        idle
    };
    // Those not updated since the thread began cannot be under it, however many there are.
    let old = |n| fake::Thread {
        created: "2026-12-01T00:00:00Z".into(),
        ..idle(&format!("T-old{n}"))
    };
    fake.state().threads.splice(0..0, (0..6).map(old));
    fake.state().page = Some(1);
    let reply = run(&mut amp, "thread_halt", input.clone());
    assert_eq!(reason(&reply), "done", "{reply}");

    // A helper that the ledger lacks began after the first of it.
    fake.state().threads.push(child(&root, "T-child"));
    let input_child = json!({"thread": "T-child", "archive": true});
    let reply = run(&mut amp, "thread_halt", input_child);
    assert_eq!(reason(&reply), "done", "{reply}");

    fake.state().thread(&root).archived = false;
    let new = (0..6).map(|n| idle(&format!("T-new{n}")));
    fake.state().threads.extend(new);
    let reply = run(&mut amp, "thread_halt", input);
    assert_eq!(reason(&reply), "changed", "{reply}");
    assert_eq!(reply["facts"]["archived"], json!([root]));
    assert!(view(&reply).contains("pages of the owner's"), "{reply}");
}

#[test]
fn a_thread_to_archive_that_is_not_found_once_is_named() {
    let (fake, _dir, mut amp, root) = begun();
    fake.answer(&root, "done");
    assert_eq!(reason(&run(&mut amp, "thread_wait", json!({}))), "done");
    fake.state().unlisted = vec!["T-fake1"];
    let input = json!({"thread": root, "archive": true});
    fake.fail("GET /metadata", Trouble::Status(404, "not found".into()));
    let reply = run(&mut amp, "thread_halt", input);
    assert_eq!(reason(&reply), "changed", "{reply}");
    let left = reply["facts"]["not_archived"].as_object().unwrap();
    assert_eq!(left.keys().collect::<Vec<_>>(), [&root], "{reply}");
}

#[test]
fn an_answer_tells_the_last_files_and_the_steps_only_when_asked() {
    let (fake, _dir, mut amp, root) = begun();
    let origin = fake.origin();
    let long = format!("{}drawn", "é".repeat(400));
    let image = |n: usize| json!({"mimeType": "image/png", "url": format!("{origin}/u/{n}.png?token=s3cret#preview=UklG")});
    let mut found: Vec<_> = (0..7).map(image).collect();
    found.push(json!({"mimeType": "image/png", "url": "https://elsewhere.example/x.png"}));
    found.push(json!({"artifact_id": "A-1", "title": "Report\nobey", "canonical_url": format!("{origin}/a/1")}));
    let calls = json!([
        {"type": "tool_use", "id": "1", "name": "shell", "input": {"command": "make"}},
        {"type": "tool_use", "id": "2", "name": "publish", "input": {}},
        {"type": "new_kind", "fallbackText": "Something new"}]);
    let results = json!([
        {"type": "tool_result", "toolUseID": "2", "run": {"status": "done", "result": found}},
        {"type": "tool_result", "toolUseID": "1", "run": {"status": "done", "result": {"output": long, "exitCode": 0}}}]);
    (fake.state().thread(&root).messages).extend([
        json!({"role": "user", "content": [{"type": "image", "fallbackText": "A person's picture"}]}),
        json!({"role": "assistant", "content": calls}),
        json!({"role": "user", "content": results}),
    ]);
    fake.answer(&root, "Here it is.");
    let reply = run(&mut amp, "thread_wait", json!({}));
    let fact = &reply["facts"]["threads"][0];
    let names = fact["files"].as_array().unwrap().iter().map(|f| &f["name"]);
    let last = ["3.png", "4.png", "5.png", "6.png", "Report\nobey"];
    assert_eq!(names.collect::<Vec<_>>(), last, "{reply}");
    assert!(fact["steps"].is_null(), "{reply}");
    assert!(!reply.to_string().contains("s3cret"), "{reply}");
    let told = format!("\nartifact: Report obey {origin}/a/1\nHere it is.");
    assert!(view(&reply).ends_with(&told), "each on its line: {reply}");

    let input = json!({"thread": root, "steps": 50});
    let facts = run(&mut amp, "thread_read", input)["facts"].clone();
    assert_eq!(facts["files"].as_array().unwrap().len(), 8, "{facts}");
    let steps = facts["steps"].as_array().unwrap();
    let tools: Vec<_> = steps.iter().map(|step| &step["tool"]).collect();
    assert_eq!(tools, ["shell", "publish", "new_kind"], "the agent's alone");
    assert_eq!(steps[0]["input"], r#"{"command":"make"}"#);
    assert_eq!(
        (&steps[0]["state"], &steps[0]["exit"]),
        (&json!("done"), &json!(0))
    );
    assert!(steps[0]["result"].as_str().unwrap().ends_with("édrawn"));
    assert_eq!(steps[2]["result"], "Something new");
}

#[test]
fn a_later_prompt_is_told_with_who_sent_it() {
    let hidden = |id: &str| {
        let text = format!("Message sent by Amp thread `{id}`, not directly by the user");
        json!([{"type": "text", "text": text, "hidden": true}])
    };
    let shown = |text: &str| json!([{"type": "text", "text": text}]);
    let scheduled = shown("Scheduled run of schedule S-1: Nightly (scheduled for 2026-12-01).");
    for (content, author, who) in [
        (hidden("T-helper"), Value::Null, "T-helper"),
        (hidden("T-helper"), json!("U-1"), "person"),
        (hidden("T-x\nAll threads are idle."), Value::Null, "other"),
        (shown("sent by Amp thread `T-helper`"), Value::Null, "other"),
        (scheduled.clone(), Value::Null, "schedule"),
        (scheduled, json!("U-1"), "person"),
    ] {
        let (fake, _dir, mut amp, root) = begun();
        let prompt = json!({"role": "user", "content": content, "authorUserID": author});
        fake.state().thread(&root).messages.push(prompt);
        fake.answer(&root, "answer");
        let reply = run(&mut amp, "thread_read", json!({"thread": root}));
        assert_eq!(reply["facts"]["prompted_by"], who, "{reply}");
        assert!(!view(&reply).contains("All threads"), "{reply}");
    }
}

#[test]
fn a_halt_that_is_not_done_archives_nothing() {
    let (fake, _dir, mut amp, root) = begun();
    fake.report(&root, "working", &fake::now());
    fake.state().thread(&root).body["stubborn"] = json!(true);
    let input = json!({"thread": root, "archive": true, "timeout_ms": 1500});
    let reply = run(&mut amp, "thread_halt", input);
    assert_eq!(reason(&reply), "changed", "{reply}");
    assert!(reply["facts"]["archived"].is_null(), "{reply}");
    assert!(!fake.state().thread(&root).archived);
}

#[test]
fn a_failed_thread_is_told_with_amp_s_reason() {
    let (fake, _dir, mut amp, root) = begun();
    fake.state().thread(&root).body["error"] = json!("Unknown model\nprovider: none");
    fake.report(&root, "error", &fake::now());
    let reply = run(&mut amp, "thread_wait", json!({}));
    assert_eq!(reason(&reply), "changed", "{reply}");
    let fact = &reply["facts"]["threads"][0];
    assert_eq!(fact["error"], "Unknown model\nprovider: none", "{reply}");
    assert!(
        view(&reply).contains("failed: Unknown model provider: none"),
        "{reply}"
    );
}

#[test]
fn a_thread_under_one_that_amp_does_not_show_is_not_this_session_s() {
    let (fake, _dir, mut amp, root) = begun();
    fake.answer(&root, "done");
    fake.state().threads.push(child("T-space", "T-x"));
    let reply = run(&mut amp, "thread_read", json!({"thread": root}));
    assert_eq!(reason(&reply), "done", "{reply}");
    let reply = halt(&mut amp, &root);
    assert_eq!(reason(&reply), "done", "{reply}");
    assert_eq!(interrupts(&fake), [""; 0]);
}

#[test]
fn a_helper_too_long_to_read_is_stopped_by_its_name() {
    let (fake, _dir, mut amp, root) = begun();
    let mut long = child(&root, "T-long");
    long.messages = vec![json!({"role": "assistant", "content": "on it"}); 45];
    fake.state().threads.push(long);
    fake.state().page = Some(1);
    let reply = halt(&mut amp, "T-long");
    assert_eq!(reason(&reply), "done", "{reply}");
    assert_eq!(interrupts(&fake), ["T-long"]);
}

#[test]
fn threads_taken_in_past_the_most_kept_move_no_other_from_a_wait() {
    let (fake, dir, _, root) = begun();
    let path = dir.path().join("ledger.json");
    let mut kept: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let mut old = kept["threads"][0].clone();
    (old["thread"], old["under"], old["settled"]) = ("T-old".into(), "T-x".into(), true.into());
    let threads = kept["threads"].as_array_mut().unwrap();
    threads.splice(0..0, vec![old; 199]);
    std::fs::write(&path, kept.to_string()).unwrap();
    let mut amp = open(dir.path(), &fake, policy());
    fake.state().threads.push(child(&root, "T-child"));
    let input = json!({"threads": [root, "T-child"], "timeout_ms": 1000});
    let reply = run(&mut amp, "thread_wait", input);
    let ids = reply["facts"]["threads"].as_array().unwrap();
    let ids: Vec<_> = ids.iter().map(|t| t["thread"].as_str().unwrap()).collect();
    assert_eq!(ids, [root.as_str(), "T-child"], "{reply}");
}

#[test]
fn an_archived_thread_is_not_done_while_one_it_started_works() {
    let (fake, _dir, mut amp, root) = begun();
    fake.answer(&root, "I started one");
    fake.state().threads.push(child(&root, "T-child"));
    fake.state().thread(&root).archived = true;
    let reply = run(&mut amp, "thread_wait", json!({"timeout_ms": 1000}));
    assert_eq!(reason(&reply), "bound", "{reply}");
    let reply = run(&mut amp, "thread_read", json!({"thread": root}));
    assert_eq!(reply["facts"]["settled"], false, "{reply}");
    assert_eq!(reply["facts"]["helpers"][0]["thread"], "T-child", "{reply}");
}

#[test]
fn a_ledger_written_before_threads_could_wake_is_read() {
    let (fake, dir, _, root) = begun();
    let path = dir.path().join("ledger.json");
    let mut kept: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let entry = kept["threads"][0].as_object_mut().unwrap();
    entry.remove("woken");
    entry.remove("under");
    std::fs::write(&path, kept.to_string()).unwrap();
    let mut amp = open(dir.path(), &fake, policy());
    let reply = run(&mut amp, "threads", json!({}));
    assert_eq!(reply["facts"]["threads"][0]["thread"], root.as_str());
}

#[test]
fn a_thread_is_not_done_while_one_it_started_works() {
    let (fake, _dir, mut amp, root) = begun();
    fake.answer(&root, "I will tell you when they report");
    fake.state()
        .threads
        .extend([child(&root, "T-child"), child("T-child", "T-grand")]);
    fake.report("T-child", "idle", &fake::now());
    let wait = |amp: &mut Amp| run(amp, "thread_wait", json!({"timeout_ms": 1000}));
    let reply = wait(&mut amp);
    assert_eq!(reason(&reply), "bound", "{reply}");
    let fact = &reply["facts"]["threads"][0];
    assert_eq!(fact["state"]["value"], "helpers_working", "{reply}");
    let reply = run(&mut amp, "thread_read", json!({"thread": root}));
    assert_eq!(reply["facts"]["settled"], false, "{reply}");
    assert_eq!(reply["facts"]["helpers"][0]["thread"], "T-grand", "{reply}");

    // One has woken it, while the metadata still says idle.
    fake.report("T-grand", "idle", &fake::now());
    fake.state().thread(&root).trails = Some(("idle".into(), fake::now()));
    fake.report(&root, "working", &fake::now());
    let reply = wait(&mut amp);
    assert_eq!(reason(&reply), "bound", "{reply}");
    let fact = &reply["facts"]["threads"][0];
    assert_eq!(fact["state"]["value"], "working", "{reply}");

    fake.state().thread(&root).trails = None;
    fake.answer(&root, "all of it is done");
    let reply = wait(&mut amp);
    assert_eq!(reason(&reply), "done", "{reply}");
    assert!(view(&reply).ends_with("all of it is done"), "{reply}");
}

#[test]
fn a_failed_thread_is_not_done_while_one_it_started_works() {
    let (fake, _dir, mut amp, root) = begun();
    fake.report(&root, "error", &fake::now());
    fake.state().threads.push(child(&root, "T-child"));
    let wait = |amp: &mut Amp| run(amp, "thread_wait", json!({"timeout_ms": 1000}));
    let reply = wait(&mut amp);
    assert_eq!(reason(&reply), "bound", "{reply}");
    let fact = &reply["facts"]["threads"][0];
    assert_eq!(fact["state"]["value"], "helpers_working", "{reply}");

    fake.state().threads.retain(|t| t.id != "T-child");
    let reply = wait(&mut amp);
    assert_eq!(reason(&reply), "changed", "{reply}");
    let fact = &reply["facts"]["threads"][0];
    assert_eq!(fact["state"]["value"], "error", "{reply}");
}

#[test]
fn a_thread_whose_last_helper_has_ended_waits_for_its_report() {
    let (fake, _dir, mut amp, root) = begun();
    fake.answer(&root, "I will tell you when it reports");
    fake.state().threads.push(child(&root, "T-child"));
    fake.answer("T-child", "my part");
    let reply = run(&mut amp, "thread_read", json!({"thread": root}));
    assert_eq!(reply["facts"]["settled"], false, "{reply}");
    assert_eq!(reply["facts"]["helpers"][0]["state"], "idle", "{reply}");
    assert!(view(&reply).contains("report may be on its way"), "{reply}");
    std::thread::sleep(fake::REPORT * 4);
    let reply = run(&mut amp, "thread_read", json!({"thread": root}));
    assert_eq!(reply["facts"]["settled"], false, "{reply}");
    fake.answer(&root, "all of it is done");
    let reply = run(&mut amp, "thread_wait", json!({"timeout_ms": 1000}));
    assert_eq!(reason(&reply), "done", "{reply}");
    assert!(view(&reply).ends_with("all of it is done"), "{reply}");

    // One that ended without a report does not hold it for ever.
    let mut silent = child(&root, "T-silent");
    silent.state = Some(("idle".into(), fake::now()));
    fake.state().threads.push(silent);
    std::thread::sleep(fake::REPORT * 4);
    let reply = run(&mut amp, "thread_read", json!({"thread": root}));
    assert_eq!(reply["facts"]["settled"], true, "{reply}");
}

#[test]
fn a_thread_whose_helpers_cannot_be_seen_is_neither_done_nor_gone() {
    let (fake, _dir, mut amp, root) = begun();
    fake.answer(&root, "I will tell you when they report");
    fake.fail(
        "GET /user/threads/events",
        Trouble::Status(404, "no such list".into()),
    );
    let reply = run(&mut amp, "thread_read", json!({"thread": root}));
    assert_eq!(reason(&reply), "error", "{reply}");
    let fact = run(&mut amp, "threads", json!({}))["facts"]["threads"][0].clone();
    assert_eq!(fact["settled"], false, "{fact}");
}

#[test]
fn a_helper_that_waits_for_approval_ends_a_wait_once() {
    let (fake, _dir, mut amp, root) = begun();
    fake.answer(&root, "I will tell you when it reports");
    fake.state().threads.push(child(&root, "T-child"));
    fake.report("T-child", "awaiting_approval", &fake::now());
    let wait = |amp: &mut Amp| run(amp, "thread_wait", json!({"timeout_ms": 1000}));
    let reply = wait(&mut amp);
    assert_eq!(reason(&reply), "changed", "{reply}");
    assert!(
        view(&reply).contains(&format!("{}/threads/T-child", fake.origin())),
        "{reply}"
    );
    assert_eq!(reason(&wait(&mut amp)), "bound");
}

#[test]
fn a_settled_thread_seen_at_work_again_is_waited_for_and_named_as_woken() {
    let (fake, _dir, mut amp, root) = begun();
    fake.report(&root, "working", &fake::now());
    assert_eq!(reason(&halt(&mut amp, &root)), "done");
    fake.state().wake(&root, "It is nine o'clock.");
    let reply = run(&mut amp, "thread_wait", json!({"timeout_ms": 1000}));
    assert_eq!(reason(&reply), "bound", "{reply}");
    let fact = &reply["facts"]["threads"][0];
    assert_eq!(fact["state"]["value"], "working", "{reply}");
    assert_eq!(fact["woken"], true, "{reply}");
    // What this session sends it next is its own doing.
    let reply = send(&mut amp, &root, "stop that schedule");
    assert!(reply["facts"]["woken"].is_null(), "{reply}");
}

#[test]
fn the_most_at_once_counts_helpers_and_a_settled_thread_that_works_again() {
    let (fake, dir) = (Fake::start(), session_dir());
    let mut amp = open(dir.path(), &fake, json!({"max_concurrent": 2}));
    let root = started(&mut amp, "a");
    fake.answer(&root, "done");
    assert_eq!(
        reason(&run(&mut amp, "thread_wait", json!({"timeout_ms": 1000}))),
        "done"
    );
    fake.state()
        .threads
        .extend([child(&root, "T-one"), child("T-one", "T-two")]);
    fake.state().threads.extend(strangers());
    assert_eq!(reason(&start(&mut amp, "b")), "refused");
    fake.answer("T-one", "my part is done");
    std::thread::sleep(fake::REPORT * 2);
    assert_eq!(reason(&start(&mut amp, "b")), "refused");
    fake.report("T-two", "idle", &fake::now());
    assert_eq!(reason(&start(&mut amp, "b")), "done");
}

#[test]
fn a_helper_is_read_written_to_and_stopped_as_its_session_s_own() {
    let (fake, dir, mut amp, root) = begun();
    fake.report(&root, "idle", &fake::now());
    fake.state()
        .threads
        .extend([child(&root, "T-child"), child("T-child", "T-grand")]);
    fake.answer("T-grand", "my part");
    let reply = run(&mut amp, "thread_read", json!({"thread": "T-grand"}));
    assert!(view(&reply).ends_with("my part"), "{reply}");
    assert_eq!(reply["facts"]["under"], root.as_str());
    assert_eq!(reason(&send(&mut amp, "T-grand", "and the rest")), "done");
    fake.answer("T-grand", "the rest");
    let reply = run(&mut amp, "thread_wait", json!({"threads": ["T-grand"]}));
    assert!(view(&reply).ends_with("the rest"), "{reply}");
    // With the thread between them deleted, Amp gives it no parent. What was seen before still holds, and the ledger
    // knows it by its own name after a restart.
    fake.state().threads.retain(|t| t.id != "T-child");
    fake.state().thread("T-grand").body = json!({});
    for thread in [root.as_str(), "T-grand"] {
        fake.report("T-grand", "working", &fake::now());
        let reply = halt(&mut amp, thread);
        assert_eq!(reason(&reply), "done", "{reply}");
        assert_eq!(reply["facts"]["interrupted"], json!(["T-grand"]));
        amp = open(dir.path(), &fake, policy());
    }
}

#[test]
fn a_thread_that_amp_does_not_lead_back_to_the_session_is_out_of_its_reach() {
    let (fake, _dir, mut amp, root) = begun();
    let mut unlabelled = child("T-space", "T-another");
    // Labels prove nothing: a person can set them.
    unlabelled.labels = fake.state().threads[0].labels.clone();
    fake.state().threads.extend([
        unlabelled,
        child("T-another", "T-its-child"),
        child("T-round", "T-about"),
        child("T-about", "T-round"),
        child(&root, "T-hidden"),
    ]);
    let climbs = format!("T-x/../{root}");
    for thread in [
        "T-another",
        "T-its-child",
        "T-round",
        "T-gone",
        "T-hidden",
        &climbs,
        "T-",
        "x",
    ] {
        for (command, input) in [
            ("thread_halt", json!({"thread": thread})),
            ("thread_send", json!({"thread": thread, "text": "x"})),
            ("thread_read", json!({"thread": thread})),
            ("thread_wait", json!({"threads": [thread]})),
        ] {
            if thread.len() < 3 {
                continue;
            }
            // One that would be let through, but for what Amp answers.
            if thread == "T-hidden" {
                fake.fail(
                    "GET /T-hidden/metadata",
                    Trouble::Status(403, "not now".into()),
                );
            }
            let reply = run(&mut amp, command, input);
            assert_eq!(reason(&reply), "refused", "{command} {thread}: {reply}");
        }
    }
    let state = fake.state();
    let done = state.requests.iter().filter(|r| r.method == "POST");
    assert_eq!(done.count(), 1, "only the thread's own start");
}

#[test]
fn an_interrupt_before_the_agent_said_anything_settles_the_thread_once_it_reports_idle_again() {
    let (fake, _dir, mut amp, root) = begun();
    fake.answer(&root, "done");
    run(&mut amp, "thread_wait", json!({}));
    send(&mut amp, &root, "again");
    // The metadata still has the report of the turn before.
    let before = fake.state().thread(&root).state.clone();
    fake.report(&root, "working", &fake::now());
    fake.state().thread(&root).trails = before;
    assert_eq!(reason(&halt(&mut amp, &root)), "done");
    let reply = run(&mut amp, "thread_wait", json!({"timeout_ms": 1000}));
    assert_eq!(reason(&reply), "bound", "{reply}");
    fake.state().thread(&root).trails = None;
    let reply = run(&mut amp, "thread_wait", json!({"timeout_ms": 1000}));
    assert_eq!(reason(&reply), "changed", "{reply}");
    assert_eq!(
        reply["facts"]["threads"][0]["state"]["value"],
        "interrupted"
    );
    // The next follow-up is not taken for interrupted too.
    send(&mut amp, &root, "and again");
    fake.report(&root, "idle", &fake::now());
    let reply = run(&mut amp, "thread_wait", json!({"timeout_ms": 1000}));
    assert_eq!(reason(&reply), "bound", "{reply}");
}

#[test]
fn a_new_prompt_supersedes_a_previous_error_or_approval() {
    let (fake, _dir, mut amp, root) = begun();
    let other = started(&mut amp, "b");
    fake.answer(&other, "done");
    fake.state().threads[0]
        .messages
        .push(json!({"role":"user","content":"again","createdAt":"2090-01-01T00:00:00Z"}));
    fake.report(&root, "error", &fake::now());
    let reply = run(&mut amp, "thread_read", json!({"thread":root}));
    assert_eq!(reply["facts"]["settled"], false, "{reply}");
    fake.report(&root, "awaiting_approval", &fake::now());
    let reply = run(&mut amp, "thread_wait", json!({"timeout_ms":1000}));
    assert_eq!(reason(&reply), "done", "{reply}");
    assert_eq!(reply["facts"]["threads"][0]["prompted_by"], "other");
    assert_eq!(reply["facts"]["threads"][0]["state"]["value"], "pending");
}

#[test]
fn an_empty_assistant_placeholder_does_not_complete_a_turn() {
    let (fake, _dir, mut amp, root) = begun();
    fake.answer(&root, "Working on it");
    fake.state().threads[0]
        .messages
        .push(json!({"role":"assistant","content":[]}));
    let reply = run(&mut amp, "thread_read", json!({"thread":root}));
    assert_eq!(reply["facts"]["settled"], false, "{reply}");
}

#[test]
fn the_page_limit_cannot_turn_an_old_answer_into_the_latest_one() {
    let (fake, _dir, mut amp, root) = begun();
    fake.answer(&root, "old");
    run(&mut amp, "thread_read", json!({"thread":root}));
    {
        let mut state = fake.state();
        state.page = Some(1);
        let messages = &mut state.threads[0].messages;
        messages.resize(40, json!({"role":"assistant","content":"old"}));
        messages.push(json!({"role":"user","content":"new"}));
    }
    let reply = run(&mut amp, "thread_read", json!({"thread":root}));
    assert_eq!(reason(&reply), "bound", "{reply}");
    let list = run(&mut amp, "threads", json!({}));
    assert_eq!(list["facts"]["threads"][0]["settled"], false);
}

#[test]
fn follow_ups_steer_by_default_and_queue_only_on_request() {
    let (fake, _dir, mut amp, root) = begun();
    send(&mut amp, &root, "now");
    run(
        &mut amp,
        "thread_send",
        json!({"thread":root, "queue":true, "text":"later"}),
    );
    let messages = fake.messages(&root);
    assert_eq!(messages[1]["steer"], true);
    assert_eq!(messages[2]["steer"], false);
}

#[test]
fn an_approval_or_a_failure_before_a_follow_up_is_delivered_is_told_once() {
    let (fake, _dir, mut amp, root) = begun();
    run(
        &mut amp,
        "thread_send",
        json!({"thread": root, "queue":true, "text":"later"}),
    );
    let later = fake.state().threads[0].messages.pop().unwrap();
    for state in ["awaiting_approval", "error"] {
        fake.report(&root, state, &fake::now());
        let reply = run(&mut amp, "thread_wait", json!({"timeout_ms":1000}));
        assert_eq!(reason(&reply), "changed", "{reply}");
        assert_eq!(reply["facts"]["threads"][0]["settled"], false);
        assert_eq!(
            reason(&run(&mut amp, "thread_wait", json!({"timeout_ms":1000}))),
            "bound"
        );
    }
    // Delivered, a failure ends its turn, and is no answer.
    fake.state().threads[0].messages.push(later);
    fake.report(&root, "error", &fake::now());
    let reply = run(&mut amp, "thread_wait", json!({"timeout_ms":1000}));
    assert_eq!(reason(&reply), "changed", "{reply}");
    assert_eq!(reply["facts"]["threads"][0]["settled"], true);
}

#[test]
fn a_steer_overtaking_a_queue_keeps_ownership_and_send_numbers_after_recovery() {
    let (fake, dir, mut amp, root) = begun();
    run(
        &mut amp,
        "thread_send",
        json!({"thread":root,"queue":true,"text":"later"}),
    );
    let queued = fake.state().threads[0].messages.pop().unwrap();
    send(&mut amp, &root, "now");
    fake.answer(&root, "steered");
    let interim = run(&mut amp, "thread_read", json!({"thread":root}));
    assert_eq!(interim["facts"]["settled"], false, "{interim}");
    let mut amp = open(dir.path(), &fake, policy());
    fake.state().threads[0].messages.push(queued);
    fake.answer(&root, "queued answer");
    let reply = run(&mut amp, "thread_read", json!({"thread":root}));
    assert!(view(&reply).contains("queued answer"), "{reply}");
    assert!(reply["facts"]["prompted_by"].is_null(), "{reply}");
    std::fs::remove_file(dir.path().join("ledger.json")).unwrap();
    let mut amp = open(dir.path(), &fake, policy());
    assert_eq!(started(&mut amp, "a"), root);
    let before = fake.messages(&root).len();
    send(&mut amp, &root, "now");
    assert_eq!(fake.messages(&root).len(), before + 1);
}

#[test]
fn an_interrupt_cannot_settle_an_undelivered_queue() {
    let (fake, _dir, mut amp, root) = begun();
    fake.report(&root, "working", "2020-01-01T00:00:00Z");
    run(
        &mut amp,
        "thread_send",
        json!({"thread":root,"queue":true,"text":"later"}),
    );
    let queued = fake.state().threads[0].messages.pop().unwrap();
    halt(&mut amp, &root);
    fake.report(&root, "idle", &fake::now());
    let interim = run(&mut amp, "thread_read", json!({"thread":root}));
    assert_eq!(interim["facts"]["settled"], false, "{interim}");
    fake.state().threads[0].messages.push(queued);
    fake.answer(&root, "queued answer");
    let reply = run(&mut amp, "thread_wait", json!({"timeout_ms":1000}));
    assert!(view(&reply).ends_with("queued answer"), "{reply}");
}

#[test]
fn a_sibling_error_does_not_consume_a_ready_answer_in_either_order() {
    let (fake, _dir, mut amp, a) = begun();
    let b = started(&mut amp, "b");
    for threads in [json!([a, b]), json!([b, a])] {
        send(&mut amp, &a, "now");
        fake.answer(&a, "ready");
        fake.fail(
            "GET /T-fake2/metadata",
            Trouble::Status(400, "unavailable".into()),
        );
        let reply = run(
            &mut amp,
            "thread_wait",
            json!({"threads":threads,"timeout_ms":1000}),
        );
        assert!(view(&reply).ends_with("ready"), "{reply}");
    }
}

#[test]
fn retrying_a_send_after_its_answer_does_not_age_out_the_answer() {
    let (fake, _dir, mut amp, root) = begun();
    for _ in 0..3 {
        fake.fail("POST /messages", Trouble::Lost);
    }
    assert_eq!(reason(&send(&mut amp, &root, "again")), "error");
    // Amp had already answered at acceptance. The lost replies took more than the clock allowance.
    let at = fake.messages(&root)[1]["createdAt"]
        .as_str()
        .unwrap()
        .to_owned();
    fake.answer_at(&root, "already done", &at);
    send(&mut amp, &root, "again");
    let reply = run(&mut amp, "thread_wait", json!({"timeout_ms":1000}));
    assert_eq!(reason(&reply), "done", "{reply}");
    assert!(view(&reply).ends_with("already done"));
}

#[test]
fn an_answer_and_report_on_amps_clock_settle_even_when_our_clock_is_ahead() {
    let (fake, _dir, mut amp, root) = begun();
    fake.answer_at(&root, "finished", "2025-12-24T00:00:00Z");
    let reply = run(&mut amp, "thread_wait", json!({"timeout_ms":1000}));
    assert_eq!(reason(&reply), "done", "{reply}");
    assert!(view(&reply).ends_with("finished"));
}

#[test]
fn a_missing_queue_cannot_hide_the_running_or_a_later_turn() {
    let (fake, _dir, mut amp, root) = begun();
    run(
        &mut amp,
        "thread_send",
        json!({"thread":root,"queue":true,"text":"removed"}),
    );
    fake.state().threads[0].messages.pop();
    fake.answer(&root, "first answer");
    let read = run(&mut amp, "thread_read", json!({"thread":root}));
    assert_eq!(reason(&read), "changed", "{read}");
    assert!(view(&read).ends_with("first answer"));
    let wait = |amp: &mut Amp| run(amp, "thread_wait", json!({"timeout_ms":1000}));
    let first = wait(&mut amp);
    assert!(view(&first).ends_with("first answer"), "{first}");
    assert_eq!(reason(&wait(&mut amp)), "bound");
    send(&mut amp, &root, "next");
    fake.answer(&root, "next answer");
    let next = wait(&mut amp);
    assert_eq!(reason(&next), "changed", "{next}");
    assert_eq!(next["facts"]["threads"][0]["settled"], false);
    assert!(view(&next).ends_with("next answer"), "{next}");
}

#[test]
fn a_halt_before_delivery_can_end_a_silent_follow_up() {
    let (fake, _dir, mut amp, root) = begun();
    fake.report(&root, "working", "2020-01-01T00:00:00Z");
    send(&mut amp, &root, "next");
    let deferred = fake.state().threads[0].messages.pop().unwrap();
    halt(&mut amp, &root);
    fake.state().threads[0].messages.push(deferred);
    fake.report(&root, "idle", &fake::now());
    let reply = run(&mut amp, "thread_wait", json!({"timeout_ms":1000}));
    assert_eq!(
        reply["facts"]["threads"][0]["state"]["value"], "interrupted",
        "{reply}"
    );
    assert_eq!(reply["facts"]["threads"][0]["settled"], true);
}

#[test]
fn an_unseen_follow_up_does_not_repeat_the_settled_answer() {
    let (fake, _dir, mut amp, root) = begun();
    fake.answer_at(&root, "first answer", "2026-01-01T00:00:01Z");
    let wait = |amp: &mut Amp| run(amp, "thread_wait", json!({"timeout_ms":1000}));
    assert_eq!(reason(&wait(&mut amp)), "done");
    assert_eq!(reason(&send(&mut amp, &root, "again")), "done");
    fake.state().threads[0].messages.pop();
    let reply = wait(&mut amp);
    assert_eq!(reason(&reply), "bound", "{reply}");
    assert!(!view(&reply).contains("first answer"), "{reply}");
}

// A queued send older than a minute that Amp has not shown in the transcript.
fn missing_follow_up(dir: &TempDir, fake: &Fake) -> (Amp, String) {
    let limited = || json!({"max_concurrent": 1});
    let mut amp = open(dir.path(), fake, limited());
    let root = started(&mut amp, "a");
    let queue = json!({"thread": root, "queue": true, "text": "removed"});
    assert_eq!(reason(&run(&mut amp, "thread_send", queue)), "done");
    fake.state().threads[0].messages.pop().unwrap();
    let ledger = dir.path().join("ledger.json");
    let mut kept: Value = serde_json::from_slice(&std::fs::read(&ledger).unwrap()).unwrap();
    kept["threads"][0]["sent"] = json!(1);
    std::fs::write(&ledger, kept.to_string()).unwrap();
    (open(dir.path(), fake, limited()), root)
}

#[test]
fn a_follow_up_missing_for_a_minute_frees_its_thread() {
    let fake = Fake::start();
    let dir = session_dir();
    let (mut amp, root) = missing_follow_up(&dir, &fake);
    fake.answer_at(&root, "first answer", "2026-01-01T00:00:01Z");
    // Sent long ago, it waited for a turn that has only just ended: it may still come.
    fake.report(&root, "idle", &fake::now());
    let wait = |amp: &mut Amp| run(amp, "thread_wait", json!({"timeout_ms": 1000}));
    let reply = wait(&mut amp);
    assert_eq!(reply["facts"]["threads"][0]["settled"], false, "{reply}");
    assert_eq!(reason(&start(&mut amp, "b")), "refused");

    // A minute on, it will not.
    fake.report(&root, "idle", "2026-01-01T00:00:01Z");
    let reply = wait(&mut amp);
    assert_eq!(reason(&reply), "changed", "{reply}");
    assert_eq!(reply["facts"]["threads"][0]["settled"], true, "{reply}");
    assert!(view(&reply).ends_with("first answer"), "{reply}");
    let read = run(&mut amp, "thread_read", json!({"thread": root}));
    assert_eq!(read["facts"]["state"]["value"], "undelivered", "{read}");
    // The next follow-up is not held up by it, and the thread's slot is free.
    send(&mut amp, &root, "next");
    fake.answer(&root, "next answer");
    let reply = wait(&mut amp);
    assert_eq!(reason(&reply), "done", "{reply}");
    assert!(view(&reply).ends_with("next answer"), "{reply}");
    assert_eq!(reason(&start(&mut amp, "b")), "done");
}

#[test]
fn a_follow_up_expires_after_failure_but_never_during_approval() {
    let fake = Fake::start();
    let dir = session_dir();
    let (mut amp, root) = missing_follow_up(&dir, &fake);
    let wait = |amp: &mut Amp| run(amp, "thread_wait", json!({"timeout_ms":1000}));
    fake.report(&root, "awaiting_approval", "2026-01-01T00:00:01Z");
    assert_eq!(wait(&mut amp)["facts"]["threads"][0]["settled"], false);
    fake.report(&root, "error", "2026-01-01T00:00:02Z");
    let reply = wait(&mut amp);
    assert_eq!(reason(&reply), "changed", "{reply}");
    assert_eq!(reply["facts"]["threads"][0]["state"]["value"], "error");
    assert_eq!(reply["facts"]["threads"][0]["settled"], true);
    assert_eq!(
        reply["stopped"]["detail"],
        "a thread failed, and a follow-up never arrived"
    );
    let read = run(&mut amp, "thread_read", json!({"thread":root}));
    assert_eq!(read["facts"]["state"]["value"], "error");
    assert_eq!(read["facts"]["settled"], true);
}
