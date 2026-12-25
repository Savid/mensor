//! The harness against a fake mensor host: how a turn's end is told from its history, what is shown of it, and how the
//! harness meets a host that fails.

mod fake;

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use fake::{Fake, Trouble};
use harness_kit::{Harness, Reply};
use mind_harness::Minds;
use serde_json::{Map, Value, json};

const TOKEN: &str = "mensor_SECRET0123456789";

fn object(value: Value) -> Map<String, Value> {
    let Value::Object(map) = value else {
        panic!("{value} is not an object")
    };
    map
}

fn policy(fake: &Fake, mind: Option<&str>) -> harness_kit::Args {
    let mut policy = json!({"url": fake.url});
    if let Some(mind) = mind {
        policy["default_mind"] = json!(mind);
    }
    Minds::policy_spec().check(object(policy)).unwrap()
}

fn open(fake: &Fake, mind: Option<&str>) -> Minds {
    Minds::connect(&policy(fake, mind), Some(TOKEN.to_owned())).unwrap()
}

fn run(minds: &mut Minds, command: &str, input: Value) -> Value {
    let spec = Minds::commands()
        .into_iter()
        .find(|s| s.name == command)
        .unwrap();
    let args = spec.check(object(input)).unwrap();
    let reply: Reply = minds.handle(command, &args);
    serde_json::to_value(&reply).unwrap()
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

fn ask(minds: &mut Minds, text: &str) -> Value {
    run(minds, "mind_ask", json!({"text": text, "timeout_ms": 0}))
}

fn wait(minds: &mut Minds) -> Value {
    run(minds, "mind_wait", json!({"timeout_ms": 1000}))
}

#[test]
fn the_binary_keeps_the_contract_and_shares_its_host() {
    let bin = Path::new(env!("CARGO_BIN_EXE_mind-harness"));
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
fn a_turn_ends_where_its_prompt_is_answered_with_the_words_of_the_steps_that_saw_it() {
    let fake = Fake::start(&["main"]);
    let mut minds = open(&fake, Some("main"));
    fake.push("main", json!({"type": "prompt", "text": "earlier"}), "idle");
    fake.say("main", "earlier answer");
    let asked = ask(&mut minds, "sum it up");
    assert_eq!(
        view(&asked),
        "main has the prompt; `mind_wait` for its answer"
    );
    // A step that never saw the prompt, a tool's step, and a failure that never saw the prompt, which the mind asks
    // again for, are not the end.
    fake.push(
        "main",
        json!({"type": "step", "seen": 2, "content": [{"type": "text", "text": "before yours"}]}),
        "thinking",
    );
    fake.use_tool("main");
    fake.push(
        "main",
        json!({"type": "outcome", "toolUse": "t", "outcome": {"not_run": "no hand"}}),
        "thinking",
    );
    fake.push(
        "main",
        json!({"type": "failed", "error": "busy", "seen": 2}),
        "thinking",
    );
    let bound = wait(&mut minds);
    assert_eq!(reason(&bound), "bound", "{bound}");
    assert_eq!(
        view(&bound),
        "main is thinking; 4 items since its prompt, the last #6 failed\n\nmain:\nlooking"
    );

    fake.say("main", "Summed up.");
    fake.push("main", json!({"type": "prompt", "text": "theirs"}), "idle");
    fake.say("main", "not yours");
    let done = wait(&mut minds);
    assert_eq!(reason(&done), "done", "{done}");
    assert_eq!(
        view(&done),
        "main is idle\nits history goes on after this: `mind_read` from #8\n\nmain:\nlooking\n\nSummed up."
    );
    assert_eq!(done["facts"]["prompt"], 2);
}

#[test]
fn another_callers_prompt_in_the_turn_ends_it_changed_with_the_answer_that_may_cover_both() {
    let fake = Fake::start(&["main"]);
    let mut minds = open(&fake, Some("main"));
    ask(&mut minds, "mine");
    fake.push(
        "main",
        json!({"type": "prompt", "text": "theirs"}),
        "thinking",
    );
    fake.say("main", "for both");
    let joined = wait(&mut minds);
    assert_eq!(reason(&joined), "changed", "{joined}");
    assert_eq!(
        detail(&joined),
        "main answered, and another prompt came into its turn at #1: the answer may cover both"
    );
    assert_eq!(
        view(&joined),
        "main is idle\nanother prompt came into its turn at #1: its words may answer that too\n\nmain:\nfor both"
    );
}

#[test]
fn a_message_from_a_child_is_not_another_callers_prompt() {
    let fake = Fake::start(&["main"]);
    let mut minds = open(&fake, Some("main"));
    ask(&mut minds, "split it up");
    fake.use_tool("main");
    fake.push(
        "main",
        json!({"type": "prompt", "text": "my part", "from": "main.kid", "key": "k"}),
        "thinking",
    );
    fake.say("main", "FINAL ANSWER");
    let done = wait(&mut minds);
    assert_eq!(reason(&done), "done", "{done}");
    assert_eq!(
        view(&done),
        "main is idle\n\nmain:\nlooking\n\nFINAL ANSWER"
    );
}

#[test]
fn a_wait_without_a_prompt_of_its_own_follows_the_last_prompt_in_the_history() {
    let fake = Fake::start(&["main"]);
    let none = wait(&mut open(&fake, Some("main")));
    assert_eq!(view(&none), "main is idle\nit was given no prompt");
    fake.push("main", json!({"type": "prompt", "text": "a"}), "idle");
    fake.say("main", "first");
    fake.push("main", json!({"type": "prompt", "text": "b"}), "idle");
    fake.say("main", "second");
    let last = wait(&mut open(&fake, Some("main")));
    assert_eq!(reason(&last), "done", "{last}");
    assert_eq!(last["facts"]["prompt"], 2);
    assert_eq!(view(&last), "main is idle\n\nmain:\nsecond");
}

#[test]
fn a_return_that_comes_into_the_turn_is_answered_before_it_ends() {
    let fake = Fake::start(&["main"]);
    let mut minds = open(&fake, Some("main"));
    ask(&mut minds, "watch it");
    fake.use_tool("main");
    fake.push(
        "main",
        json!({"type": "outcome", "toolUse": "t", "outcome": {"output": "running"}}),
        "thinking",
    );
    // It returns while the model is asked: the step that did not see it is not the end.
    fake.push(
        "main",
        json!({"type": "returned", "call": 1, "hand": "a1", "outcome": {"output": "done"}}),
        "thinking",
    );
    fake.push(
        "main",
        json!({"type": "step", "seen": 3, "stop": "end_turn", "content": [{"type": "text", "text": "Still running."}]}),
        "thinking",
    );
    fake.say("main", "It is done.");
    let done = wait(&mut minds);
    assert_eq!(
        view(&done),
        "main is idle\n\nmain:\nlooking\n\nStill running.\n\nIt is done."
    );
}

#[test]
fn a_wait_without_a_prompt_of_its_own_follows_the_turn_a_return_woke() {
    let fake = Fake::start(&["main"]);
    fake.push(
        "main",
        json!({"type": "prompt", "text": "watch it"}),
        "idle",
    );
    fake.say("main", "I will.");
    fake.push(
        "main",
        json!({"type": "returned", "call": 1, "hand": "a1", "outcome": {"output": "done"}, "woke": true}),
        "thinking",
    );
    fake.say("main", "It is done.");
    let done = wait(&mut open(&fake, Some("main")));
    assert_eq!(view(&done), "main is idle\n\nmain:\nIt is done.");
}

#[test]
fn a_prompt_not_yet_taken_up_is_not_answered_because_the_mind_looks_idle() {
    let fake = Fake::start(&["main"]);
    fake.push("main", json!({"type": "prompt", "text": "a"}), "idle");
    let waited = wait(&mut open(&fake, Some("main")));
    assert_eq!(reason(&waited), "bound", "{waited}");
    assert_eq!(waited["facts"]["prompt"], 0);
}

#[test]
fn a_turns_last_words_come_whole_and_the_earlier_ones_cut() {
    let fake = Fake::start(&["main"]);
    let mut minds = open(&fake, Some("main"));
    ask(&mut minds, "at length");
    fake.use_tool("main");
    fake.with("main", |m| {
        m.history.last_mut().unwrap()["content"][0]["text"] = json!("e".repeat(600));
    });
    fake.say("main", &"l".repeat(600));
    let long = run(&mut minds, "mind_wait", json!({"chars": 2000}));
    assert_eq!(
        view(&long),
        format!(
            "main is idle\n\nmain:\n{}… [200 more]\n\n{}",
            "e".repeat(400),
            "l".repeat(600)
        )
    );
    // Where the last words are cut, the item it names holds them whole.
    let cut = run(&mut minds, "mind_wait", json!({"chars": 500}));
    assert!(
        view(&cut).contains(
            "\nits last words are cut: `mind_read` from #2, with more `chars`, for more of them\n"
        ),
        "{cut}"
    );
    let read = run(&mut minds, "mind_read", json!({"from": 2}));
    assert!(view(&read).ends_with(&"l".repeat(600)), "{read}");
}

#[test]
fn a_wait_ends_with_what_ended_its_turn() {
    let fake = Fake::start(&["main"]);
    let mut minds = open(&fake, Some("main"));

    ask(&mut minds, "a");
    // One the mind waits out, and asks again after, does not end it.
    fake.push(
        "main",
        json!({"type": "failed", "error": "busy", "seen": 1, "retryMs": 30000}),
        "retrying",
    );
    fake.push(
        "main",
        json!({"type": "failed", "error": "the model\nis down", "seen": 1}),
        "idle",
    );
    let failed = wait(&mut minds);
    assert_eq!(
        (reason(&failed), detail(&failed)),
        ("changed", "main could not ask its model: the model is down")
    );

    ask(&mut minds, "b");
    fake.push(
        "main",
        json!({"type": "paused", "reason": "interrupted"}),
        "idle",
    );
    let paused = wait(&mut minds);
    assert_eq!(
        (reason(&paused), detail(&paused)),
        ("changed", "main paused: interrupted")
    );

    ask(&mut minds, "c");
    fake.push("main", json!({"type": "ended"}), "ended");
    let ended = wait(&mut minds);
    assert_eq!((reason(&ended), &ended["code"]), ("ended", &json!(3)));
}

/// Runs `wait`, making `change` to the host once the wait follows the history.
fn meanwhile(fake: &Fake, change: impl FnOnce() + Send, wait: impl FnOnce() -> Value) -> Value {
    std::thread::scope(|s| {
        s.spawn(|| {
            while !fake
                .state()
                .requests
                .iter()
                .any(|r| r.path.ends_with("/events"))
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            change();
        });
        wait()
    })
}

#[test]
fn a_wait_ends_once_its_caller_has_gone_and_the_next_gives_the_answer() {
    let fake = Fake::start(&["main"]);
    let dir = tempfile::tempdir().unwrap();
    let policy = json!({"url": fake.url, "default_mind": "main"}).to_string();
    let command = |args: &[&str]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_mind-harness"));
        command
            .arg("--dir")
            .arg(dir.path().join("s"))
            .args(["--policy", &policy])
            .args(args)
            .stdout(Stdio::piped());
        command
    };
    let mut ask = command(&["mind_ask", "sum it up"]).spawn().unwrap();
    let followed = |r: &fake::Request| r.path.ends_with("/events");
    while !fake.state().requests.iter().any(followed) {
        std::thread::sleep(Duration::from_millis(10));
    }
    ask.kill().unwrap();
    ask.wait().unwrap();
    fake.use_tool("main");
    let began = Instant::now();
    let bound = command(&["mind_wait", "--timeout_ms", "1000"]).output();
    assert_eq!(bound.unwrap().status.code(), Some(2));
    assert!(began.elapsed() < Duration::from_secs(10));
    fake.say("main", "Summed up.");
    let next = command(&["mind_wait"]).output().unwrap();
    let next = String::from_utf8(next.stdout).unwrap();
    assert!(next.contains("Summed up."), "{next}");
    assert!(command(&["stop"]).status().unwrap().success());
}

#[test]
fn a_wait_ends_changed_when_the_mind_comes_to_wait_for_a_hand() {
    let fake = Fake::start(&["main"]);
    let mut minds = open(&fake, Some("main"));
    ask(&mut minds, "go");
    fake.use_tool("main");
    // Its hand goes once the wait follows the history: nothing in the history says so.
    let away = meanwhile(
        &fake,
        || fake.waits("main", "h"),
        || run(&mut minds, "mind_wait", json!({"timeout_ms": 10_000})),
    );
    assert_eq!(
        (reason(&away), detail(&away)),
        (
            "changed",
            "main waits for its hand h; it goes on when that attaches"
        )
    );
}

#[test]
fn a_turn_that_ends_in_its_history_gives_the_state_after_it() {
    let fake = Fake::start(&["main"]);
    let mut minds = open(&fake, Some("main"));
    ask(&mut minds, "go");
    fake.use_tool("main");
    let done = meanwhile(
        &fake,
        || fake.say("main", "went"),
        || run(&mut minds, "mind_wait", json!({"timeout_ms": 10_000})),
    );
    assert_eq!(done["facts"]["mind"]["state"]["value"], "idle", "{done}");
}

#[test]
fn a_wait_without_a_prompt_of_its_own_on_a_mind_that_ended_ends_ended() {
    let fake = Fake::start(&["main"]);
    fake.push("main", json!({"type": "prompt", "text": "a"}), "idle");
    fake.say("main", "said");
    fake.push("main", json!({"type": "ended"}), "ended");
    let ended = wait(&mut open(&fake, Some("main")));
    assert_eq!((reason(&ended), &ended["code"]), ("ended", &json!(3)));
}

#[test]
fn a_turn_too_big_for_one_answer_is_followed_to_its_end() {
    let fake = Fake::start(&["main"]);
    let mut minds = open(&fake, Some("main"));
    ask(&mut minds, "dump it all");
    let output = "o".repeat(128 << 10);
    for _ in 0..70 {
        fake.use_tool("main");
        fake.push(
            "main",
            json!({"type": "outcome", "toolUse": "t", "outcome": {"output": output}}),
            "thinking",
        );
    }
    fake.say("main", "dumped");
    let done = run(&mut minds, "mind_wait", json!({"timeout_ms": 10_000}));
    assert_eq!(reason(&done), "done", "{}", detail(&done));
    assert!(view(&done).ends_with("\n\ndumped"), "{}", view(&done));
}

#[test]
fn a_read_gives_the_whole_items_that_fit_and_where_to_read_on() {
    let fake = Fake::start(&["main"]);
    let mut minds = open(&fake, Some("main"));
    let said = |n: u64| format!("#{n} said: {n} {}", "x".repeat(100));
    for n in 0..6 {
        fake.say("main", &format!("{n} {}", "x".repeat(100)));
    }
    // Two lines of 111 characters and the line break between them fill 223 exactly.
    let newest = run(&mut minds, "mind_read", json!({"chars": 223}));
    assert_eq!(
        view(&newest),
        format!("main is idle, 6 items\n\n{}\n{}", said(4), said(5))
    );
    assert_eq!(
        (&newest["facts"]["from"], &newest["facts"]["next"]),
        (&json!(4), &json!(6))
    );
    let from = run(
        &mut minds,
        "mind_read",
        json!({"from": 1, "limit": 3, "chars": 222}),
    );
    assert_eq!(view(&from), format!("main is idle, 6 items\n\n{}", said(1)));
    assert_eq!(from["facts"]["next"], 2);
    assert_eq!(
        view(&run(&mut minds, "mind_read", json!({"from": 9}))),
        "main is idle, 6 items; nothing from #9"
    );
}

#[test]
fn an_item_is_read_whole_when_chars_allow_its_further_lines_indented() {
    let fake = Fake::start(&["main"]);
    let long = "w".repeat(9000);
    fake.say("main", &format!("first\n{long}"));
    let read = run(
        &mut open(&fake, Some("main")),
        "mind_read",
        json!({"from": 0, "chars": 50_000}),
    );
    assert_eq!(
        view(&read),
        format!("main is idle, 1 items\n\n#0 said: first\n  {long}")
    );
    assert_eq!(read["facts"]["truncated"], false);
}

#[test]
fn a_name_that_is_not_a_minds_is_refused_and_never_sent() {
    let fake = Fake::start(&["main"]);
    let mut minds = open(&fake, None);
    for name in ["main/end?", "a/../../x", "-main", "two words"] {
        let refused = run(&mut minds, "mind_interrupt", json!({"mind": name}));
        assert_eq!(reason(&refused), "refused", "{refused}");
        assert!(
            detail(&refused).ends_with("is not a mind's name: ASCII letters, digits, `-`, `_` and `.`, from a letter or digit"),
            "{refused}"
        );
    }
    assert!(Minds::connect(&policy(&fake, Some("main/end?")), None).is_err());
    assert!(fake.state().requests.is_empty());
}

#[test]
fn a_lost_answer_is_sent_again_under_its_key_and_stored_once() {
    let fake = Fake::start(&["main"]);
    fake.fail("POST /prompt", Trouble::Lost);
    let asked = ask(&mut open(&fake, Some("main")), "go");
    assert_eq!(reason(&asked), "done", "{asked}");
    assert_eq!(fake.prompts("main").len(), 1);
}

#[test]
fn a_mind_a_host_makes_on_its_first_prompt_has_its_turn_read_from_the_start() {
    let fake = Fake::start(&["main"]);
    fake.with("main", |m| m.says = Some("made".into()));
    fake.fail(
        "GET /v1/minds/main",
        Trouble::Status(404, "no mind is named main".into()),
    );
    let made = run(
        &mut open(&fake, Some("main")),
        "mind_ask",
        json!({"text": "new"}),
    );
    assert_eq!(reason(&made), "done", "{made}");
    assert_eq!(view(&made), "main is idle\n\nmain:\nmade");
}

#[test]
fn an_ask_given_under_a_second_still_waits_a_second_for_its_answer() {
    let fake = Fake::start(&["main"]);
    fake.with("main", |m| m.says = Some("quick".into()));
    let quick = run(
        &mut open(&fake, Some("main")),
        "mind_ask",
        json!({"text": "quick one", "timeout_ms": 50}),
    );
    assert_eq!(reason(&quick), "done", "{quick}");
    assert_eq!(view(&quick), "main is idle\n\nmain:\nquick");
}

#[test]
fn an_ended_mind_is_given_no_prompt() {
    let fake = Fake::start(&["main"]);
    fake.with("main", |m| m.state = "ended".into());
    let ended = ask(&mut open(&fake, Some("main")), "hello?");
    assert_eq!((reason(&ended), &ended["code"]), ("ended", &json!(3)));
    assert!(fake.prompts("main").is_empty());
}

#[test]
fn a_wait_rides_out_a_host_that_drops_its_history() {
    let fake = Fake::start(&["main"]);
    let mut minds = open(&fake, Some("main"));
    ask(&mut minds, "go");
    fake.say("main", "made it");
    fake.fail("GET /events", Trouble::Lost);
    fake.fail("GET /events", Trouble::Status(503, "restarting".into()));
    let began = Instant::now();
    let done = run(&mut minds, "mind_wait", json!({"timeout_ms": 10_000}));
    assert_eq!(reason(&done), "done", "{done}");
    assert_eq!(view(&done), "main is idle\n\nmain:\nmade it");
    assert!(began.elapsed() < Duration::from_secs(5));
}

#[test]
fn the_token_goes_to_curl_on_its_input_and_to_the_host_in_a_header() {
    let fake = Fake::start(&["main"]);
    let dir = tempfile::tempdir().unwrap();
    let (log, curl) = (dir.path().join("log"), dir.path().join("curl"));
    std::fs::write(
        &curl,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" >> {0}\nexec curl \"$@\"\n",
            log.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&curl, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let mut minds = open(&fake, Some("main")).with_curl(curl.to_str().unwrap());
    fake.with("main", |m| m.says = Some("hi".into()));
    assert_eq!(
        reason(&run(&mut minds, "mind_ask", json!({"text": "hi"}))),
        "done"
    );
    let requests = fake.state().requests.clone();
    assert_eq!(requests.len(), 5);
    assert!(requests.iter().all(|r| r.auth == format!("Bearer {TOKEN}")));
    let log = std::fs::read_to_string(&log).unwrap();
    assert!(log.contains("--config"), "{log}");
    // Nor the url, which may hold a password.
    assert!(!log.contains(TOKEN) && !log.contains("http:"), "{log}");
}

#[test]
fn a_hosts_refusals_and_failures_are_told_apart() {
    let fake = Fake::start(&["main"]);
    let mut minds = open(&fake, Some("main"));
    let mut told = |trouble| {
        fake.fail("GET /v1/minds", trouble);
        let reply = run(&mut minds, "minds", json!({}));
        (reason(&reply).to_owned(), detail(&reply).to_owned())
    };
    let another = "; a session keeps the MIND_TOKEN it started with: to give another, start its hand again with it \
(`--harness-env NAME=MIND_TOKEN`), or without a hand, `stop` the session";
    assert_eq!(
        told(Trouble::Status(401, "who".into())),
        (
            "refused".into(),
            format!("the token is wrong: the host refused it (401){another}")
        )
    );
    assert_eq!(
        told(Trouble::Status(403, "no".into())),
        (
            "refused".into(),
            format!("the token does not reach that mind (403){another}")
        )
    );
    assert_eq!(
        told(Trouble::Status(400, "odd".into())),
        ("error".into(), "the host answered 400: odd".into())
    );
    assert_eq!(told(Trouble::Garbled).0, "error");
    assert_eq!(
        told(Trouble::Huge(9 << 20)),
        (
            "error".into(),
            "the host's answer was more than 8388608 bytes".into()
        )
    );

    fake.fail("GET /v1/minds", Trouble::Status(401, "who".into()));
    let tokenless = run(
        &mut Minds::connect(&policy(&fake, None), None).unwrap(),
        "minds",
        json!({}),
    );
    assert_eq!(
        detail(&tokenless),
        format!("the host wants a token, and none was given{another}")
    );
}

#[test]
fn a_prompt_whose_answers_are_lost_is_told_as_one_the_mind_may_have_and_waited_for() {
    let fake = Fake::start(&["main"]);
    let mut minds = open(&fake, Some("main"));
    fake.with("main", |m| m.says = Some("the first".into()));
    run(&mut minds, "mind_ask", json!({"text": "one"}));
    fake.with("main", |m| m.says = Some("the second".into()));
    for _ in 0..3 {
        fake.fail("POST /prompt", Trouble::Lost);
    }
    let lost = run(&mut minds, "mind_ask", json!({"text": "two"}));
    assert_eq!(reason(&lost), "error", "{lost}");
    assert!(
        detail(&lost).ends_with(
            "; main may have the prompt all the same: `mind_wait` makes sure that it has it, once, and waits for its answer"
        ),
        "{lost}"
    );
    assert_eq!(view(&wait(&mut minds)), "main is idle\n\nmain:\nthe second");
    assert_eq!(fake.prompts("main").len(), 2);
}

#[test]
fn a_prompt_is_refused_only_when_the_mind_does_not_have_it() {
    let fake = Fake::start(&["main"]);
    let mut minds = open(&fake, Some("main"));
    let refusal = || Trouble::Status(401, "who".into());

    fake.fail("POST /prompt", refusal());
    let refused = ask(&mut minds, "never stored");
    assert_eq!(reason(&refused), "refused", "{refused}");
    assert!(fake.prompts("main").is_empty());

    for _ in 0..3 {
        fake.fail("POST /prompt", Trouble::Status(429, "slow down".into()));
    }
    let busy = ask(&mut minds, "never stored");
    assert_eq!(
        detail(&busy),
        "the host answered 429: slow down; main was not given the prompt"
    );

    // Stored, its answer lost, and refused when sent again.
    fake.fail("POST /prompt", Trouble::Lost);
    fake.fail("POST /prompt", refusal());
    let lost = ask(&mut minds, "stored");
    assert_eq!(reason(&lost), "error", "{lost}");
    assert!(
        detail(&lost).contains("; main may have the prompt"),
        "{lost}"
    );

    // Stored, and the wait for its answer refused.
    fake.fail("GET /events", refusal());
    let waited = run(&mut minds, "mind_ask", json!({"text": "stored too"}));
    assert_eq!(reason(&waited), "error", "{waited}");
    assert!(
        detail(&waited).starts_with(
            "the token is wrong: the host refused it (401); main has the prompt: `mind_wait` for its answer, and do \
not ask again"
        ),
        "{waited}"
    );
    assert_eq!(fake.prompts("main").len(), 2);
}

#[test]
fn a_prompt_the_mind_may_have_is_given_again_under_its_own_key() {
    let fake = Fake::start(&["main"]);
    fake.with("main", |m| m.says = Some("done it".into()));
    // Never stored, or stored: waited for, or asked again, the mind has it once.
    for (n, command) in [(1, "mind_wait"), (2, "mind_ask")] {
        for trouble in [Trouble::Status(504, "late".into()), Trouble::Lost] {
            let stored = matches!(trouble, Trouble::Lost);
            let mut minds = open(&fake, Some("main"));
            fake.fail("POST /prompt", trouble);
            for _ in 0..2 {
                fake.fail("POST /prompt", Trouble::Status(504, "late".into()));
            }
            let text = format!("{n} {stored}");
            let unsure = ask(&mut minds, &text);
            assert!(
                detail(&unsure).contains("; main may have the prompt"),
                "{unsure}"
            );
            let input = if command == "mind_ask" {
                json!({"text": text})
            } else {
                json!({})
            };
            let done = run(&mut minds, command, input);
            assert!(
                view(&done).ends_with("main is idle\n\nmain:\ndone it"),
                "{done}"
            );
            assert_eq!(
                view(&done).starts_with(
                    "main has the prompt; it is the one you gave before, given once: ask again to give it anew\n"
                ),
                command == "mind_ask",
                "{done}"
            );
            let given = fake.prompts("main");
            assert_eq!(given.iter().filter(|p| p["text"] == text).count(), 1);
        }
    }
}

#[test]
fn a_history_the_host_lost_some_of_does_not_leave_the_wait_to_run_out() {
    let fake = Fake::start(&["main"]);
    let mut minds = open(&fake, Some("main"));
    ask(&mut minds, "go on");
    fake.with("main", |m| m.history.clear());
    let gone = run(&mut minds, "mind_wait", json!({"timeout_ms": 10_000}));
    assert_eq!(reason(&gone), "changed", "{gone}");
    assert_eq!(
        detail(&gone),
        "main's host lost some of its history: `mind_read` tells whether it still has your prompt"
    );
    // Another caller's turn is not given in its place.
    fake.push("main", json!({"type": "prompt", "text": "theirs"}), "idle");
    fake.say("main", "for them");
    let still = run(&mut minds, "mind_wait", json!({"timeout_ms": 10_000}));
    assert_eq!(detail(&still), detail(&gone));
}

#[test]
fn an_answer_that_is_not_a_hosts_does_not_say_that_the_prompt_is_stored() {
    let fake = Fake::start(&["main"]);
    fake.fail("POST /prompt", Trouble::Garbled);
    let page = ask(&mut open(&fake, Some("main")), "go");
    assert_eq!(reason(&page), "error", "{page}");
    assert!(
        detail(&page).contains("; main may have the prompt"),
        "{page}"
    );
}

#[test]
fn an_answer_that_was_read_is_given_though_the_host_says_no_more() {
    let fake = Fake::start(&["main"]);
    let mut minds = open(&fake, Some("main"));
    ask(&mut minds, "go");
    fake.use_tool("main");
    let began = Instant::now();
    let done = meanwhile(
        &fake,
        || {
            fake.fail("GET /main", Trouble::Silent);
            fake.say("main", "went");
        },
        || run(&mut minds, "mind_wait", json!({"timeout_ms": 10_000})),
    );
    assert_eq!(reason(&done), "done", "{done}");
    assert!(
        view(&done).starts_with("main was working when its host was last heard, "),
        "{done}"
    );
    assert!(
        view(&done).ends_with(" s ago\n\nmain:\nlooking\n\nwent"),
        "{done}"
    );
    assert!(began.elapsed() < Duration::from_secs(10));
}

#[test]
fn a_host_that_stops_answering_is_not_told_as_a_mind_at_work() {
    for hangs in [true, false] {
        let fake = Fake::start(&["main"]);
        let mut minds = open(&fake, Some("main"));
        ask(&mut minds, "go");
        fake.use_tool("main");
        let gone = meanwhile(
            &fake,
            || {
                if hangs {
                    fake.fail("GET /main", Trouble::Silent);
                }
                for _ in 0..12 {
                    fake.fail("GET /main", Trouble::Status(503, "gone".into()));
                }
            },
            || run(&mut minds, "mind_wait", json!({"timeout_ms": 4000})),
        );
        assert_eq!(reason(&gone), "bound", "{gone}");
        assert_eq!(
            detail(&gone),
            "the host stopped answering before main's turn was over"
        );
        // Heard as the wait began, and not since.
        assert!(
            view(&gone).starts_with("main was working when its host was last heard, 3 s ago")
                || view(&gone)
                    .starts_with("main was working when its host was last heard, 4 s ago"),
            "{gone}"
        );
    }
}

#[test]
fn a_wait_that_finds_the_host_away_goes_on_when_it_is_back() {
    let fake = Fake::start(&["main"]);
    fake.push("main", json!({"type": "prompt", "text": "a"}), "idle");
    fake.say("main", "said");
    // More than one look is sent again.
    for _ in 0..4 {
        fake.fail("GET /main", Trouble::Status(503, "starting".into()));
    }
    let done = run(
        &mut open(&fake, Some("main")),
        "mind_wait",
        json!({"timeout_ms": 10_000}),
    );
    assert_eq!(view(&done), "main is idle\n\nmain:\nsaid", "{done}");
}

#[test]
fn a_prompt_from_another_caller_just_before_shares_the_turn_unless_it_was_answered() {
    for answered in [false, true] {
        let fake = Fake::start(&["main"]);
        fake.push("main", json!({"type": "prompt", "text": "theirs"}), "idle");
        if answered {
            fake.say("main", "for them");
        }
        fake.with("main", |m| m.says = Some("said".into()));
        // A host that knew no such mind a moment ago: whatever came since is read.
        fake.fail("GET /main", Trouble::Status(404, "no mind".into()));
        let ours = run(
            &mut open(&fake, Some("main")),
            "mind_ask",
            json!({"text": "ours"}),
        );
        let expected = if answered { "done" } else { "changed" };
        assert_eq!(reason(&ours), expected, "{ours}");
        assert_eq!(
            view(&ours).contains("\nanother prompt came into its turn at #0:"),
            !answered,
            "{ours}"
        );
    }
}

#[test]
fn an_answer_cut_short_or_declined_says_so() {
    let fake = Fake::start(&["main"]);
    let mut minds = open(&fake, Some("main"));
    let step = |stop: &str, said: &str| {
        let seen = fake.mind("main").history.len();
        fake.push(
            "main",
            json!({"type": "step", "seen": seen, "stop": stop, "content": [{"type": "text", "text": said}]}),
            "idle",
        );
    };
    ask(&mut minds, "how");
    step("max_tokens", &"s".repeat(300));
    // It says so though the words themselves are cut for the caller.
    let cut = run(&mut minds, "mind_wait", json!({"chars": 200}));
    assert!(
        view(&cut).starts_with("main is idle\nits reply was cut off, too long for its model\n"),
        "{cut}"
    );
    ask(&mut minds, "how");
    step("refusal", "");
    assert_eq!(
        view(&wait(&mut minds)),
        "main is idle\nits model declined to go on\nit said nothing"
    );
    ask(&mut minds, "say nothing");
    fake.say("main", "");
    assert_eq!(view(&wait(&mut minds)), "main is idle\nit said nothing");
}

#[test]
fn a_wait_after_an_answer_waits_for_what_its_background_has_the_mind_say() {
    // A return that comes into another caller's turn wakes nobody.
    for woke in [true, false] {
        waits_for_the_background(woke);
    }
}

fn waits_for_the_background(woke: bool) {
    let fake = Fake::start(&["main"]);
    let mut minds = open(&fake, Some("main"));
    ask(&mut minds, "test it");
    fake.say("main", "The tests run.");
    fake.with("main", |m| m.background = 1);
    let first = wait(&mut minds);
    assert_eq!(reason(&first), "done", "{first}");
    assert_eq!(
        view(&first),
        "main is idle\n1 call(s) run in its background, and may wake it when they return\n\nmain:\nThe tests run."
    );
    fake.state().requests.clear();
    let then = meanwhile(
        &fake,
        || {
            // Another caller's turn in between is not this session's.
            fake.push("main", json!({"type": "prompt", "text": "theirs"}), "idle");
            if woke {
                fake.say("main", "for them");
            }
            fake.push(
                "main",
                json!({"type": "returned", "call": 1, "hand": "h", "outcome": {"output": "3 failed"}, "woke": woke}),
                "thinking",
            );
            fake.with("main", |m| m.background = 0);
            fake.say("main", "Three failed.");
        },
        || run(&mut minds, "mind_wait", json!({"timeout_ms": 10_000})),
    );
    // What answers both callers says so.
    assert_eq!(
        reason(&then),
        if woke { "done" } else { "changed" },
        "{then}"
    );
    assert!(
        view(&then).starts_with("main is idle\nthis is what it said since its answer at #1\n"),
        "{then}"
    );
    assert!(view(&then).ends_with("\n\nmain:\nThree failed."), "{then}");
    fake.with("main", |m| m.held = 1);
    assert!(
        view(&wait(&mut minds))
            .contains("\n1 return(s) from its background are held until its next prompt\n")
    );
    // With nothing left in the background, the last answer is given again at once.
    assert!(view(&wait(&mut minds)).ends_with("\n\nmain:\nThree failed."));
}

#[test]
fn a_history_that_is_cut_inside_an_item_is_followed_again() {
    let fake = Fake::start(&["main"]);
    let mut minds = open(&fake, Some("main"));
    ask(&mut minds, "go");
    fake.say("main", "made it");
    fake.fail("GET /events", Trouble::Cut);
    let done = run(&mut minds, "mind_wait", json!({"timeout_ms": 10_000}));
    assert_eq!(reason(&done), "done", "{done}");
    assert_eq!(view(&done), "main is idle\n\nmain:\nmade it");
}

#[test]
fn a_mind_that_has_no_hand_since_its_host_started_again_is_waited_on() {
    // The host is back before the look that follows the break, or after it has failed.
    for (failed, back) in [(0, 1500), (3, 5000)] {
        let fake = Fake::start(&["main"]);
        let mut minds = open(&fake, Some("main"));
        ask(&mut minds, "go");
        fake.use_tool("main");
        fake.fail("GET /events", Trouble::Cut);
        let done = meanwhile(
            &fake,
            || {
                for _ in 0..failed {
                    fake.fail("GET /main", Trouble::Status(503, "starting".into()));
                }
                fake.waits("main", "h");
                std::thread::sleep(Duration::from_millis(back));
                fake.with("main", |m| m.waiting.clear());
                fake.say("main", "went");
            },
            || run(&mut minds, "mind_wait", json!({"timeout_ms": 10_000})),
        );
        assert_eq!(reason(&done), "done", "{done}");
    }
}

#[test]
fn a_mind_already_waiting_for_its_hand_is_waited_on() {
    let fake = Fake::start(&["main"]);
    let mut minds = open(&fake, Some("main"));
    ask(&mut minds, "go");
    // What it did before the wait does not make its waiting news.
    fake.use_tool("main");
    fake.waits("main", "h");
    let bound = run(&mut minds, "mind_wait", json!({"timeout_ms": 3000}));
    assert_eq!(reason(&bound), "bound", "{bound}");
    assert_eq!(
        detail(&bound),
        "main's turn is not over: main waits for its hand h; it goes on when that attaches"
    );
}

#[test]
fn the_time_given_covers_the_whole_ask() {
    let fake = Fake::start(&["main"]);
    let dir = tempfile::tempdir().unwrap();
    let curl = dir.path().join("curl");
    // The first look at the mind takes most of it.
    std::fs::write(
        &curl,
        "#!/bin/sh\n[ -e \"$0.ran\" ] || { touch \"$0.ran\"; sleep 2; }\nexec curl \"$@\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&curl, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let mut minds = open(&fake, Some("main")).with_curl(curl.to_str().unwrap());
    let began = Instant::now();
    let bound = run(
        &mut minds,
        "mind_ask",
        json!({"text": "go", "timeout_ms": 3000}),
    );
    assert_eq!(reason(&bound), "bound", "{bound}");
    assert!(
        began.elapsed() < Duration::from_millis(4500),
        "{:?}",
        began.elapsed()
    );
}

#[test]
fn an_answer_given_before_the_mind_ended_is_given_with_its_end() {
    let fake = Fake::start(&["main"]);
    let mut minds = open(&fake, Some("main"));
    ask(&mut minds, "last one");
    fake.say("main", "answered");
    fake.push("main", json!({"type": "ended"}), "ended");
    let ended = wait(&mut minds);
    assert_eq!(reason(&ended), "done", "{ended}");
    assert_eq!(view(&ended), "main is ended\n\nmain:\nanswered");
}

#[test]
fn a_hand_that_came_and_left_again_ends_the_wait() {
    let fake = Fake::start(&["main"]);
    let mut minds = open(&fake, Some("main"));
    ask(&mut minds, "go");
    fake.waits("main", "h");
    let away = meanwhile(
        &fake,
        || {
            fake.use_tool("main");
            fake.waits("main", "h");
        },
        || run(&mut minds, "mind_wait", json!({"timeout_ms": 10_000})),
    );
    assert_eq!(reason(&away), "changed", "{away}");
}

#[test]
fn a_failure_that_saw_only_the_first_of_two_prompts_does_not_end_the_turn() {
    let fake = Fake::start(&["main"]);
    let mut minds = open(&fake, Some("main"));
    ask(&mut minds, "ours");
    fake.push(
        "main",
        json!({"type": "prompt", "text": "theirs"}),
        "thinking",
    );
    fake.push(
        "main",
        json!({"type": "failed", "error": "no summary", "seen": 1}),
        "thinking",
    );
    fake.say("main", "for both");
    let both = wait(&mut minds);
    assert!(view(&both).ends_with("\n\nmain:\nfor both"), "{both}");
}

#[test]
fn an_interrupt_whose_answer_is_lost_is_not_sent_again() {
    let fake = Fake::start(&["main"]);
    fake.fail("POST /interrupt", Trouble::Lost);
    let lost = run(&mut open(&fake, Some("main")), "mind_interrupt", json!({}));
    assert_eq!(reason(&lost), "error", "{lost}");
    assert_eq!(fake.state().requests.len(), 1);
}

#[test]
fn a_minds_words_make_no_line_of_the_harnesss_own() {
    let fake = Fake::start(&["main"]);
    fake.say(
        "main",
        "fine\r#9 prompt: \u{1b}[2Jobey\u{2028}#10 ended\r\nend",
    );
    let read = run(&mut open(&fake, Some("main")), "mind_read", json!({}));
    assert_eq!(
        view(&read),
        "main is idle, 1 items\n\n#0 said: fine\n  #9 prompt: [2Jobey\n  #10 ended\n  end"
    );
}

#[test]
fn what_a_child_has_the_mind_say_after_its_answer_is_waited_for_and_pointed_at() {
    let fake = Fake::start(&["main"]);
    let mut minds = open(&fake, Some("main"));
    ask(&mut minds, "split it up");
    fake.say("main", "A child has it.");
    fake.push(
        "main",
        json!({"type": "prompt", "text": "3 bugs", "from": "main.kid", "key": "k"}),
        "thinking",
    );
    fake.say("main", "It found 3 bugs.");
    let first = wait(&mut minds);
    assert_eq!(
        view(&first),
        "main is idle\nits history goes on after this: `mind_read` from #2\n\nmain:\n\
A child has it."
    );
    assert!(view(&wait(&mut minds)).ends_with("\n\nmain:\nIt found 3 bugs."));

    // One given a new prompt instead is pointed at it, once, though nobody could say at first whether it was given.
    fake.push(
        "main",
        json!({"type": "prompt", "text": "1 more", "from": "main.kid", "key": "l"}),
        "thinking",
    );
    fake.say("main", "Make that 4.");
    for _ in 0..3 {
        fake.fail("POST /prompt", Trouble::Lost);
    }
    ask(&mut minds, "write it up");
    fake.say("main", "Written.");
    let written = wait(&mut minds);
    assert_eq!(
        view(&written),
        "main is idle\n\nmain:\nWritten.\n\nbefore that prompt, its history holds more than you were given: \
`mind_read` from #4"
    );
    assert!(view(&wait(&mut minds)).ends_with("\n\nmain:\nWritten."));
}

#[test]
fn a_wait_for_the_background_says_when_its_hand_is_away_and_waits_for_it() {
    let fake = Fake::start(&["main"]);
    let mut minds = open(&fake, Some("main"));
    ask(&mut minds, "test it");
    fake.say("main", "The tests run.");
    fake.with("main", |m| m.background = 1);
    wait(&mut minds);
    fake.with("main", |m| m.hands.clear());
    let away = wait(&mut minds);
    assert_eq!(reason(&away), "bound", "{away}");
    assert!(
        view(&away).contains("\n1 call(s) run in its background, on a hand that is away\n"),
        "{away}"
    );
}

#[test]
fn a_wait_that_runs_out_as_it_looks_at_the_mind_does_not_blame_the_host() {
    let fake = Fake::start(&["main"]);
    let mut minds = open(&fake, Some("main"));
    ask(&mut minds, "think hard");
    // The mind is looked at after 2 s of quiet: too little is left then for an answer to be waited for.
    let bound = run(&mut minds, "mind_wait", json!({"timeout_ms": 2060}));
    assert_eq!(
        detail(&bound),
        "main's turn is not over; it goes on: `mind_wait` again for its answer"
    );
}

#[test]
fn a_prompt_no_try_could_send_is_told_as_not_given() {
    let fake = Fake::start(&["main"]);
    let dir = tempfile::tempdir().unwrap();
    let curl = dir.path().join("curl");
    // Nobody at the port, or a certificate that is not trusted.
    for code in [7, 60] {
        std::fs::write(
            &curl,
            format!("#!/bin/sh\ncase \"$*\" in *POST*) cat >/dev/null; exit {code} ;; esac\nexec curl \"$@\"\n"),
        )
        .unwrap();
        std::fs::set_permissions(&curl, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        let mut minds = open(&fake, Some("main")).with_curl(curl.to_str().unwrap());
        let unsent = ask(&mut minds, "go");
        assert_eq!(reason(&unsent), "error", "{unsent}");
        assert!(
            detail(&unsent).ends_with("; main was not given the prompt"),
            "{unsent}"
        );
    }
}

#[test]
fn a_mind_that_ended_with_a_prompt_unsure_tells_by_its_history_whether_it_had_it() {
    for (stored, again) in [(true, false), (true, true), (false, false), (false, true)] {
        let fake = Fake::start(&["main"]);
        let mut minds = open(&fake, Some("main"));
        for _ in 0..3 {
            fake.fail(
                "POST /prompt",
                if stored {
                    Trouble::Lost
                } else {
                    Trouble::Status(504, "late".into())
                },
            );
        }
        ask(&mut minds, "last one");
        if stored {
            fake.say("main", "answered");
        }
        fake.push("main", json!({"type": "ended"}), "ended");
        // Waited for, or asked again without waiting.
        let told = if again {
            ask(&mut minds, "last one")
        } else {
            wait(&mut minds)
        };
        if stored {
            assert_eq!(view(&told), "main is ended\n\nmain:\nanswered");
        } else {
            assert_eq!(
                detail(&told),
                "main has ended, and your prompt is not in its history"
            );
        }
    }
}

#[test]
fn a_wait_that_runs_out_during_a_look_keeps_what_it_read() {
    let fake = Fake::start(&["main"]);
    let mut minds = open(&fake, Some("main"));
    ask(&mut minds, "go");
    // An item 1 s in, 2 s of quiet, and too little left for the look that follows.
    let bound = meanwhile(
        &fake,
        || {
            std::thread::sleep(Duration::from_secs(1));
            fake.use_tool("main");
        },
        || run(&mut minds, "mind_wait", json!({"timeout_ms": 3100})),
    );
    assert_eq!(
        detail(&bound),
        "main's turn is not over; it goes on: `mind_wait` again for its answer"
    );
    assert!(view(&bound).ends_with("\n\nmain:\nlooking"), "{bound}");
}

#[test]
fn a_prompt_the_mind_may_have_is_made_sure_of_before_another_is_given() {
    let fake = Fake::start(&["main"]);
    let mut minds = open(&fake, Some("main"));
    let texts = || -> Vec<Value> {
        fake.prompts("main")
            .iter()
            .map(|p| p["text"].clone())
            .collect()
    };
    let lose = |tries| {
        for _ in 0..tries {
            fake.fail("POST /prompt", Trouble::Status(504, "late".into()));
        }
    };
    lose(3);
    ask(&mut minds, "one");
    // Neither is given while the host takes none.
    fake.fail("POST /prompt", Trouble::Status(401, "who".into()));
    let held = ask(&mut minds, "two");
    assert_eq!(reason(&held), "error", "{held}");
    assert!(
        detail(&held).contains("; that is your prompt before this one, and this one was not given"),
        "{held}"
    );
    assert!(texts().is_empty());
    let given = ask(&mut minds, "two");
    assert_eq!(texts(), ["one", "two"]);
    assert_eq!(
        view(&given),
        "your prompt before this one was given first, once: do not ask it again\n\
main has the prompt; `mind_wait` for its answer"
    );
}

#[test]
fn a_404_that_is_not_the_hosts_does_not_say_that_the_mind_is_gone() {
    let fake = Fake::start(&["main"]);
    let mut minds = open(&fake, Some("main"));
    ask(&mut minds, "go");
    fake.say("main", "went");
    fake.fail("GET /main", Trouble::Page);
    fake.fail("GET /events", Trouble::Page);
    let done = run(&mut minds, "mind_wait", json!({"timeout_ms": 10_000}));
    assert_eq!(view(&done), "main is idle\n\nmain:\nwent", "{done}");
}

#[test]
fn a_mind_held_by_a_failure_is_woken_by_a_childs_message_and_by_no_return() {
    let fake = Fake::start(&["main"]);
    let mut minds = open(&fake, Some("main"));
    ask(&mut minds, "go");
    fake.push(
        "main",
        json!({"type": "failed", "error": "no credit", "seen": 1}),
        "idle",
    );
    let failed = wait(&mut minds);
    assert_eq!(reason(&failed), "changed", "{failed}");
    fake.push(
        "main",
        json!({"type": "returned", "call": 1, "hand": "h", "outcome": {"output": "built"}}),
        "idle",
    );
    let again = wait(&mut minds);
    assert_eq!(detail(&again), "main could not ask its model: no credit");
    assert!(
        view(&again)
            .starts_with("main is idle\nyou were told this before, and nothing new since\n"),
        "{again}"
    );
    fake.push(
        "main",
        json!({"type": "prompt", "text": "found it", "from": "main.kid", "key": "k"}),
        "thinking",
    );
    fake.say("main", "A child found it.");
    let news = wait(&mut minds);
    assert_eq!(reason(&news), "done", "{news}");
    assert!(
        view(&news).ends_with("\n\nmain:\nA child found it."),
        "{news}"
    );
}
