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
    let entries = s.record(100_000);
    let with = entries.iter().filter_map(|one| one["with_helper"].as_str());
    let with: Vec<_> = with.collect();
    let dismissed = ["start", "start", "stop", "stop"];
    assert!(with.windows(4).any(|four| four == dismissed), "{with:?}");
}

#[test]
fn commands_and_edits_are_text_and_what_else_they_say_stands_beside_it() {
    let s = session("");
    s.start("Run seq 10000");
    s.wait();
    let more = r#"{"persistedOutputPath":"/fake/out.txt","persistedOutputSize":48893}"#;
    let step = s.read()["facts"]["steps"][0].clone();
    assert_eq!(step["more"], more, "{step}");
    let done = json!({"kind": "step", "state": "done", "more": more});
    let record = s.record(200_000);
    let [cut] = &those(&record, &done)[..] else {
        panic!("{record:?}")
    };
    assert!(cut["result"].as_str().unwrap().starts_with("1\n2\n"));
    s.send("Edit");
    s.wait();
    let edit = json!({"kind": "step", "state": "running", "files": ["/fake/a.txt"],
        "input": "*** Edit: /fake/a.txt\n-one\n-\n+two", "more": r#"{"replace_all":true}"#});
    assert_eq!(those(&s.record(200_000), &edit).len(), 1);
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
    assert!(view(&sent).contains("was ended for that"), "{sent}");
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

/// The answer of a person to what `agent_setup` gave.
fn choose(s: &Session, asked: &Value, answer: &str) -> Value {
    let question = &asked["facts"]["question"];
    let request = json!({"question": question, "answer": answer});
    s.ask("agent_setup_answer", request)
}

#[test]
fn a_person_answers_once_what_claude_asks_before_all_else() {
    for (says, begins, yes) in [
        ("trust", "Trust this folder?\n/", "Yes, I trust this folder"),
        (
            "bypass",
            "WARNING: Claude Code running in Bypass Permissions mode\nIn ",
            "Yes, I accept",
        ),
    ] {
        let mut s = session(says);
        let request = json!({"agent": "claude", "folder": s.folder()});
        let refused = s.ask("agent_setup", request.clone());
        assert_eq!(reason(&refused), "refused", "{refused}");
        s.ask("stop", json!({}));
        s.policy = json!({"setup": true}).to_string();
        let asked = s.ask("agent_setup", request.clone());
        assert_eq!(reason(&asked), "changed", "{asked}");
        let asks = &asked["facts"]["asks"][0];
        assert!(
            asks["text"].as_str().unwrap().starts_with(begins),
            "{asked}"
        );
        assert_eq!(asks["kind"], "choice");
        let choices = json!([{"label": "No, exit"}, {"label": yes}]);
        assert_eq!(asks["choices"], choices);
        // In no words but its own, and until then it is still asked.
        assert_eq!(reason(&choose(&s, &asked, "Yes")), "refused");
        let answered = || std::fs::read_to_string(s.folder().join("answered")).unwrap_or_default();
        assert_eq!(answered(), "");
        // A no is an answer too. Then it asks again.
        let no = choose(&s, &asked, "No, exit");
        assert_eq!(reason(&no), "done", "{no}");
        assert_eq!(no["facts"]["works"], false, "{no}");
        assert_eq!(no["facts"]["chosen"], "No, exit", "{no}");
        assert_eq!(answered(), "No, exit\n");
        let asked = s.ask("agent_setup", request.clone());
        let done = choose(&s, &asked, yes);
        assert_eq!(reason(&done), "done", "{done}");
        assert_eq!(done["facts"]["works"], true, "{done}");
        assert_eq!(answered(), format!("No, exit\n{yes}\n"));
        assert_eq!(reason(&s.try_start("Echo x")), "refused");
        let done = s.ask("agent_setup", request);
        assert_eq!(done["facts"]["works"], true, "{done}");
    }
}

/// Its window goes on showing the question, with the mark at the first choice.
#[test]
#[cfg(target_os = "linux")]
fn nothing_was_chosen_once_claude_was_killed_at_its_question() {
    let mut s = session("trust");
    s.policy = json!({"setup": true}).to_string();
    for answer in ["No, exit", "Yes, I trust this folder"] {
        let request = json!({"agent": "claude", "folder": s.folder()});
        let asked = s.ask("agent_setup", request);
        assert_eq!(reason(&asked), "changed", "{asked}");
        kill(&s.pid("claude --dangerously"));
        let failed = choose(&s, &asked, answer);
        assert_eq!(reason(&failed), "error", "{failed}");
        let begins = "nothing was chosen: it ended";
        assert!(detail(&failed).starts_with(begins), "{failed}");
        assert!(!s.folder().join("answered").exists());
    }
}

#[test]
fn what_is_not_seen_from_its_top_is_not_answered_and_a_choice_before_it_is_told() {
    let mut s = session("tall");
    s.policy = json!({"setup": true}).to_string();
    let asked = s.ask(
        "agent_setup",
        json!({"agent": "claude", "folder": s.folder()}),
    );
    assert_eq!(reason(&asked), "error", "{asked}");
    assert!(detail(&asked).contains("does not know"), "{asked}");
    assert!(!s.folder().join("answered").exists());

    let mut s = session("then");
    s.policy = json!({"setup": true}).to_string();
    let hidden = s.folder().join("a\u{202e}b");
    std::fs::create_dir(&hidden).unwrap();
    let asked = s.ask("agent_setup", json!({"agent": "claude", "folder": hidden}));
    assert_eq!(reason(&asked), "changed", "{asked}");
    for shown in [
        &asked["facts"]["folder"],
        &asked["facts"]["asks"][0]["text"],
    ] {
        assert!(shown.as_str().unwrap().contains("a\\u{202e}b"), "{asked}");
    }
    let yes = "Yes, I trust this folder";
    let next = choose(&s, &asked, yes);
    assert_eq!(reason(&next), "error", "{next}");
    let begins = format!("\"{yes}\" was chosen. After that: it asks something");
    assert!(detail(&next).starts_with(&begins), "{next}");
    let answered = std::fs::read_to_string(hidden.join("answered")).unwrap();
    assert_eq!(answered, format!("{yes}\n"));
}

#[test]
fn what_claude_asks_next_is_a_question_of_its_own() {
    let mut s = session("both");
    s.policy = json!({"setup": true}).to_string();
    let asked = s.ask(
        "agent_setup",
        json!({"agent": "claude", "folder": s.folder()}),
    );
    let trusts = "Yes, I trust this folder";
    let next = choose(&s, &asked, trusts);
    assert_eq!(reason(&next), "changed", "{next}");
    assert!(next.to_string().contains("Bypass Permissions"), "{next}");
    assert_ne!(asked["facts"]["question"], next["facts"]["question"]);
    // The answer to the one before, come late, is none to this.
    assert_eq!(reason(&choose(&s, &asked, trusts)), "refused");
    assert_eq!(reason(&choose(&s, &asked, "No, exit")), "refused");
    let done = choose(&s, &next, "Yes, I accept");
    assert_eq!(reason(&done), "done", "{done}");
    let answered = std::fs::read_to_string(s.folder().join("answered")).unwrap();
    assert_eq!(answered, "Yes, I trust this folder\nYes, I accept\n");
}

#[test]
fn nothing_is_chosen_of_what_claude_offers_at_a_usage_limit() {
    let mut s = session("");
    s.env.push(minute_ends_in(8));
    s.start("Many 1");
    s.wait();
    let went = goes_on_after_a_limit(&s);
    assert!(
        view(&went).contains("and with it what it had left running: shell b0"),
        "{went}"
    );
    // A message has it go on at once, also while a helper is at work.
    s.send("Delegate 60");
    s.send("Limit 7200");
    let until = Instant::now() + Duration::from_secs(20);
    while s.read()["facts"]["error"]
        .as_str()
        .is_none_or(str::is_empty)
    {
        assert!(Instant::now() < until);
        std::thread::sleep(Duration::from_millis(50));
    }
    let sent = s.send("Echo two");
    assert!(
        view(&sent).contains("and with it what it had left running: helper a"),
        "{sent}"
    );
    assert!(view(&s.wait()).ends_with("two"));
    // What a helper reports then starts no turn.
    s.send("Delegate");
    s.send("Limit");
    assert_eq!(state(&s.wait()), "limited");
    assert!(!s.folder().join("answered").exists());
}

/// Has the caller of `command` go as it starts the agent again, in its second terminal, for a thread at a limit.
fn cut_off_as_it_starts(s: &Session, command: &str, request: Value) {
    let starts = s.dir.path().join("starts");
    s.exchange(&format!(
        "#!/bin/sh\ncase \"$*\" in *tty/2*request*) : >'{}'; sleep 2;; esac\nexec '{}' \"$@\"\n",
        starts.display(),
        Path::new(BIN).with_file_name("tty-harness").display()
    ));
    let mut gone = s.client(command, request).spawn().unwrap();
    let until = Instant::now() + Duration::from_secs(90);
    while !starts.exists() {
        assert!(Instant::now() < until);
        std::thread::sleep(Duration::from_millis(20));
    }
    gone.kill().unwrap();
    gone.wait().unwrap();
    // It is not tried again, which would hold up the others.
    let began = Instant::now();
    assert_eq!(s.read()["facts"]["state"]["value"], "limited");
    assert!(began.elapsed() < Duration::from_secs(20));
}

#[test]
fn a_halt_ends_the_waiting_of_one_that_was_cut_off_as_it_went_on() {
    for all in [false, true] {
        let mut s = session("").link();
        s.env.push(minute_ends_in(8));
        s.start("Limit 0");
        assert_eq!(state(&s.wait()), "limited");
        cut_off_as_it_starts(&s, "thread_wait", json!({"timeout_ms": 90_000}));
        let one = json!({"thread": s.thread.get()});
        let halted = s.ask("thread_halt", if all { json!({}) } else { one });
        assert_eq!(
            halted["facts"]["interrupted"],
            json!([s.thread.get()]),
            "{halted}"
        );
        assert_eq!(s.read()["facts"]["state"]["value"], "interrupted");
        assert_eq!(reason(&s.wait_ms(1000)), "refused");
    }
}

#[test]
fn a_message_that_is_cut_off_leaves_a_thread_waiting_for_its_limit() {
    let s = session("").link();
    s.start("Limit 7200");
    let limited = s.wait();
    let resets = &limited["facts"]["threads"][0]["resets_at"];
    assert!(resets.is_u64(), "{limited}");
    let request = json!({"thread": s.thread.get(), "text": "Echo late"});
    cut_off_as_it_starts(&s, "thread_send", request);
    assert_eq!(s.read()["facts"]["resets_at"], *resets);
    assert_eq!(reason(&s.wait_ms(1000)), "bound");
}
