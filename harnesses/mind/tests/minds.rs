//! The harness against a fake mensor host: how a turn's end is told from its history, what is shown of it, and how the
//! harness meets a host that fails.

mod fake;

use std::path::{Path, PathBuf};

use fake::{Fake, Trouble};
use harness_kit::{Harness, Reply};
use mind_harness::Minds;
use serde_json::{Map, Value, json};

const TOKEN: &str = "mensor_SECRET0123456789";

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Dir {
        let dir = Path::new("/tmp").join(format!("mind-harness-{name}-{}", std::process::id()));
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

fn open(fake: &Fake, mind: Option<&str>) -> Minds {
    let mut policy = json!({"url": fake.url});
    if let Some(mind) = mind {
        policy["default_mind"] = json!(mind);
    }
    let policy = Minds::policy_spec().check(object(policy)).unwrap();
    Minds::connect(&policy, Some(TOKEN.to_owned())).unwrap()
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

fn wait(minds: &mut Minds) -> Value {
    run(minds, "wait", json!({"timeout_ms": 700}))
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
fn a_turn_ends_where_its_prompt_is_answered_and_not_at_another_prompt() {
    let fake = Fake::start(&["main"]);
    let mut minds = open(&fake, Some("main"));
    fake.push("main", json!({"type": "prompt", "text": "earlier"}), "idle");
    fake.say("main", "earlier answer");

    let asked = run(
        &mut minds,
        "ask",
        json!({"text": "sum it up", "timeout_ms": 0}),
    );
    assert_eq!(view(&asked), "main has the prompt; `wait` for its answer");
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
    assert!(
        view(&bound).contains("; 4 items since its prompt, the last #6 failed\n"),
        "{bound}"
    );
    assert!(view(&bound).ends_with("\nlooking"), "{bound}");
    // Asked again, a wait that runs out gives only the words it has not given.
    assert!(!view(&wait(&mut minds)).contains("looking"));
    let outcome = run(&mut minds, "read", json!({"from": 5, "limit": 1}));
    assert!(
        view(&outcome).ends_with("\n#5 outcome: not run: no hand"),
        "{outcome}"
    );
    fake.say("main", "Summed up.");
    fake.push("main", json!({"type": "prompt", "text": "theirs"}), "idle");
    fake.say("main", "not yours");

    let done = wait(&mut minds);
    assert_eq!(reason(&done), "done", "{done}");
    assert!(view(&done).ends_with("\nlooking\n\nSummed up."), "{done}");
    assert!(!view(&done).contains("not yours"), "{done}");
    assert_eq!(done["facts"]["prompt"], 2);
    assert_eq!(done["facts"]["mind"]["name"], "main");

    // Another prompt that comes into the turn ends what it gives.
    run(&mut minds, "ask", json!({"text": "next", "timeout_ms": 0}));
    fake.push(
        "main",
        json!({"type": "prompt", "text": "theirs too"}),
        "thinking",
    );
    fake.say("main", "for both");
    let joined = wait(&mut minds);
    assert_eq!(reason(&joined), "done", "{joined}");
    assert!(
        view(&joined).contains("another prompt came into its turn at #11"),
        "{joined}"
    );
    assert!(!view(&joined).contains("for both"), "{joined}");

    // Without an ask, a wait follows the last prompt in the history.
    let mut other = open(&fake, Some("main"));
    let last = wait(&mut other);
    assert_eq!(reason(&last), "done", "{last}");
    assert_eq!(last["facts"]["prompt"], 11);
    assert!(view(&last).ends_with("\nfor both"), "{last}");

    // The turn's last words come whole, the earlier ones cut.
    run(
        &mut minds,
        "ask",
        json!({"text": "at length", "timeout_ms": 0}),
    );
    fake.use_tool("main");
    fake.with("main", |m| {
        m.history.last_mut().unwrap()["content"][0]["text"] = json!("e".repeat(600));
    });
    fake.say("main", &"l".repeat(600));
    let long = run(&mut minds, "wait", json!({"chars": 2000}));
    assert!(
        view(&long).ends_with(&format!(
            "\n{}… [200 more]\n\n{}",
            "e".repeat(400),
            "l".repeat(600)
        )),
        "{long}"
    );
    assert!(
        view(&long).contains("\nits words are cut: `read` from #14 for all of them\n"),
        "{long}"
    );
}

#[test]
fn a_wait_ends_changed_when_the_mind_needs_something_and_ended_when_it_has_ended() {
    let fake = Fake::start(&["main"]);
    let mut minds = open(&fake, Some("main"));

    run(&mut minds, "ask", json!({"text": "a", "timeout_ms": 0}));
    fake.push(
        "main",
        json!({"type": "failed", "error": "the model\nis down", "seen": 1}),
        "idle",
    );
    let failed = wait(&mut minds);
    assert_eq!(reason(&failed), "changed");
    assert_eq!(
        detail(&failed),
        "main could not ask its model: the model is down"
    );

    run(&mut minds, "ask", json!({"text": "b", "timeout_ms": 0}));
    fake.push(
        "main",
        json!({"type": "paused", "reason": "interrupted"}),
        "idle",
    );
    assert_eq!(detail(&wait(&mut minds)), "main paused: interrupted");

    // A mind that waits for a hand before the wait is waited on; one that comes to wait during it is not.
    fake.waits("main", "h2");
    let asked = run(&mut minds, "ask", json!({"text": "c", "timeout_ms": 300}));
    assert_eq!(reason(&asked), "bound", "{asked}");
    assert!(
        view(&asked).starts_with("main has the prompt; main waits for its hand h2;"),
        "{asked}"
    );
    fake.with("main", |m| m.state = "idle".into());
    run(&mut minds, "ask", json!({"text": "e", "timeout_ms": 0}));
    fake.with("main", |m| m.state = "waiting".into());
    let needs = run(&mut minds, "wait", json!({"timeout_ms": 300}));
    assert_eq!(reason(&needs), "bound", "{needs}");

    fake.push("main", json!({"type": "ended"}), "ended");
    let ended = wait(&mut minds);
    assert_eq!(reason(&ended), "ended", "{ended}");
    assert_eq!(ended["code"], 3);
}

#[test]
fn a_mind_that_comes_to_wait_for_a_hand_during_a_wait_ends_it_changed() {
    let fake = Fake::start(&["main"]);
    let mut minds = open(&fake, Some("main"));
    run(&mut minds, "ask", json!({"text": "a", "timeout_ms": 0}));
    fake.with("main", |m| m.state = "thinking".into());
    let waited = std::thread::scope(|scope| {
        let waiter = scope.spawn(|| run(&mut minds, "wait", json!({"timeout_ms": 5000})));
        std::thread::sleep(std::time::Duration::from_millis(400));
        fake.waits("main", "h");
        waiter.join().unwrap()
    });
    assert_eq!(reason(&waited), "changed", "{waited}");
    assert_eq!(
        detail(&waited),
        "main waits for its hand h; it goes on when that attaches"
    );
}

#[test]
fn a_read_gives_whole_items_the_newest_first_kept_and_the_next_to_read() {
    let fake = Fake::start(&["main", "other"]);
    let mut minds = open(&fake, None);
    for n in 0..6 {
        fake.say("main", &format!("{n} {}", "x".repeat(100)));
    }
    let newest = run(&mut minds, "read", json!({"mind": "main", "chars": 250}));
    let lines: Vec<&str> = view(&newest).lines().collect();
    assert_eq!(lines[0], "main is idle, 6 items");
    assert!(
        lines[3].starts_with("#4 said: 4 x") && lines[4].starts_with("#5 said: 5 x"),
        "{newest}"
    );
    assert_eq!(
        (&newest["facts"]["from"], &newest["facts"]["next"]),
        (&json!(4), &json!(6))
    );
    let from = run(
        &mut minds,
        "read",
        json!({"mind": "main", "from": 1, "limit": 3, "chars": 250}),
    );
    assert!(
        view(&from).contains("\n#1 said: 1 x") && view(&from).contains("\n#2 said: 2 x"),
        "{from}"
    );
    assert!(!view(&from).contains("#3"), "{from}");
    assert_eq!(from["facts"]["next"], 3);
    assert!(
        view(&run(&mut minds, "read", json!({"mind": "main", "from": 9})))
            .ends_with("nothing from #9")
    );

    let unnamed = run(&mut minds, "read", json!({}));
    assert_eq!(detail(&unnamed), "name the mind: the host has main, other");
    assert_eq!(
        view(&run(&mut minds, "interrupt", json!({"mind": "main"}))),
        "main had no turn to stop: it is idle"
    );
    fake.waits("other", "h2");
    fake.with("main", |m| m.state = "busy".into());
    assert_eq!(
        view(&run(&mut minds, "minds", json!({}))),
        "main: busy, 1 hand(s), 6 items\nother: waiting for h2, 1 hand(s), 0 items"
    );
}

#[test]
fn a_lost_answer_is_sent_again_under_its_key_and_two_daemons_never_share_one() {
    let fake = Fake::start(&["main"]);
    let mut minds = open(&fake, Some("main"));
    fake.fail("POST /prompt", Trouble::Lost);
    let asked = run(&mut minds, "ask", json!({"text": "go", "timeout_ms": 0}));
    assert_eq!(asked["facts"]["stored"], "existing", "{asked}");
    assert_eq!(fake.prompts("main").len(), 1);

    let again = run(
        &mut open(&fake, Some("main")),
        "ask",
        json!({"text": "go", "timeout_ms": 0}),
    );
    assert_eq!(again["facts"]["stored"], "accepted");
    assert_eq!(fake.prompts("main").len(), 2);

    // A host that makes a mind on its first prompt knows none before it: the turn is read from the start.
    fake.fail(
        "GET /v1/minds/main",
        Trouble::Status(404, "no mind is named main".into()),
    );
    // `ask` waits for the answer unless told not to.
    let made = std::thread::scope(|s| {
        s.spawn(|| {
            std::thread::sleep(std::time::Duration::from_millis(300));
            fake.say("main", "made");
        });
        run(&mut minds, "ask", json!({"text": "new"}))
    });
    assert_eq!(reason(&made), "done", "{made}");
    assert!(view(&made).ends_with("main:\nmade"), "{made}");
}

#[test]
fn a_host_that_fails_is_said_to_and_the_token_goes_only_in_a_header() {
    let fake = Fake::start(&["main"]);
    let dir = Dir::new("token");
    let log = dir.0.join("log");
    let curl = dir.0.join("curl");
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
    let refused = |reply: Value, why: &str| {
        assert_eq!(reason(&reply), "refused", "{reply}");
        assert!(detail(&reply).contains(why), "{reply}");
    };

    assert_eq!(
        reason(&run(
            &mut minds,
            "ask",
            json!({"text": "hi", "timeout_ms": 0})
        )),
        "done"
    );
    fake.fail("GET /v1/minds/main", Trouble::Status(401, "who".into()));
    refused(run(&mut minds, "read", json!({})), "the token is wrong");
    fake.fail("GET /v1/minds/main", Trouble::Status(403, "no".into()));
    refused(
        run(&mut minds, "read", json!({})),
        "does not reach that mind",
    );
    refused(
        run(&mut minds, "read", json!({"mind": "../v1"})),
        "not a mind's name",
    );
    fake.with("main", |m| m.state = "ended".into());
    fake.fail(
        "POST /prompt",
        Trouble::Status(409, "main has ended".into()),
    );
    refused(
        run(&mut minds, "ask", json!({"text": "x"})),
        "409: main has ended",
    );
    for _ in 0..3 {
        fake.fail("GET /v1/minds", Trouble::Status(500, "broke".into()));
    }
    let broke = run(&mut minds, "minds", json!({}));
    assert_eq!(
        (reason(&broke), detail(&broke)),
        ("error", "the host answered 500: broke")
    );
    fake.fail("GET /v1/minds", Trouble::Garbled);
    assert!(
        detail(&run(&mut minds, "minds", json!({})))
            .starts_with("the host's answer was not understood")
    );
    fake.fail("GET /v1/minds", Trouble::Huge(9 << 20));
    assert_eq!(
        detail(&run(&mut minds, "minds", json!({}))),
        "the host's answer was more than 8388608 bytes"
    );

    assert!(
        fake.state()
            .requests
            .iter()
            .all(|r| r.auth == format!("Bearer {TOKEN}"))
    );
    let log = std::fs::read_to_string(&log).unwrap();
    assert!(log.contains("--config") && !log.contains(TOKEN), "{log}");
}
