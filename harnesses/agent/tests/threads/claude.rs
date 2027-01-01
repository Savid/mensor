//! What is Claude Code's own, against its stand-in. What holds for every agent is tried with Codex's.

use super::*;

fn session(says: &'static str) -> Session {
    // As if the harness ran in a session of Claude Code itself.
    let mut session = Session::with(&[("FAKE_SAYS", says), ("CLAUDECODE", "1")]);
    session.agent = "claude";
    session.options = json!(["model=haiku", "effort=low"]);
    session
}

#[test]
fn a_message_of_any_length_is_one_that_claude_is_told_by_its_user() {
    let s = session("hint");
    let text = format!("Echo {}\n\n  über @it\\", "one line of many\n".repeat(60));
    s.start(&text);
    let said = s.wait();
    assert_eq!(reason(&said), "done", "{said}");
    let entries = s.record(100_000);
    assert_eq!(entries[0]["prompt"], json!(text), "{entries:?}");
    let runs = json!({"model": "claude-haiku-9", "effort": "low"});
    assert_eq!(said["facts"]["threads"][0]["runs"], runs, "{said}");
    // The row for messages holds other words by then.
    assert_eq!(reason(&s.send("Echo two")), "done");
    assert!(view(&s.wait()).ends_with("two"));
    for text in ["/model opus", "!ls", "<task-notification>"] {
        assert_eq!(reason(&s.send(text)), "refused", "{text}");
    }
}

#[test]
fn claude_goes_on_after_a_halt_with_another_model_in_the_same_thread() {
    let s = session("");
    let started = s.start("Listen");
    let sent = s.send("more");
    assert!(view(&sent).contains("has the message"), "{sent}");
    assert!(view(&s.wait()).ends_with("heard: more"));
    s.start("Run sleep 60");
    assert_eq!(
        s.halt()["facts"]["interrupted"].as_array().map(Vec::len),
        Some(1)
    );
    // An effort that there is not is taken without a word, and told once a hook says it.
    let sent = s.change(&["model=opus", "effort=medium"], Some("Echo two"));
    assert_eq!(
        sent["facts"]["thread"], started["facts"]["thread"],
        "{sent}"
    );
    let said = s.wait();
    let runs = &said["facts"]["threads"][0]["runs"];
    assert_eq!(runs["model"], "claude-opus-9", "{said}");
    assert!(view(&said).contains("effort high, not medium"), "{said}");
    s.change(&["model=none", "effort="], Some("Echo three"));
    let failed = s.wait();
    assert!(
        view(&failed).contains("issue with the selected model (none)"),
        "{failed}"
    );
    assert_eq!(reason(&failed), "changed");
}

#[test]
fn what_claude_asks_is_answered_by_its_hooks() {
    let s = session("");
    s.start("Ask");
    let (id, _) = s.asked();
    s.answer(&id, &["teal", "small, large"]);
    let said = s.wait();
    let answers = json!({"Which color?": "teal", "Which sizes?": "small, large"});
    assert!(view(&said).ends_with(&answers.to_string()), "{said}");
    for (answer, then) in [("Yes", "does it"), ("yes, but 2. first", "but 2. first")] {
        s.send("Plan");
        let (id, _) = s.asked();
        s.answer(&id, &[answer]);
        let said = s.wait();
        assert!(view(&said).ends_with(then), "{said}");
    }
}

/// Its dialog stands in the window too, while the hook is held.
#[test]
fn nothing_dangerous_is_done_but_by_the_one_word_that_allows_it() {
    let s = session("");
    for (answer, then) in [
        (Some("Yes"), "removed"),
        (Some("yes"), "with these words: yes"),
        (None, "nobody answered, so this is not done: because"),
    ] {
        if s.thread.get().is_none() {
            s.start("Remove");
        } else {
            s.send("Remove");
        }
        let (id, _) = s.asked();
        // Longer than a look at the window takes to be believed.
        std::thread::sleep(Duration::from_secs(4));
        let asked = s.read();
        let facts = &asked["facts"];
        assert_eq!(facts["questions"][0]["asks"][0]["kind"], "permission");
        assert!(view(&asked).contains("rm -rf ~/"), "{asked}");
        assert!(facts["window"].is_null(), "{asked}");
        match answer {
            Some(answer) => s.answer(&id, &[answer]),
            None => s.ask("thread_answer", json!({"question": id, "why": "because"})),
        };
        let said = s.wait();
        assert!(view(&said).ends_with(then), "{said}");
    }
    assert!(!s.folder().join("answered").exists());
}

#[test]
fn a_thread_of_claude_has_settled_once_its_helpers_have() {
    let s = session("");
    s.start("Delegate");
    let said = s.wait();
    assert!(view(&said).ends_with("took in a report"), "{said}");
    let entries = s.record(100_000);
    let of = |kind: &'static str, state: &'static str| {
        let is = move |entry: &&Value| entry["kind"] == kind && entry["state"] == state;
        entries.iter().filter(is)
    };
    assert!(
        of("turn", "idle").any(|entry| entry["reply"] == "SUB"),
        "{entries:?}"
    );
    // That of what it suggests to its user is none.
    assert_eq!(of("turn", "idle").count(), 3, "{entries:?}");
    for prompt in ["Dismiss", "Lose"] {
        s.send(prompt);
        let asked = Instant::now();
        let said = s.wait();
        assert_eq!(reason(&said), "done", "{said}");
        assert!(asked.elapsed() < Duration::from_secs(9), "{prompt}");
    }
}

#[test]
fn a_command_that_failed_and_a_turn_that_was_interrupted_are_told_by_hooks() {
    let s = session("");
    s.start("Run echo no; exit 3");
    s.wait();
    let step = &s.read()["facts"]["steps"][0];
    assert_eq!(
        (&step["state"], &step["does"]),
        (&json!("failed"), &json!("command"))
    );
    assert!(
        step["result"].as_str().unwrap().contains("Exit code 3"),
        "{step}"
    );
    let failed = json!({"kind": "step", "state": "failed", "does": "command"});
    assert_eq!(those(&s.record(100_000), &failed).len(), 1);
    let sent = s.send("Run sleep 60");
    std::thread::sleep(Duration::from_secs(1));
    let terminal = sent["facts"]["terminal"].as_str().unwrap();
    let tty = Path::new(BIN).with_file_name("tty-harness");
    let esc = Command::new(tty)
        .args(["--dir", terminal, "send", "\\e"])
        .output()
        .unwrap();
    assert!(esc.status.success(), "{esc:?}");
    let said = s.wait();
    assert_eq!(
        said["facts"]["threads"][0]["state"]["value"], "interrupted",
        "{said}"
    );
}

#[test]
fn a_question_that_claude_asks_before_all_else_is_never_answered() {
    for (says, asks) in [
        ("trust", "Trust this folder?"),
        ("bypass", "Bypass Permissions mode"),
    ] {
        let s = session(says);
        let started = s.try_start("Echo x");
        assert_eq!(reason(&started), "error", "{started}");
        assert!(detail(&started).contains(asks), "{started}");
        assert!(detail(&started).contains("running `claude`"), "{started}");
        assert!(!s.folder().join("answered").exists());
    }
}

/// As in one workspace with both, in the same folder.
#[test]
fn a_thread_of_claude_and_one_of_codex_work_side_by_side_in_one_session() {
    let s = session("");
    let start = |agent: &str, model: &str, prompt: &str| {
        let started = s.ask(
            "thread_start",
            json!({"agent": agent, "prompt": prompt, "folder": s.folder(), "options": [format!("model={model}"), "effort=low"]}),
        );
        assert_eq!(reason(&started), "done", "{started}");
        started["facts"]["thread"].clone()
    };
    let send = |thread: &Value, text: &str| {
        let sent = s.ask("thread_send", json!({"thread": thread, "text": text}));
        assert_eq!(reason(&sent), "done", "{sent}");
    };
    let wait = |thread: &Value| {
        s.ask(
            "thread_wait",
            json!({"threads": [thread], "timeout_ms": 30_000}),
        )
    };
    let asked = |thread: &Value| {
        let until = Instant::now() + Duration::from_secs(20);
        loop {
            let told = wait(thread);
            if state(&told) == "asks" {
                return told["facts"]["threads"][0]["questions"][0]["question"].clone();
            }
            assert!(Instant::now() < until, "{told}");
        }
    };
    let (codex, claude) = (
        start("codex", "gpt-x", "Ask"),
        start("claude", "haiku", "Ask"),
    );
    // Both ask at once, and each has the answer to its own.
    let (of_codex, of_claude) = (asked(&codex), asked(&claude));
    assert_ne!(of_codex, of_claude);
    s.answer(&of_claude, &["teal", "small"]);
    s.answer(&of_codex, &["blue", "as it is"]);
    let ends = |thread: &Value, with: &str| {
        let until = Instant::now() + Duration::from_secs(20);
        loop {
            let told = wait(thread);
            if state(&told) == "idle" {
                assert!(view(&told).contains(with), "{told}");
                return told["facts"]["threads"][0].clone();
            }
            assert!(Instant::now() < until, "{told}");
        }
    };
    ends(&codex, "Which color? blue");
    ends(&claude, "teal");

    // A halt of one leaves the other at work.
    send(&codex, "Run sleep 2; echo from codex");
    send(&claude, "Run sleep 60");
    let halted = s.ask("thread_halt", json!({"thread": claude}));
    assert_eq!(halted["facts"]["interrupted"], json!([claude]), "{halted}");
    assert_eq!(ends(&codex, "from codex")["runs"]["model"], "gpt-x");

    // Other options are the one's alone, and a harness that was ended goes on with both.
    s.ask(
        "thread_send",
        json!({"thread": claude, "options": ["model=opus", "effort=high"]}),
    );
    s.ask("stop", json!({}));
    for (thread, agent, model) in [
        (&claude, "claude", "claude-opus-9"),
        (&codex, "codex", "gpt-x"),
    ] {
        send(thread, &format!("Echo to {agent}"));
        let told = ends(thread, &format!("to {agent}"));
        assert_eq!(told["agent"], agent);
        assert_eq!(told["runs"]["model"], model, "{told}");
    }
    let threads = s.ask("threads", json!({}));
    assert_eq!(
        threads["facts"]["threads"].as_array().map(Vec::len),
        Some(2),
        "{threads}"
    );
}

/// Its account's address is among what it says.
#[test]
fn what_claude_says_of_itself_is_told_without_its_account() {
    for (says, models, why) in [
        ("", 3, Value::Null),
        (
            "nomodels",
            0,
            json!("Claude Code lists no models: its answer names none"),
        ),
        (
            "empty",
            0,
            json!("Claude Code lists no models: its list is empty"),
        ),
        ("mute", 0, json!("Claude Code lists no models: no network")),
    ] {
        let s = session(says);
        let agents = s.ask("agents", json!({}));
        let claude = &agents["facts"]["agents"][1];
        assert_eq!(claude["agent"], "claude");
        assert_eq!(
            claude["models"].as_array().map_or(0, Vec::len),
            models,
            "{agents}"
        );
        assert_eq!(claude["no_models"], why, "{agents}");
        // Those of the other are there all the same.
        assert!(
            agents["facts"]["agents"][0]["models"].is_array(),
            "{agents}"
        );
        let checked = s.ask("agent_check", json!({"agent": "claude"}));
        assert_eq!(checked["facts"]["logged_in"], true, "{checked}");
        for said in [agents, checked] {
            assert!(!said.to_string().contains("private"), "{said}");
        }
    }
    let checked = session("login").ask("agent_check", json!({"agent": "claude"}));
    assert_eq!(checked["facts"]["logged_in"], false, "{checked}");
}

#[test]
fn what_a_turn_leaves_running_holds_nobody_up_and_is_told() {
    let s = session("");
    let left = |said: &Value| said["facts"]["threads"][0]["left"].clone();
    s.start("Background sleep 15");
    let said = s.wait();
    assert_eq!(reason(&said), "done", "{said}");
    assert!(view(&said).contains("left 1 thing running"), "{said}");
    assert!(view(&said).ends_with("sleep 15"), "{said}");
    assert_eq!(left(&said)[0]["what"], "sleep 15");
    // Once it is over, Claude goes on by itself, and a wait tells of that.
    let until = Instant::now() + Duration::from_mins(1);
    let mut woken = s.wait();
    while reason(&woken) == "refused" && Instant::now() < until {
        std::thread::sleep(Duration::from_secs(1));
        woken = s.wait();
    }
    assert!(view(&woken).ends_with("took in a report"), "{woken}");
    assert!(left(&woken).is_null(), "{woken}");
    s.send("Background sleep 60");
    let id = left(&s.wait())[0]["id"].as_str().unwrap().to_owned();
    // Other options end it, and it is said both as they are given and once it is so.
    let given = s.change(&["effort=medium"], None);
    assert!(view(&given).contains("That ends what it left"), "{given}");
    assert!(view(&given).ends_with(&id), "{given}");
    let sent = s.send("Background sleep 61");
    assert!(view(&sent).contains("this was ended"), "{sent}");
    assert!(view(&sent).ends_with(&id), "{sent}");
    assert_eq!(left(&s.wait())[0]["kind"], "shell");
    let sent = s.send("Echo on");
    assert!(!view(&sent).contains("ended"), "{sent}");
    assert_eq!(left(&s.wait())[0]["what"], "sleep 61");
    s.send("Many 24");
    let said = s.wait();
    assert!(view(&said).contains("left 25 things"), "{said}");
    assert_eq!(said["facts"]["threads"][0]["left_more"], 5, "{said}");
    s.halt();
    assert!(s.read()["facts"]["left"].is_null());
}

#[test]
fn a_helper_whose_start_and_end_no_hook_tells_holds_no_thread_up() {
    let s = session("");
    for (prompt, state, helper) in [
        ("Fetch it", "idle", "idle"),
        ("Fetch no", "error", "interrupted"),
    ] {
        if s.thread.get().is_none() {
            s.start(prompt);
        } else {
            s.send(prompt);
        }
        let asked = Instant::now();
        let said = s.wait();
        assert!(asked.elapsed() < Duration::from_secs(9), "{said}");
        assert_eq!(super::state(&said), state, "{said}");
        let read = s.read();
        let helpers = read["facts"]["helpers"].as_array().unwrap();
        assert_eq!(helpers.last().unwrap()["state"], helper, "{read}");
    }
    let entries = s.record(100_000);
    let answer = json!({"kind": "turn", "state": "idle", "reply": "A heading"});
    assert_eq!(those(&entries, &answer).len(), 1, "{entries:?}");
}
