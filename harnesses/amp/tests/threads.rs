//! The harness against a fake Amp: what it starts, sends and reads, what it refuses, and what it keeps across a
//! restart.

mod fake;

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use amp_harness::Amp;
use fake::{Fake, Trouble};
use harness_kit::{Harness, Reason, Reply};
use serde_json::{Map, Value, json};

const KEY: &str = "sgamp_user_SECRET0123456789";

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Dir {
        let dir =
            std::path::Path::new("/tmp").join(format!("amp-harness-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Dir(dir)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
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
    Amp::connect(dir, &policy, Some(KEY.to_owned())).unwrap()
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
    let dir = Dir::new("key");
    let empty = || json!({});
    let mut amp = open(&dir.0, &fake, empty());
    let thread = started(&mut amp, "build-fix");
    assert_eq!(reason(&send(&mut amp, &thread, "more")), "done");

    // A new daemon on the same session: the ledger gives the thread back without asking Amp.
    let mut amp = open(&dir.0, &fake, empty());
    let asked = fake.state().requests.len();
    let again = start(&mut amp, "build-fix");
    assert_eq!(again["facts"]["thread"], thread.as_str());
    assert!(view(&again).contains("nothing was sent"), "{again}");
    assert_eq!(fake.state().requests.len(), asked);

    // The ledger lost: the thread is found by its key's label, at the API's host, with its follow-ups.
    std::fs::remove_file(dir.0.join("ledger.json")).unwrap();
    let mut amp = open(&dir.0, &fake, empty());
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
        std::fs::remove_file(dir.0.join("ledger.json")).unwrap();
        amp = open(&dir.0, &fake, empty());
    }
    assert_eq!(fake.creates(), 2);
}

#[test]
fn a_thread_found_again_settles_on_what_it_reported_since_it_began() {
    let fake = Fake::start();
    let dir = Dir::new("found");
    let mut amp = open(&dir.0, &fake, policy());
    let thread = started(&mut amp, "f");
    {
        let mut state = fake.state();
        state.threads[0].created = "2020-01-01T00:00:00Z".into();
    }
    fake.report(&thread, "error", "2020-01-01T00:00:05Z");
    std::fs::remove_file(dir.0.join("ledger.json")).unwrap();
    let mut amp = open(&dir.0, &fake, policy());
    assert_eq!(start(&mut amp, "f")["facts"]["thread"], thread.as_str());
    let reply = run(&mut amp, "thread_wait", json!({"timeout_ms": 1000}));
    assert_eq!(reason(&reply), "changed", "{reply}");
    assert_eq!(reply["facts"]["threads"][0]["settled"], true);
}

#[test]
fn a_create_whose_answer_was_lost_is_found_by_its_label_not_made_twice() {
    let fake = Fake::start();
    let dir = Dir::new("lost");
    let mut amp = open(&dir.0, &fake, policy());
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
    let dir = Dir::new("unanswered");
    let two = || json!({"max_threads": 2, "max_concurrent": 1});
    let unlisted = || fake.fail("GET /user/threads", Trouble::Page(json!({"threads": []})));
    let mut amp = open(&dir.0, &fake, two());
    let settled = started(&mut amp, "s");
    fake.answer(&settled, "done");
    run(&mut amp, "thread_wait", json!({}));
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
        let mut amp = open(&dir.0, &fake, policy);
        for key in ["u", "v"] {
            unlisted();
            assert_eq!(reason(&start(&mut amp, key)), "refused", "{key}");
        }
    }
    let mut amp = open(&dir.0, &fake, two());
    assert_eq!(reason(&send(&mut amp, &settled, "more")), "refused");
    let reply = start(&mut amp, "u");
    assert_eq!(reply["facts"]["thread"], "T-fake2", "{reply}");
    assert_eq!(fake.creates(), 2);

    // An answer that says nothing was started frees the key at once.
    let dir = Dir::new("refused-start");
    let mut amp = open(&dir.0, &fake, json!({}));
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
        let dir = Dir::new(&format!("inherited-{sessions}"));
        let reply = start(&mut open(&dir.0, &fake, policy()), "p");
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
    let dir = Dir::new("unlabelled");
    let mut amp = open(&dir.0, &fake, policy());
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
    let dir = Dir::new("body");
    let mut prefaced = object(policy());
    prefaced.insert("preamble".into(), json!("Do not push.\n\n"));
    prefaced.insert("labels".into(), json!(["harness"]));
    let mut amp = open(&dir.0, &fake, Value::Object(prefaced));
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
    let other = Dir::new("body-plain");
    let mut plain = open(&other.0, &fake, policy());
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

#[test]
fn threads_past_the_policys_counts_are_refused() {
    let fake = Fake::start();
    let dir = Dir::new("counts");
    let policy = json!({"max_concurrent": 1, "max_threads": 2});
    let mut amp = open(&dir.0, &fake, policy);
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

    // Without counts in the policy, none.
    let free_dir = Dir::new("counts-none");
    let mut free = open(&free_dir.0, &fake, json!({}));
    for key in ["a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k"] {
        started(&mut free, key);
    }
}

#[test]
fn a_gone_thread_is_reported_once_and_counts_against_no_cap() {
    let fake = Fake::start();
    let dir = Dir::new("gone");
    let mut amp = open(
        &dir.0,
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
    let dir = Dir::new("forbidden");
    let mut amp = open(&dir.0, &fake, json!({"max_concurrent": 1}));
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
    let dir = Dir::new("archived");
    let mut amp = open(&dir.0, &fake, json!({"max_concurrent": 1}));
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
    let fake = Fake::start();
    let dir = Dir::new("unspoken");
    let mut amp = open(&dir.0, &fake, policy());
    let t = started(&mut amp, "s");
    let ledger = dir.0.join("ledger.json");
    let mut kept: Value = serde_json::from_slice(&std::fs::read(&ledger).unwrap()).unwrap();
    kept["threads"][0]["sent"] = json!(1);
    std::fs::write(&ledger, kept.to_string()).unwrap();
    let mut amp = open(&dir.0, &fake, policy());
    let wait = |amp: &mut Amp| run(amp, "thread_wait", json!({"timeout_ms": 1000}));
    fake.report(&t, "idle", &fake::now());
    assert_eq!(reason(&wait(&mut amp)), "bound");
    fake.report(&t, "idle", "2026-01-01T00:00:00Z");
    let reply = wait(&mut amp);
    assert_eq!(reason(&reply), "changed", "{reply}");
    assert_eq!(reply["facts"]["threads"][0]["state"]["value"], "incomplete");
}

#[test]
fn an_answer_cut_inside_an_emoji_is_read() {
    let fake = Fake::start();
    let dir = Dir::new("half-emoji");
    let mut amp = open(&dir.0, &fake, policy());
    let t = started(&mut amp, "a");
    fake.answer(&t, "cut HALF");
    let page = json!({"messages": fake.messages(&t)}).to_string();
    fake.fail(
        "GET /messages",
        Trouble::Text(page.replace("HALF", "\\ud83d")),
    );
    let reply = run(&mut amp, "thread_wait", json!({"timeout_ms": 1000}));
    assert!(view(&reply).ends_with("cut \u{fffd}"), "{reply}");
}

#[test]
fn a_thread_too_long_to_read_is_gone_not_asked_again() {
    // Amp gives the length first: `curl --max-filesize` refuses it at once, exiting 63.
    let fake = Fake::start();
    let dir = Dir::new("big");
    let mut amp = open(&dir.0, &fake, policy());
    let t = started(&mut amp, "b");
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
    let fake = Fake::start();
    let dir = Dir::new("wait");
    let mut amp = open(&dir.0, &fake, policy());
    let a = started(&mut amp, "a");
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
    let fake = Fake::start();
    let dir = Dir::new("slow");
    let mut amp = open(&dir.0, &fake, policy());
    let thread = started(&mut amp, "s");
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
    let dir = Dir::new("gone");
    let policy = json!({"api": fake.url, "sandbox": "isolated"}).to_string();
    let command = |args: &[&str]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_amp-harness"));
        command
            .env("AMP_API_KEY", KEY)
            .arg("--dir")
            .arg(dir.0.join("s"))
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
    let fake = Fake::start();
    let dir = Dir::new("stale");
    let mut amp = open(&dir.0, &fake, policy());
    let t = started(&mut amp, "s");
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
    let dir = Dir::new("reread");
    let mut amp = open(&dir.0, &fake, policy());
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
    let fake = Fake::start();
    let dir = Dir::new("again");
    let mut amp = open(&dir.0, &fake, policy());
    let t = started(&mut amp, "f");
    // Taken, but the answer lost: the harness sends it again under the same id.
    fake.fail("POST /messages", Trouble::Lost);
    assert_eq!(reason(&send(&mut amp, &t, "more")), "done");
    // Failed three times: the call fails, and a restarted daemon sending the same text uses the same id.
    fake.fail("POST /messages", Trouble::Lost);
    for _ in 0..2 {
        fake.fail("POST /messages", Trouble::Status(503, "busy".into()));
    }
    assert_eq!(reason(&send(&mut amp, &t, "again")), "error");
    let mut amp = open(&dir.0, &fake, policy());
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
fn a_follow_up_whose_ledger_was_not_saved_is_one_message_when_sent_again() {
    use std::os::unix::fs::PermissionsExt;
    let fake = Fake::start();
    let dir = Dir::new("unsaved");
    let mut amp = open(&dir.0, &fake, policy());
    let t = started(&mut amp, "a");
    let mode = |mode| std::fs::Permissions::from_mode(mode);
    std::fs::set_permissions(&dir.0, mode(0o500)).unwrap();
    assert_eq!(reason(&send(&mut amp, &t, "more")), "error");
    std::fs::set_permissions(&dir.0, mode(0o700)).unwrap();
    assert_eq!(reason(&send(&mut amp, &t, "more")), "done");
    assert_eq!(fake.messages(&t).len(), 2);
}

#[test]
fn a_finished_turn_shows_its_answer_and_how_long_it_took() {
    let fake = Fake::start();
    let dir = Dir::new("finished");
    let mut amp = open(&dir.0, &fake, policy());
    let t = started(&mut amp, "a");
    fake.state().threads[0]
        .messages
        .push(json!({"role": "assistant",
        "content": [{"type": "tool_use", "name": "Bash", "input": {"cmd": "cargo test"}}]}));
    fake.answer(&t, "All 12 pass.");
    let reply = run(&mut amp, "thread_wait", json!({"timeout_ms": 1000}));
    assert!(view(&reply).ends_with("All 12 pass."), "{reply}");
    // Read later, it took no longer.
    std::thread::sleep(Duration::from_millis(1100));
    let took = |reply: Value| reply["facts"]["elapsed_s"].as_u64().unwrap();
    assert_eq!(took(run(&mut amp, "thread_read", json!({"thread": t}))), 0);
}

#[test]
fn a_halt_interrupts_without_sending_a_message_or_claiming_the_turn_has_ended() {
    let fake = Fake::start();
    let dir = Dir::new("halt");
    let mut amp = open(&dir.0, &fake, policy());
    let t = started(&mut amp, "h");
    fake.report(&t, "working", &fake::now());
    let reply = run(&mut amp, "thread_halt", json!({"thread": t}));
    assert_eq!(reason(&reply), "done", "{reply}");
    assert_eq!(reply["facts"]["settled"], false);
    let state = fake.state();
    let request = state.requests.last().unwrap();
    assert_eq!(request.method, "POST");
    assert_eq!(request.path, format!("/threads/{t}/interrupt"));
    assert!(request.body.is_null());
    assert_eq!(state.threads[0].messages.len(), 1);
}

#[test]
fn a_lost_interrupt_is_not_retried_against_a_later_turn() {
    let fake = Fake::start();
    let dir = Dir::new("lost-interrupt");
    let mut amp = open(&dir.0, &fake, policy());
    let t = started(&mut amp, "h");
    fake.fail("POST /interrupt", Trouble::Lost);
    let reply = run(&mut amp, "thread_halt", json!({"thread": t}));
    assert_eq!(reason(&reply), "error");
    assert_eq!(
        fake.state()
            .requests
            .iter()
            .filter(|r| r.path.ends_with("/interrupt"))
            .count(),
        1
    );
}

#[test]
fn only_a_working_turn_of_this_session_can_be_interrupted() {
    let fake = Fake::start();
    let dir = Dir::new("halt-refused");
    let mut amp = open(&dir.0, &fake, policy());
    let t = started(&mut amp, "h");
    fake.answer(&t, "done");
    assert_eq!(
        reason(&run(&mut amp, "thread_halt", json!({"thread":t}))),
        "refused"
    );
    assert!(
        !fake
            .state()
            .requests
            .iter()
            .any(|r| r.path.ends_with("/interrupt"))
    );
}

#[test]
fn an_idle_cancelled_tool_ends_a_wait_without_an_assistant_reply() {
    let fake = Fake::start();
    let dir = Dir::new("cancelled");
    let mut amp = open(&dir.0, &fake, policy());
    let t = started(&mut amp, "h");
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
    let mut amp = open(&dir.0, &fake, policy());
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
    let fake = Fake::start();
    let dir = Dir::new("partial");
    let mut amp = open(&dir.0, &fake, policy());
    let t = started(&mut amp, "h");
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
    let fake = Fake::start();
    let dir = Dir::new("outside");
    let mut amp = open(&dir.0, &fake, policy());
    let t = started(&mut amp, "h");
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
    assert_eq!(reply["facts"]["threads"][0]["external_prompt"], true);
    assert!(view(&reply).ends_with("new answer"));
}

#[test]
fn a_session_cannot_drive_another_thread() {
    let fake = Fake::start();
    let dir = Dir::new("other");
    let mut amp = open(&dir.0, &fake, policy());
    for (command, input) in [
        ("thread_halt", json!({"thread": "T-other"})),
        ("thread_send", json!({"thread": "T-other", "text": "x"})),
        ("thread_read", json!({"thread": "T-other"})),
        ("thread_wait", json!({"threads": ["T-other"]})),
    ] {
        assert_eq!(
            reason(&run(&mut amp, command, input)),
            "refused",
            "{command} on another's thread"
        );
    }
}

#[test]
fn an_answer_is_cut_to_its_bound_keeping_its_start_and_end() {
    let fake = Fake::start();
    let dir = Dir::new("cap");
    let mut amp = open(&dir.0, &fake, policy());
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
    let dir = Dir::new("errors");
    let mut amp = open(&dir.0, &fake, policy());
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
        &dir.0,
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
    let dir = Dir::new("curl");
    let script = dir.0.join("curl");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{0}/args'\nexec curl \"$@\"\n",
            dir.0.display()
        ),
    )
    .unwrap();
    std::process::Command::new("chmod")
        .arg("+x")
        .arg(&script)
        .status()
        .unwrap();
    let mut amp = open(&dir.0, &fake, policy()).with_curl(script.to_str().unwrap());
    started(&mut amp, "c");
    let args = std::fs::read_to_string(dir.0.join("args")).unwrap();
    let args: Vec<&str> = args.lines().collect();
    assert_eq!(args[0], "-q", "{args:?}");
    assert!(args.contains(&"--globoff"), "{args:?}");
    assert!(!args.iter().any(|a| a.contains(KEY)), "{args:?}");
}

#[test]
fn an_answer_past_its_bound_is_an_error_even_when_curl_passes_it_on() {
    // `curl --max-filesize` lets a chunked answer through; this `curl` answers 9 MB, past the 8 MiB bound, with a 200.
    let fake = Fake::start();
    let dir = Dir::new("long");
    let script = dir.0.join("curl");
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
    let mut amp = open(&dir.0, &fake, policy()).with_curl(script.to_str().unwrap());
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
    let dir = Dir::new("huge");
    let mut amp = open(&dir.0, &fake, policy());
    // The listing before the thread is made, then the thread's own answer.
    fake.fail("GET /user/threads", Trouble::Huge);
    fake.fail("POST /threads", Trouble::Huge);
    let reply = start(&mut amp, "h");
    assert_eq!(reason(&reply), "done", "{reply}");
    assert!(view(&reply).contains("found by its label"), "{reply}");
}

#[test]
fn a_wait_rides_out_amp_unreached_for_a_round_and_saves_only_what_changed() {
    let fake = Fake::start();
    let dir = Dir::new("flaky");
    let mut amp = open(&dir.0, &fake, policy());
    let t = started(&mut amp, "f");
    fake.report(&t, "working", &fake::now());
    run(&mut amp, "thread_wait", json!({"timeout_ms": 1000}));
    let ledger = || {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(dir.0.join("ledger.json")).unwrap().ino()
    };
    let saved = ledger();
    run(&mut amp, "thread_wait", json!({"timeout_ms": 1000}));
    assert_eq!(ledger(), saved, "nothing changed, nothing written");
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
        body: json!({"parentThreadID": parent, "stop": true}),
        labels: vec![],
        state: Some(("working".into(), fake::now())),
        messages: vec![],
        created: fake::now(),
        archived: false,
    }
}

fn halt_tree(amp: &mut Amp, root: &str) -> Value {
    run(amp, "thread_halt", json!({"thread":root,"recursive":true}))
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
fn a_recursive_halt_stops_what_runs_under_a_thread_and_nothing_else() {
    let fake = Fake::start();
    let dir = Dir::new("tree");
    let mut amp = open(&dir.0, &fake, policy());
    let root = started(&mut amp, "a");
    fake.answer(&root, "finished");
    let other = started(&mut amp, "other");
    fake.state().threads.extend([
        child(&root, "T-child"),
        child("T-child", "T-grand"),
        child(&other, "T-stranger"),
    ]);
    fake.answer("T-child", "finished");
    fake.state().page = Some(1);
    let reply = halt_tree(&mut amp, &root);
    assert_eq!(reason(&reply), "done", "{reply}");
    assert_eq!(reply["facts"]["interrupted"], json!(["T-grand"]));
    assert_eq!(interrupts(&fake), ["T-grand"]);
    // A child is no thread of this session's.
    assert_eq!(reason(&halt_tree(&mut amp, "T-child")), "refused");
}

#[test]
fn a_recursive_halt_finds_a_child_that_starts_as_its_parent_is_stopped() {
    let fake = Fake::start();
    let dir = Dir::new("late");
    let mut amp = open(&dir.0, &fake, policy());
    let root = started(&mut amp, "a");
    fake.state().threads.push(child(&root, "T-child"));
    fake.state().late = Some(("T-child".into(), child("T-child", "T-late")));
    let reply = halt_tree(&mut amp, &root);
    assert_eq!(reason(&reply), "done", "{reply}");
    assert_eq!(interrupts(&fake), [&root, "T-child", "T-late"]);
}

#[test]
fn a_recursive_halt_goes_on_past_what_fails_and_says_what_may_still_run() {
    let fake = Fake::start();
    let dir = Dir::new("partly");
    let mut amp = open(&dir.0, &fake, policy());
    let root = started(&mut amp, "a");
    fake.state()
        .threads
        .extend([child(&root, "T-a"), child(&root, "T-b")]);
    // The root cannot be read, and one child's interrupt has no answer: that one is not sent again.
    fake.fail("GET /metadata", Trouble::Status(400, "not now".into()));
    fake.fail("POST /T-a/interrupt", Trouble::Lost);
    let reply = halt_tree(&mut amp, &root);
    assert_eq!(reason(&reply), "changed", "{reply}");
    assert_eq!(interrupts(&fake), [&root, "T-b", "T-a"]);
    assert_eq!(reply["facts"]["interrupted"], json!(["T-b", root]));
    assert!(reply["facts"]["failed"]["T-a"].is_string(), "{reply}");

    // A running thread whose parent is not listed and cannot be looked up may be one of them.
    fake.state().threads.push(child("T-unlisted", "T-c"));
    for _ in 0..2 {
        for _ in 0..3 {
            fake.fail(
                "GET /T-unlisted/metadata",
                Trouble::Status(503, "busy".into()),
            );
        }
    }
    let reply = halt_tree(&mut amp, &root);
    assert_eq!(reason(&reply), "changed", "{reply}");
    assert!(!interrupts(&fake).contains(&"T-c".to_owned()));
}

#[test]
fn an_interrupt_before_the_agent_said_anything_settles_the_thread_once_it_reports_idle_again() {
    let fake = Fake::start();
    let dir = Dir::new("silent");
    let mut amp = open(&dir.0, &fake, policy());
    let root = started(&mut amp, "a");
    fake.answer(&root, "done");
    run(&mut amp, "thread_wait", json!({}));
    send(&mut amp, &root, "again");
    run(&mut amp, "thread_halt", json!({"thread": root}));
    // Still the report of the turn before.
    let reply = run(&mut amp, "thread_wait", json!({"timeout_ms": 1000}));
    assert_eq!(reason(&reply), "bound", "{reply}");
    fake.report(&root, "idle", &fake::now());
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
    let fake = Fake::start();
    let dir = Dir::new("manual");
    let mut amp = open(&dir.0, &fake, policy());
    let root = started(&mut amp, "a");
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
    assert_eq!(reply["facts"]["threads"][0]["external_prompt"], true);
    assert_eq!(reply["facts"]["threads"][0]["state"]["value"], "pending");
}

#[test]
fn a_failed_interrupt_does_not_consume_an_approval_notification() {
    let fake = Fake::start();
    let dir = Dir::new("told");
    let mut amp = open(&dir.0, &fake, policy());
    let root = started(&mut amp, "a");
    fake.report(&root, "awaiting_approval", &fake::now());
    fake.fail("POST /interrupt", Trouble::Status(500, "lost".into()));
    assert_eq!(
        reason(&run(&mut amp, "thread_halt", json!({"thread":root}))),
        "error"
    );
    let reply = run(&mut amp, "thread_wait", json!({"timeout_ms":1000}));
    assert_eq!(reason(&reply), "changed", "{reply}");
    assert!(view(&reply).contains("approve at"));
}

#[test]
fn an_empty_assistant_placeholder_does_not_complete_a_turn() {
    let fake = Fake::start();
    let dir = Dir::new("empty-answer");
    let mut amp = open(&dir.0, &fake, policy());
    let root = started(&mut amp, "a");
    fake.answer(&root, "Working on it");
    fake.state().threads[0]
        .messages
        .push(json!({"role":"assistant","content":[]}));
    let reply = run(&mut amp, "thread_read", json!({"thread":root}));
    assert_eq!(reply["facts"]["settled"], false, "{reply}");
}

#[test]
fn the_page_limit_cannot_turn_an_old_answer_into_the_latest_one() {
    let fake = Fake::start();
    let dir = Dir::new("history-cap");
    let mut amp = open(&dir.0, &fake, policy());
    let root = started(&mut amp, "a");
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
fn disappearance_during_an_interrupt_releases_the_concurrent_slot() {
    let fake = Fake::start();
    let dir = Dir::new("halt-gone");
    let mut amp = open(&dir.0, &fake, policy());
    let root = started(&mut amp, "a");
    fake.fail("POST /interrupt", Trouble::Status(404, "gone".into()));
    let reply = run(&mut amp, "thread_halt", json!({"thread":root}));
    assert_eq!(reply["facts"]["settled"], true, "{reply}");
    assert_eq!(reply["facts"]["state"]["value"], "gone");
}

#[test]
fn follow_ups_steer_by_default_and_queue_only_on_request() {
    let fake = Fake::start();
    let dir = Dir::new("queue");
    let mut amp = open(&dir.0, &fake, policy());
    let root = started(&mut amp, "a");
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
    let fake = Fake::start();
    let dir = Dir::new("queue-approval");
    let mut amp = open(&dir.0, &fake, policy());
    let root = started(&mut amp, "a");
    run(
        &mut amp,
        "thread_send",
        json!({"thread": root, "queue":true, "text":"later"}),
    );
    fake.state().threads[0].messages.pop();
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
}

#[test]
fn a_steer_overtaking_a_queue_keeps_ownership_and_send_numbers_after_recovery() {
    let fake = Fake::start();
    let dir = Dir::new("overtake");
    let mut amp = open(&dir.0, &fake, policy());
    let root = started(&mut amp, "a");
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
    let mut amp = open(&dir.0, &fake, policy());
    fake.state().threads[0].messages.push(queued);
    fake.answer(&root, "queued answer");
    let reply = run(&mut amp, "thread_read", json!({"thread":root}));
    assert!(view(&reply).contains("queued answer"), "{reply}");
    assert!(reply["facts"]["external_prompt"].is_null(), "{reply}");
    std::fs::remove_file(dir.0.join("ledger.json")).unwrap();
    let mut amp = open(&dir.0, &fake, policy());
    assert_eq!(started(&mut amp, "a"), root);
    let before = fake.messages(&root).len();
    send(&mut amp, &root, "now");
    assert_eq!(fake.messages(&root).len(), before + 1);
}

#[test]
fn a_long_history_cannot_swallow_a_siblings_answer_in_either_order() {
    let fake = Fake::start();
    let dir = Dir::new("long-sibling");
    let mut amp = open(&dir.0, &fake, policy());
    let long = started(&mut amp, "long");
    let short = started(&mut amp, "short");
    fake.state().page = Some(1);
    fake.state().threads[0]
        .messages
        .resize(41, json!({"role":"user","content":"still going"}));
    fake.report(&long, "idle", &fake::now());
    for order in [json!([long, short]), json!([short, long])] {
        send(&mut amp, &short, "answer");
        fake.answer(&short, "ready");
        let reply = run(
            &mut amp,
            "thread_wait",
            json!({"threads":order,"timeout_ms":3000}),
        );
        assert_eq!(reason(&reply), "done", "{reply}");
        assert!(view(&reply).contains("ready"), "{reply}");
        assert!(
            reply["trace"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["event"] == "history limit" && e["text"] == long)
        );
    }
}

#[test]
fn a_deep_running_child_is_reached_through_idle_parents() {
    let fake = Fake::start();
    let dir = Dir::new("deep");
    let mut amp = open(&dir.0, &fake, policy());
    let root = started(&mut amp, "a");
    let mut parent = root.clone();
    for n in 0..17 {
        let id = format!("T-{n}");
        let mut node = child(&parent, &id);
        if n < 16 {
            node.state = Some(("idle".into(), fake::now()));
        }
        fake.state().threads.push(node);
        parent = id;
    }
    halt_tree(&mut amp, &root);
    assert_eq!(interrupts(&fake), [root, parent]);
}

#[test]
fn an_unreadable_parent_remains_unresolved_when_the_child_leaves_the_list() {
    let fake = Fake::start();
    let dir = Dir::new("unresolved");
    let mut amp = open(&dir.0, &fake, policy());
    let root = started(&mut amp, "a");
    fake.fail(
        "GET /user/threads",
        Trouble::Page(json!({"threads":[{"id":"T-child","parentThreadID":"T-hidden"}]})),
    );
    fake.fail(
        "GET /T-hidden/metadata",
        Trouble::Status(403, "private".into()),
    );
    let reply = halt_tree(&mut amp, &root);
    assert_eq!(reason(&reply), "changed", "{reply}");
    assert!(
        reply["facts"]["unresolved"]["T-child"]
            .as_str()
            .unwrap()
            .contains("T-hidden")
    );
    assert_eq!(interrupts(&fake), [root]);
}

#[test]
fn a_bad_second_page_does_not_discard_the_children_already_found() {
    let fake = Fake::start();
    let dir = Dir::new("bad-page");
    let mut amp = open(&dir.0, &fake, policy());
    let root = started(&mut amp, "a");
    fake.state().threads.push(child(&root, "T-child"));
    for _ in 0..2 {
        fake.fail(
            "GET /user/threads",
            Trouble::Page(
                json!({"threads":[{"id":"T-child","parentThreadID":root}],"nextCursor":"c1"}),
            ),
        );
        fake.fail("GET /user/threads", Trouble::Page(json!({})));
    }
    let reply = halt_tree(&mut amp, &root);
    assert_eq!(reason(&reply), "changed", "{reply}");
    assert_eq!(interrupts(&fake), [root, "T-child".to_owned()]);
}

#[test]
fn a_gone_root_still_has_live_children() {
    let fake = Fake::start();
    let dir = Dir::new("gone-root");
    let mut amp = open(&dir.0, &fake, policy());
    let root = started(&mut amp, "a");
    fake.state().threads.clear();
    fake.state().threads.push(child(&root, "T-child"));
    let reply = halt_tree(&mut amp, &root);
    assert_eq!(reason(&reply), "changed");
    assert_eq!(interrupts(&fake), ["T-child"]);
}

#[test]
fn an_interrupt_cannot_settle_an_undelivered_queue() {
    let fake = Fake::start();
    let dir = Dir::new("queued-halt");
    let mut amp = open(&dir.0, &fake, policy());
    let root = started(&mut amp, "a");
    fake.report(&root, "working", "2020-01-01T00:00:00Z");
    run(
        &mut amp,
        "thread_send",
        json!({"thread":root,"queue":true,"text":"later"}),
    );
    let queued = fake.state().threads[0].messages.pop().unwrap();
    run(&mut amp, "thread_halt", json!({"thread":root}));
    fake.report(&root, "idle", &fake::now());
    let interim = run(&mut amp, "thread_read", json!({"thread":root}));
    assert_eq!(interim["facts"]["settled"], false, "{interim}");
    fake.state().threads[0].messages.push(queued);
    fake.answer(&root, "queued answer");
    let reply = run(&mut amp, "thread_wait", json!({"timeout_ms":1000}));
    assert!(view(&reply).ends_with("queued answer"), "{reply}");
}

#[test]
fn a_silent_interruption_can_settle_even_when_the_initial_lookup_fails() {
    let fake = Fake::start();
    let dir = Dir::new("silent-lookup");
    let mut amp = open(&dir.0, &fake, policy());
    let root = started(&mut amp, "a");
    fake.fail("GET /metadata", Trouble::Status(400, "cannot read".into()));
    run(&mut amp, "thread_halt", json!({"thread":root}));
    fake.report(&root, "idle", &fake::now());
    let reply = run(&mut amp, "thread_wait", json!({"timeout_ms":1000}));
    assert_eq!(
        reply["facts"]["threads"][0]["state"]["value"],
        "interrupted"
    );
}

#[test]
fn a_stale_idle_report_cannot_confirm_undated_text() {
    let fake = Fake::start();
    let dir = Dir::new("undated");
    let mut amp = open(&dir.0, &fake, policy());
    let root = started(&mut amp, "a");
    fake.answer(&root, "part");
    fake.state().threads[0].messages[1]
        .as_object_mut()
        .unwrap()
        .remove("createdAt");
    fake.report(&root, "idle", "2020-01-01T00:00:00Z");
    let reply = run(&mut amp, "thread_read", json!({"thread":root}));
    assert_eq!(reply["facts"]["settled"], false);
    fake.state().threads[0].messages[1]["content"][1]["blockState"] = json!("streaming");
    fake.report(&root, "idle", &fake::now());
    let reply = run(&mut amp, "thread_wait", json!({"timeout_ms":1000}));
    assert_eq!(reply["facts"]["threads"][0]["state"]["value"], "incomplete");
}

#[test]
fn a_sibling_error_does_not_consume_a_ready_answer_in_either_order() {
    let fake = Fake::start();
    let dir = Dir::new("sibling-error");
    let mut amp = open(&dir.0, &fake, policy());
    let a = started(&mut amp, "a");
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
fn a_failed_turn_can_end_before_the_send_acknowledgement_arrives() {
    let fake = Fake::start();
    let dir = Dir::new("slow-ack");
    let mut amp = open(&dir.0, &fake, policy());
    let root = started(&mut amp, "a");
    fake.state().delay = Some(("POST /messages", Duration::from_millis(2100)));
    send(&mut amp, &root, "next");
    let messages = fake.messages(&root);
    fake.report(&root, "error", messages[1]["createdAt"].as_str().unwrap());
    let reply = run(&mut amp, "thread_wait", json!({"timeout_ms":1000}));
    assert_eq!(reason(&reply), "changed", "{reply}");
    assert_eq!(reply["facts"]["threads"][0]["settled"], true);
}

#[test]
fn cyclic_ancestry_does_not_authorize_an_interrupt() {
    let fake = Fake::start();
    let dir = Dir::new("parent-cycle");
    let mut amp = open(&dir.0, &fake, policy());
    let root = started(&mut amp, "a");
    fake.state()
        .threads
        .extend([child("T-b", "T-a"), child("T-a", "T-b")]);
    let reply = halt_tree(&mut amp, &root);
    assert_eq!(reason(&reply), "changed", "{reply}");
    assert_eq!(interrupts(&fake), [root]);
}

#[test]
fn retrying_a_send_after_its_answer_does_not_age_out_the_answer() {
    let fake = Fake::start();
    let dir = Dir::new("retry-answered");
    let mut amp = open(&dir.0, &fake, policy());
    let root = started(&mut amp, "a");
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
    let fake = Fake::start();
    let dir = Dir::new("clock");
    let mut amp = open(&dir.0, &fake, policy());
    let root = started(&mut amp, "a");
    fake.answer_at(&root, "finished", "2025-12-24T00:00:00Z");
    let reply = run(&mut amp, "thread_wait", json!({"timeout_ms":1000}));
    assert_eq!(reason(&reply), "done", "{reply}");
    assert!(view(&reply).ends_with("finished"));
}

#[test]
fn a_missing_queue_cannot_hide_the_running_or_a_later_turn() {
    let fake = Fake::start();
    let dir = Dir::new("missing-queue");
    let mut amp = open(&dir.0, &fake, policy());
    let root = started(&mut amp, "a");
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
    let fake = Fake::start();
    let dir = Dir::new("halt-before-delivery");
    let mut amp = open(&dir.0, &fake, policy());
    let root = started(&mut amp, "a");
    fake.report(&root, "working", "2020-01-01T00:00:00Z");
    send(&mut amp, &root, "next");
    let deferred = fake.state().threads[0].messages.pop().unwrap();
    run(&mut amp, "thread_halt", json!({"thread":root}));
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
fn losing_a_previously_visible_prompt_cannot_settle_it_with_the_previous_answer() {
    let fake = Fake::start();
    let dir = Dir::new("removed-prompt");
    let mut amp = open(&dir.0, &fake, policy());
    let root = started(&mut amp, "a");
    fake.answer(&root, "old answer");
    send(&mut amp, &root, "next");
    run(&mut amp, "thread_read", json!({"thread":root}));
    fake.state().threads[0].messages.pop();
    fake.report(&root, "idle", &fake::now());
    let reply = run(&mut amp, "thread_wait", json!({"timeout_ms":1000}));
    assert_eq!(reason(&reply), "changed", "{reply}");
    assert_eq!(reply["facts"]["threads"][0]["settled"], false);
}

#[test]
fn an_unseen_follow_up_does_not_repeat_the_settled_answer() {
    let fake = Fake::start();
    let dir = Dir::new("unseen-follow-up");
    let mut amp = open(&dir.0, &fake, policy());
    let root = started(&mut amp, "a");
    fake.answer_at(&root, "first answer", "2026-01-01T00:00:01Z");
    let wait = |amp: &mut Amp| run(amp, "thread_wait", json!({"timeout_ms":1000}));
    assert_eq!(reason(&wait(&mut amp)), "done");
    assert_eq!(reason(&send(&mut amp, &root, "again")), "done");
    fake.state().threads[0].messages.pop();
    let reply = wait(&mut amp);
    assert_eq!(reason(&reply), "bound", "{reply}");
    assert!(!view(&reply).contains("first answer"), "{reply}");
}

#[test]
fn a_halt_can_end_a_silent_outside_turn() {
    let fake = Fake::start();
    let dir = Dir::new("halt-outside");
    let mut amp = open(&dir.0, &fake, policy());
    let root = started(&mut amp, "a");
    fake.answer_at(&root, "first answer", "2026-01-01T00:00:01Z");
    let wait = |amp: &mut Amp| run(amp, "thread_wait", json!({"timeout_ms":1000}));
    assert_eq!(reason(&wait(&mut amp)), "done");
    fake.state().threads[0].messages.push(json!({
        "role":"user","content":"outside","createdAt":"2026-01-01T00:00:02Z"
    }));
    fake.report(&root, "working", "2026-01-01T00:00:03Z");
    assert_eq!(
        reason(&run(&mut amp, "thread_halt", json!({"thread":root}))),
        "done"
    );
    fake.report(&root, "idle", "2026-01-01T00:00:04Z");
    let reply = wait(&mut amp);
    assert_eq!(reason(&reply), "changed", "{reply}");
    let thread = &reply["facts"]["threads"][0];
    assert_eq!(thread["state"]["value"], "interrupted");
    assert_eq!(thread["settled"], true);
    assert_eq!(thread["external_prompt"], true);
}

// A queued send older than a minute that Amp has not shown in the transcript.
fn missing_follow_up(dir: &Dir, fake: &Fake) -> (Amp, String, Value) {
    let limited = || json!({"max_concurrent": 1});
    let mut amp = open(&dir.0, fake, limited());
    let root = started(&mut amp, "a");
    let queue = json!({"thread": root, "queue": true, "text": "removed"});
    assert_eq!(reason(&run(&mut amp, "thread_send", queue)), "done");
    let removed = fake.state().threads[0].messages.pop().unwrap();
    let ledger = dir.0.join("ledger.json");
    let mut kept: Value = serde_json::from_slice(&std::fs::read(&ledger).unwrap()).unwrap();
    kept["threads"][0]["sent"] = json!(1);
    std::fs::write(&ledger, kept.to_string()).unwrap();
    (open(&dir.0, fake, limited()), root, removed)
}

#[test]
fn a_follow_up_missing_for_a_minute_frees_its_thread() {
    let fake = Fake::start();
    let dir = Dir::new("lost-follow-up");
    let (mut amp, root, _) = missing_follow_up(&dir, &fake);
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
    // The next follow-up is not held up by it, and the thread's slot is free.
    send(&mut amp, &root, "next");
    fake.answer(&root, "next answer");
    let reply = wait(&mut amp);
    assert_eq!(reason(&reply), "done", "{reply}");
    assert!(view(&reply).ends_with("next answer"), "{reply}");
    assert_eq!(reason(&start(&mut amp, "b")), "done");
}

#[test]
fn an_expired_follow_up_survives_a_restart_until_a_late_delivery() {
    let fake = Fake::start();
    let dir = Dir::new("expired-restart");
    let (mut amp, root, removed) = missing_follow_up(&dir, &fake);
    fake.answer_at(&root, "old answer", "2026-01-01T00:00:01Z");
    let wait = run(&mut amp, "thread_wait", json!({"timeout_ms":1000}));
    assert_eq!(wait["facts"]["threads"][0]["state"]["value"], "undelivered");

    let mut amp = open(&dir.0, &fake, json!({"max_concurrent":1}));
    let read = run(&mut amp, "thread_read", json!({"thread":root}));
    assert_eq!(reason(&read), "changed", "{read}");
    assert_eq!(read["facts"]["state"]["value"], "undelivered");
    assert!(view(&read).ends_with("old answer"));

    fake.state().threads[0].messages.push(removed);
    fake.answer(&root, "late answer");
    let read = run(&mut amp, "thread_read", json!({"thread":root}));
    assert_eq!(reason(&read), "done", "{read}");
    assert_eq!(read["facts"]["external_prompt"], true);
    assert!(view(&read).ends_with("late answer"));
}

#[test]
fn reading_a_silent_turn_after_expiry_does_not_reclaim_its_slot() {
    let fake = Fake::start();
    let dir = Dir::new("expired-silent");
    let (mut amp, root, _) = missing_follow_up(&dir, &fake);
    fake.report(&root, "idle", "2026-01-01T00:00:01Z");
    for _ in 0..2 {
        let reply = run(&mut amp, "thread_read", json!({"thread":root}));
        assert_eq!(reply["facts"]["settled"], true, "{reply}");
    }
    assert_eq!(reason(&start(&mut amp, "b")), "done");
}

#[test]
fn a_follow_up_expires_after_failure_but_never_during_approval() {
    let fake = Fake::start();
    let dir = Dir::new("expired-error");
    let (mut amp, root, _) = missing_follow_up(&dir, &fake);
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
