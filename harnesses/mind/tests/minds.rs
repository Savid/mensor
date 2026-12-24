//! The harness against a fake mensor host: how a turn's end is told from its history, what is shown of it, and how the
//! harness meets a host that fails.

mod fake;

use std::path::Path;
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
    assert_eq!(fake.prompts("main")[1]["key"], asked["facts"]["key"]);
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
    assert_eq!(view(&done), "main is idle\n\nmain:\nlooking\n\nSummed up.");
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
            "main is idle\nits words are cut: `mind_read` from #1, with more `chars`, for more of them\n\nmain:\n{}… \
[200 more]\n\n{}",
            "e".repeat(400),
            "l".repeat(600)
        )
    );
    assert_eq!(long["facts"]["said_chars"], 1200);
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
fn a_quiet_wait_blocks_on_the_history_and_asks_nothing_more() {
    let fake = Fake::start(&["main"]);
    let mut minds = open(&fake, Some("main"));
    ask(&mut minds, "think hard");
    let before = fake.state().requests.len();
    let waited = run(&mut minds, "mind_wait", json!({"timeout_ms": 1500}));
    assert_eq!(reason(&waited), "bound", "{waited}");
    let paths: Vec<String> = fake.state().requests[before..]
        .iter()
        .map(|r| r.path.clone())
        .collect();
    assert_eq!(paths, ["/v1/minds/main", "/v1/minds/main/events"]);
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
fn an_interrupt_gives_the_state_after_it() {
    let fake = Fake::start(&["main"]);
    fake.use_tool("main");
    let interrupted = run(&mut open(&fake, Some("main")), "mind_interrupt", json!({}));
    assert_eq!(view(&interrupted), "main is idle after the interrupt");
}

#[test]
fn a_lost_answer_is_sent_again_under_its_key_and_stored_once() {
    let fake = Fake::start(&["main"]);
    fake.fail("POST /prompt", Trouble::Lost);
    let asked = ask(&mut open(&fake, Some("main")), "go");
    assert_eq!(asked["facts"]["stored"], "existing", "{asked}");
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
    assert!(log.contains("--config") && !log.contains(TOKEN), "{log}");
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
    assert_eq!(
        told(Trouble::Status(401, "who".into())),
        (
            "refused".into(),
            "the token is wrong: the host refused it (401)".into()
        )
    );
    assert_eq!(
        told(Trouble::Status(403, "no".into())),
        (
            "refused".into(),
            "the token does not reach that mind (403)".into()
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
        "the host wants a token, and no MIND_TOKEN was given (a hand passes it with `--harness-env \
NAME=MIND_TOKEN`)"
    );
}

#[test]
fn an_answer_cut_short_or_declined_says_so() {
    let fake = Fake::start(&["main"]);
    let mut minds = open(&fake, Some("main"));
    for (stop, said, told) in [
        (
            "max_tokens",
            "First, do",
            "First, do\n(Its reply was cut off here: it was too long.)",
        ),
        ("refusal", "", "\n(Its model declined to go on.)"),
    ] {
        ask(&mut minds, "how");
        let seen = fake.mind("main").history.len();
        fake.push(
            "main",
            json!({"type": "step", "seen": seen, "stop": stop, "content": [{"type": "text", "text": said}]}),
            "idle",
        );
        assert_eq!(
            view(&wait(&mut minds)),
            format!("main is idle\n\nmain:\n{told}")
        );
    }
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
