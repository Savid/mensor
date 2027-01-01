//! Threads told of in the words of Codex's hooks, at a given time. When Codex runs which is in `tests/fake/codex`.

use serde_json::{Value, json};
use tempfile::TempDir;

use super::*;
use crate::agent::unseen;
use crate::claude::Claude;
use crate::codex::Codex;
use crate::questions::{self, Kind};
use crate::record::Log;
use crate::terminal::filled;

const THREAD: &str = "thread";

struct Told {
    thread: Thread,
    now: Instant,
    calls: usize,
    /// The other ends of the hooks.
    hooks: Vec<UnixStream>,
    _dir: TempDir,
}

fn with(mut one: Value, more: &Value) -> Value {
    for (name, value) in more.as_object().unwrap() {
        one[name] = value.clone();
    }
    one
}

/// How the hooks of the helper `id` name it.
fn who(id: &str) -> Value {
    json!({"agent_id": id, "agent_type": "default", "turn_id": format!("turn of {id}")})
}

/// The same of a thread that the window started.
fn beside() -> Value {
    json!({"session_id": "other", "turn_id": "turn of other"})
}

impl Told {
    /// A thread at work.
    fn new() -> Told {
        Told::by(&Codex)
    }

    fn by(agent: &'static dyn Agent) -> Told {
        let dir = tempfile::tempdir().unwrap();
        let record = Record::new(Log::new(dir.path()).unwrap(), 0);
        let questions = Questions::new(Duration::from_mins(1));
        let mut thread = Thread::new(agent, "/".into(), Options::new(), questions, record);
        thread.id = THREAD.to_owned();
        let mut told = Told {
            thread,
            now: Instant::now(),
            calls: 0,
            hooks: Vec::new(),
            _dir: dir,
        };
        told.prompt("go", &json!({}));
        told
    }

    fn hook(&mut self, event: &str, by: &Value, said: Value) {
        let said = with(
            json!({"hook_event_name": event, "session_id": THREAD}),
            &with(said, by),
        );
        let (hook, other) = UnixStream::pair().unwrap();
        self.hooks.push(other);
        let heard = self.thread.agent.hear(said).unwrap();
        self.thread.hear(heard, hook, self.now);
    }

    fn prompt(&mut self, prompt: &str, by: &Value) {
        self.hook("UserPromptSubmit", by, json!({"prompt": prompt}));
    }

    fn stop(&mut self, reply: &str, by: &Value) {
        self.hook("Stop", by, json!({"last_assistant_message": reply}));
    }

    fn report(&mut self, id: &str) {
        self.hook(
            "SubagentStop",
            &who(id),
            json!({"last_assistant_message": id}),
        );
    }

    fn begin(&mut self, tool: &str, input: &Value, by: &Value) -> Value {
        self.calls += 1;
        let call = json!({"tool_name": tool, "tool_input": input, "tool_use_id": format!("call_{}", self.calls)});
        self.hook("PreToolUse", by, call.clone());
        call
    }

    fn done(&mut self, call: &Value, response: &Value, by: &Value) {
        self.hook(
            "PostToolUse",
            by,
            with(call.clone(), &json!({"tool_response": response})),
        );
    }

    /// Asks for a helper.
    fn spawn(&mut self, by: &Value) -> Value {
        let input = json!({"task_name": "one", "message": "gAAAAA"});
        self.begin("collaborationspawn_agent", &input, by)
    }

    fn spawned(&mut self, call: &Value, name: &str, by: &Value) {
        self.done(call, &json!(json!({"task_name": name}).to_string()), by);
    }

    fn starts(&mut self, id: &str) {
        self.hook("SubagentStart", &who(id), json!({}));
    }

    /// A helper of that name, alone to be asked for.
    fn helper(&mut self, id: &str, name: &str, by: &Value) {
        let call = self.spawn(by);
        self.spawned(&call, name, by);
        self.starts(id);
    }

    fn interrupt(&mut self, tool: &str, target: &str, by: &Value) {
        let call = self.begin(tool, &json!({"target": target}), by);
        self.done(&call, &json!("{\"previous_status\":\"running\"}"), by);
    }

    /// Looks at its window every second for `seconds`.
    fn shows(&mut self, title: &str, text: &str, seconds: u64) {
        let screen = Screen {
            running: true,
            title: title.to_owned(),
            text: filled(&text.lines().collect::<Vec<_>>()),
            whole: text.to_owned(),
            column: 0,
        };
        for _ in 0..seconds {
            self.thread.seen(&screen, self.now);
            self.now += Duration::from_secs(1);
        }
    }

    /// Each helper's id, and a fact of it.
    fn all(&self, fact: &str) -> Vec<(String, Value)> {
        let facts = self.thread.helpers.list.iter().map(Helper::facts);
        facts
            .map(|facts| {
                (
                    facts["helper"].as_str().unwrap().to_owned(),
                    facts[fact].clone(),
                )
            })
            .collect()
    }

    fn of(&self, id: &str, fact: &str) -> Value {
        let all = self.all(fact).into_iter();
        all.rev().find(|(helper, _)| helper == id).unwrap().1
    }

    /// The ends of the turns of a helper, or of the thread.
    fn ends(&self, helper: &Value) -> Vec<Value> {
        let entries = self.thread.record.page(0, usize::MAX).unwrap();
        let turns = entries.into_iter().filter(|entry| entry["kind"] == "turn");
        let its = turns.filter(|entry| entry["helper"] == *helper);
        let states = its.map(|entry| entry["state"].clone());
        states.filter(|state| *state != "working").collect()
    }
}

#[test]
fn it_settles_only_once_its_helpers_have() {
    let mut t = Told::new();
    t.helper("one", "/root/one", &json!({}));
    t.stop("delegated", &json!({}));
    assert_eq!(t.thread.word(), "helpers_working");
    let call = t.begin("Bash", &json!({"command": "true"}), &who("one"));
    t.done(&call, &json!("yes"), &who("one"));
    t.report("one");
    // Its report may wake the thread, whose window would say so.
    t.shows("Ready", "", 10);
    assert!(!t.thread.settled());
    t.shows("Ready", "", 1);
    assert!(t.thread.settled());
    assert_eq!(t.thread.word(), "idle");
    assert_eq!(t.thread.reply, "delegated");
    assert_eq!(t.of("one", "state"), "idle");
    assert_eq!(t.thread.steps[1].helper.as_deref(), Some("one"));
}

/// No hook tells of that. The answer from before is not the last.
#[test]
fn a_helper_s_report_that_wakes_its_thread_is_waited_for() {
    let mut t = Told::new();
    t.helper("one", "/root/one", &json!({}));
    t.stop("delegated", &json!({}));
    t.report("one");
    t.shows("Working", "", 20);
    assert!(!t.thread.settled());
    t.stop("final", &json!({}));
    t.shows("Ready", "", 11);
    assert!(t.thread.settled());
    assert_eq!(t.thread.reply, "final");
    assert_eq!(t.thread.elapsed(), Duration::from_secs(20));
}

/// Codex tells of a helper's start once, and of the end of each of its turns.
#[test]
fn a_helper_at_its_second_task_is_waited_for() {
    let mut t = Told::new();
    t.helper("one", "/root/one", &json!({}));
    t.stop("delegated", &json!({}));
    t.report("one");
    t.begin("Bash", &json!({"command": "sleep 60"}), &who("one"));
    t.shows("Ready", "", 30);
    assert_eq!(t.thread.word(), "helpers_working");
}

/// No hook tells of its end, but the one of the call that interrupts it does. One of its steps is told of after that. One
/// that names itself goes on to its own end.
#[test]
fn a_helper_that_another_interrupts_is_not_waited_for() {
    for tool in ["collaborationinterrupt_agent", "collaborationstop_agent"] {
        let mut t = Told::new();
        t.helper("one", "/root/one", &json!({}));
        t.helper("two", "/root/one/two", &who("one"));
        t.begin("Bash", &json!({"command": "sleep 60"}), &who("two"));
        t.interrupt(tool, "two", &who("one"));
        t.begin("Bash", &json!({"command": "late"}), &who("two"));
        assert_eq!(t.of("two", "state"), "interrupted");
        t.interrupt(tool, "/root/one", &who("one"));
        assert_eq!(t.of("one", "state"), "working");
        t.report("one");
        assert_eq!(t.ends(&json!("one")), ["idle"]);
        assert_eq!(t.ends(&json!("two")), ["interrupted"]);
        assert_eq!(t.of("one", "under"), THREAD);
        assert_eq!(t.of("two", "under"), "one");
        assert_eq!(t.of("two", "name"), "/root/one/two");
        // Its turn may have ended by itself a moment before, which is told after that.
        t.report("two");
        assert_eq!(t.ends(&json!("two")), ["interrupted", "idle"]);
    }
}

/// Codex's older tools for helpers give an id at once, and a name for people only.
#[test]
fn a_helper_is_closed_by_its_id() {
    let mut t = Told::new();
    let call = t.begin(
        "multi_agent_v1spawn_agent",
        &json!({"message": "look"}),
        &json!({}),
    );
    t.starts("one");
    t.done(
        &call,
        &json!("{\"agent_id\":\"one\",\"nickname\":\"Ada\"}"),
        &json!({}),
    );
    assert_eq!(t.of("one", "name"), "Ada");
    assert_eq!(t.of("one", "task"), "look");
    t.interrupt("multi_agent_v1close_agent", "one", &json!({}));
    assert_eq!(t.of("one", "state"), "interrupted");
}

/// Helpers asked for at once can not be told apart, and a call that failed is none's.
#[test]
fn who_started_a_helper_is_said_only_if_it_is_sure() {
    let mut t = Told::new();
    t.helper("asks", "/root/asks", &json!({}));
    for (group, other) in [("same", json!({})), ("other", who("asks"))] {
        let calls = [(t.spawn(&json!({})), json!({})), (t.spawn(&other), other)];
        for (call, by) in &calls {
            t.spawned(call, "/root/?", by);
        }
        for name in ["x", "y"] {
            t.starts(&format!("{group} {name}"));
        }
    }
    t.helper("next", "/root/next", &json!({}));
    // It fails, and has no answer.
    t.spawn(&json!({}));
    t.stop("done", &json!({}));
    t.prompt("again", &json!({}));
    t.helper("last", "/root/last", &json!({}));
    let facts = |fact| {
        t.all(fact)
            .into_iter()
            .map(|(_, value)| value)
            .collect::<Vec<_>>()
    };
    let (by, none) = (json!(THREAD), Value::Null);
    assert_eq!(
        facts("name"),
        [
            json!("/root/asks"),
            none.clone(),
            none.clone(),
            none.clone(),
            none.clone(),
            json!("/root/next"),
            json!("/root/last")
        ]
    );
    assert_eq!(
        facts("under"),
        [&by, &by, &by, &none, &none, &by, &by].map(Value::clone)
    );
}

/// With no thread beside this one, a name means one helper, whoever started it.
#[test]
fn a_helper_that_one_of_unknown_origin_interrupts_is_not_waited_for() {
    let mut t = Told::new();
    t.helper("first", "/root/first", &json!({}));
    let calls = [
        (t.spawn(&json!({})), json!({})),
        (t.spawn(&who("first")), who("first")),
    ];
    for (call, by) in &calls {
        t.spawned(call, "/root/?", by);
    }
    t.starts("b");
    t.starts("c");
    t.helper("x", "/root/b/x", &who("b"));
    t.interrupt("collaborationinterrupt_agent", "/root/b/x", &who("b"));
    assert_eq!(t.of("b", "under"), Value::Null);
    assert_eq!(t.of("x", "state"), "interrupted");
}

/// It is not known which of its own two the thread means. The one that has the name is of a thread beside it.
#[test]
fn an_interrupt_by_name_ends_no_helper_of_another_thread() {
    let mut t = Told::new();
    for call in [t.spawn(&json!({})), t.spawn(&json!({}))] {
        t.spawned(&call, "/root/?", &json!({}));
    }
    t.starts("own one");
    t.starts("own two");
    t.prompt("the task", &beside());
    t.helper("its one", "/root/one", &beside());
    t.interrupt("collaborationinterrupt_agent", "/root/one", &json!({}));
    assert_eq!(t.of("its one", "name"), "/root/one");
    assert!(t.all("state").iter().all(|(_, state)| state == "working"));
}

#[test]
fn a_helper_that_a_script_starts_after_its_turn_is_not_taken_for_another_s() {
    let mut t = Told::new();
    t.helper("one", "/root/one", &json!({}));
    let call =
        json!({"tool_name": "collaborationspawn_agent", "tool_input": {}, "tool_use_id": "exec-1"});
    t.hook("PreToolUse", &json!({}), call);
    t.stop("done", &json!({}));
    t.prompt("slow", &json!({}));
    t.spawn(&who("one"));
    for late in ["slow", "in"] {
        t.starts(late);
        assert_eq!(t.of(late, "under"), Value::Null);
    }
}

#[test]
fn a_thread_that_codex_s_window_starts_is_a_helper_under_its_own() {
    let mut t = Told::new();
    let input = json!({"title": "side", "prompt": "the task"});
    let call = t.begin("mcp__codex_tui__create_thread", &input, &json!({}));
    t.prompt("the task", &beside());
    let text = json!({"threadId": "other"}).to_string();
    let answer = json!({"content": [{"type": "text", "text": text}], "isError": false});
    t.done(&call, &answer, &json!({}));
    t.stop("started it", &json!({}));
    assert_eq!(t.thread.word(), "helpers_working");
    t.stop("SIDE", &beside());
    // It has nobody to report to.
    assert!(t.thread.settled());
    assert_eq!(t.thread.reply, "started it");
    assert_eq!(t.ends(&json!("other")), ["idle"]);
    for (fact, value) in [("name", "side"), ("under", THREAD), ("task", "the task")] {
        assert_eq!(t.of("other", fact), value);
    }
}

#[test]
fn an_answer_from_before_a_message_is_not_taken_for_its_own() {
    let mut t = Told::new();
    t.thread.typed = true;
    t.stop("held", &json!({}));
    assert!(!t.thread.settled());
    assert_eq!(t.thread.word(), "working");
    t.prompt("mine", &json!({}));
    assert!(t.thread.reply.is_empty());
    t.stop("its own", &json!({}));
    assert!(t.thread.settled());
    assert_eq!(t.thread.reply, "its own");
}

#[test]
fn a_window_is_believed_only_once_its_hooks_had_time() {
    let mut t = Told::new();
    let window = "› go\n\n■ The model cannot be reached.\n\n› Ask anything";
    t.shows("Ready", window, 3);
    assert!(t.thread.doubts() && t.thread.open());
    t.begin("Bash", &json!({"command": "true"}), &json!({}));
    t.shows("Ready", window, 3);
    assert_eq!(t.thread.word(), "working");
    t.shows("Ready", window, 1);
    assert_eq!(t.thread.word(), "error");
    assert!(t.thread.settled() && t.thread.error.contains("cannot be reached"));
    t.prompt("on", &json!({}));
    t.shows("[ ! ] Action Required | Working", "Sign in?", 4);
    assert_eq!(t.thread.word(), "asks");
    assert_eq!(t.thread.window.as_deref(), Some("Sign in?"));
    t.shows("Working", "", 1);
    assert_eq!(t.thread.word(), "working");
}

#[test]
fn a_turn_is_recorded_to_end_once() {
    let mut t = Told::new();
    t.helper("one", "/root/one", &json!({}));
    t.stop("delegated", &json!({}));
    // Only a helper under it is cut short.
    assert!(t.thread.ended(Some("it was killed".to_owned()), t.now));
    assert_eq!(t.thread.word(), "error");
    assert_eq!(t.ends(&Value::Null), ["idle"]);
    assert_eq!(t.ends(&json!("one")), ["interrupted"]);
    t.prompt("on", &json!({}));
    assert!(t.thread.ended(None, t.now));
    assert!(!t.thread.ended(None, t.now));
    assert_eq!(t.ends(&Value::Null), ["idle", "interrupted"]);
}

#[test]
fn a_question_waits_until_its_time_is_up_or_its_turn_is_over() {
    let mut t = Told::new();
    let asks = json!({"questions": [{"question": "Which?"}]});
    t.helper("one", "/root/one", &json!({}));
    for by in [json!({}), who("one"), json!({})] {
        t.begin("request_user_input", &asks, &by);
    }
    let ids: Vec<_> = (t.thread.questions.open.iter())
        .map(|open| open.id.clone())
        .collect();
    t.report("one");
    let why = |t: &mut Told, id: &str| t.thread.answer(id, &Ok(vec!["x".to_owned()])).unwrap_err();
    assert!(why(&mut t, &ids[1]).contains("turn it was asked in"));
    assert!(
        t.thread
            .answer(&ids[0], &Ok(Vec::new()))
            .unwrap_err()
            .contains("1 things")
    );
    t.now += Duration::from_secs(59);
    assert!(!t.thread.lapse(t.now));
    t.thread
        .answer(&ids[0], &Ok(vec!["this".to_owned()]))
        .unwrap();
    assert!(why(&mut t, &ids[0]).contains("already"));
    assert!(t.thread.lapse(t.now + Duration::from_secs(1)));
    assert!(why(&mut t, &ids[2]).contains("within 60 s"));
    assert_eq!(t.thread.word(), "working");
}

/// In a reply and in the record, which hold no longer text.
#[test]
fn a_question_too_long_to_keep_whole_is_cut() {
    let mut t = Told::new();
    let long = "x".repeat(1_000_000);
    let asks = json!({"questions": [{"question": long, "options": [{"label": long, "description": long}]}]});
    t.begin("request_user_input", &asks, &json!({}));
    let asked = t.thread.questions.open[0].facts().to_string();
    assert!(asked.len() < 3 * 31_000, "{}", asked.len());
}

/// Codex has two tools for it, in all modes or in some, and words their questions otherwise.
#[test]
fn a_question_is_one_whichever_tool_asks_it() {
    let mut t = Told::new();
    let asks = json!({"questions": [{"title": "Which?", "options": ["red", "light\nblue"]}, {"title": "Why?"}]});
    t.begin("request_user_input_async", &asks, &json!({}));
    let asked = t.thread.questions.open[0].facts();
    assert_eq!(
        asked["asks"],
        json!([
            {"kind": "choice", "text": "Which?", "choices": [{"label": "red"}, {"label": "light blue"}]},
            {"kind": "text", "text": "Why?"},
        ])
    );
    let answer = Ok(vec!["blue".to_owned(), "calm".to_owned()]);
    let delivered = t
        .thread
        .agent
        .deliver(&json!({"tool_input": asks}), &answer);
    assert!(delivered.contains(r"Which? blue\nWhy? calm"), "{delivered}");
}

/// Whatever Codex calls its tools.
#[test]
fn a_step_says_what_it_does_and_to_what() {
    let mut t = Told::new();
    let patch = "*** Begin Patch\n*** Update File: a b.rs\n*** Move to: c.rs\n@@\n-*** Add File: x\n *** Add File: x\n+y\n*** Add File: d\n+z\n  *** Delete File: e \n*** End Patch";
    let run = |command: &str| json!({"command": command});
    let none = "";
    for (tool, input, does, with_helper, subject) in [
        ("Bash", run("ls -l"), "command", none, "ls -l"),
        ("apply_patch", run(patch), "change", none, ""),
        (
            "collaborationspawn_agent",
            json!({"task_name": "one"}),
            "helper",
            "start",
            "one",
        ),
        ("collaborationwait_agent", json!({}), "helper", "wait", ""),
        (
            "multi_agent_v1send_input",
            json!({"target": "a1"}),
            "helper",
            "tell",
            "a1",
        ),
        // It can be told something again, and is not yet.
        (
            "multi_agent_v1resume_agent",
            json!({"id": "a1"}),
            "helper",
            none,
            "",
        ),
        // What is not known for a helper's does nothing with one.
        ("wait_agent", json!({}), "other", none, ""),
        (
            "mcp__docs__find_page",
            json!({"id": 1}),
            "tool",
            none,
            "docs find_page",
        ),
        ("view_image", json!({"path": "x.png"}), "other", none, ""),
    ] {
        t.begin(tool, &input, &json!({}));
        let step = json!(t.thread.steps.back().unwrap());
        assert_eq!(step["does"], does);
        assert_eq!(
            step["with_helper"].as_str().unwrap_or_default(),
            with_helper
        );
        assert_eq!(step["subject"].as_str().unwrap_or_default(), subject);
        let files = json!(["a b.rs", "c.rs", "d", "e"]);
        assert_eq!(step["files"] == files, does == "change", "{step}");
    }
}

/// It is one line on a person's terminal, which acts on none of what a command says or printed.
#[test]
fn a_step_is_told_with_nothing_that_a_terminal_acts_on() {
    for (agent, answer) in [
        (
            &Codex as &'static dyn Agent,
            json!("a\n\tb\u{1b}[2J\u{202e}"),
        ),
        (
            &Claude,
            json!({"stdout": "a\n\tb\u{1b}[2J\u{202e}", "stderr": "", "state": "\u{200b}"}),
        ),
    ] {
        let mut t = Told::by(agent);
        let run = json!({"command": "printf '\u{1b}]0;x\u{7}'"});
        let call = t.begin("Bash", &run, &json!({}));
        t.done(&call, &answer, &json!({}));
        let line = t.thread.steps.back().unwrap().to_string();
        let told = r"Bash printf '\u{1b}]0;x\u{7}' [done] a b\u{1b}[2J\u{202e}";
        assert!(line.starts_with(told), "{line}");
        assert!(!line.contains(unseen), "{line:?}");
    }
}

/// Codex marks it, and goes on below. A message that looks like one is none.
#[test]
fn a_turn_that_failed_has_the_window_s_words_for_it() {
    let mut t = Told::new();
    let window = "› go\n\n■ an older one\n\n› go\n  ■ no error\n\n• Working on it\n\n■ The model is not\nsupported.\n\n\
        ⚠ Something else\n  KEY=x\n\n✘ Failed to apply patch\n  └ KEY=y\n\n› Ask anything";
    t.shows("Ready", window, 5);
    assert_eq!(t.thread.error, "The model is not\nsupported.");
    t.prompt("go", &json!({}));
    // Nor is what a command printed, where a long row of it goes on at the edge of the window.
    let none = "› go\n  ■ no error\n\n• Ran cat .env\n  └ ■ KEY=x\n\n    ■ KEY=y\n    https://example.com/\n■ KEY=z\n\n› Ask anything";
    t.shows("Ready", none, 5);
    assert!(t.thread.error.starts_with("Codex ended its turn without"));
}

#[test]
fn a_window_that_does_not_say_why_a_turn_failed_is_not_told() {
    let mut codex = Told::new();
    codex.prompt("go", &json!({}));
    codex.shows(
        "Ready",
        "\u{203a} go\n\u{2022} Ran cat .env\n  KEY=x\n\u{203a} Ask anything",
        5,
    );
    let mut claude = Told::by(&Claude);
    claude.prompt("go", &json!({}));
    let rule = "\u{2500}".repeat(40);
    let window =
        format!("\u{276f} go\n\u{25cf} Bash(cat .env)\n  KEY=x\n{rule}\n\u{276f} \n{rule}");
    claude.shows("\u{2733} Ready", &window, 5);
    for t in [codex, claude] {
        assert_eq!(t.thread.state.word(), "error");
        let record = t.thread.record.page(0, usize::MAX).unwrap();
        assert!(!json!([t.thread.error, record]).to_string().contains("KEY"));
    }
}

#[test]
fn a_message_is_told_by_its_entry_only_if_that_can_be_no_other_s() {
    let mut told = Told::new();
    told.thread.sends("one  two\n");
    told.prompt("one two", &json!({}));
    assert_eq!(told.thread.taken, Some(told.thread.record.last()));

    // The one before is not taken yet, and has other words.
    told.thread.sends("first");
    told.thread.sends("second");
    told.prompt("first", &json!({}));
    assert_eq!(told.thread.taken, None);
    told.prompt("second", &json!({}));
    assert_eq!(told.thread.taken, Some(told.thread.record.last()));

    // It has the same: nothing tells whose either prompt is, nor that of a third.
    for _ in 0..3 {
        told.thread.sends("again");
    }
    for _ in 0..3 {
        told.prompt("again", &json!({}));
        assert_eq!(told.thread.taken, None);
    }

    // One that was never entered is none to be taken for another.
    told.thread.sends("blocked");
    told.thread.unsent();
    told.thread.sends("blocked");
    told.prompt("blocked", &json!({}));
    assert_eq!(told.thread.taken, Some(told.thread.record.last()));
}

/// As in a session that was opened again: the hook of its start went to the daemon before.
#[test]
fn a_helper_first_told_of_by_a_step_works_on_after_the_turn() {
    let mut t = Told::new();
    t.begin("Bash", &json!({"command": "ls"}), &who("a"));
    t.stop("waits", &json!({}));
    assert_eq!(t.of("a", "state"), "working");
    t.report("a");
    assert_eq!(t.of("a", "state"), "idle");
}

#[test]
fn what_cannot_be_shown_whole_is_not_allowed() {
    let mut t = Told::new();
    for text in ["x".repeat(WHOLE + 1), "short".to_owned()] {
        let (hook, other) = UnixStream::pair().unwrap();
        t.hooks.push(other);
        let asks = vec![questions::may(Kind::Permission, &text)];
        t.thread.takes(Event::Asks(asks), None, THREAD, hook, t.now);
    }
    let ids: Vec<_> = (t.thread.questions.open.iter())
        .map(|open| open.id.clone())
        .collect();
    let mut answer = |id: &str, word: &str| t.thread.answer(id, &Ok(vec![word.to_owned()]));
    assert!(answer(&ids[0], "Yes").unwrap_err().contains("too long"));
    assert_eq!(answer(&ids[0], "only the first"), Ok(()));
    assert_eq!(answer(&ids[1], "Yes"), Ok(()));
}

#[test]
fn what_began_in_a_turn_that_failed_is_left_running_too() {
    let mut t = Told::by(&Claude);
    let call = json!({"tool_name": "Bash", "tool_input": {"command": "make"}, "tool_use_id": "1"});
    for id in ["b1", "b2", "b3"] {
        t.done(&call, &json!({"backgroundTaskId": id}), &json!({}));
    }
    t.hook("StopFailure", &json!({}), json!({"error": "server_error"}));
    let left = |t: &Told| {
        t.thread
            .left
            .iter()
            .map(|left| left.id.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(left(&t), ["b1", "b2", "b3"]);
    assert_eq!(t.thread.left[0].what, "make");
    let over = "<task-notification>\n<task-id>b1</task-id>\n<status>completed</status>\n<summary>Background command \"Build &amp; test\" completed (exit code 0)</summary>\n</task-notification>";
    t.prompt(over, &json!({}));
    let with_words = over.replace("b1", "b3") + "\nAnd what of it?";
    t.prompt(&with_words, &json!({}));
    let stop =
        json!({"tool_name": "TaskStop", "tool_input": {"task_id": "b2"}, "tool_use_id": "2"});
    t.hook("PreToolUse", &json!({}), stop.clone());
    t.done(&stop, &json!({"task_id": "b2"}), &json!({}));
    assert!(left(&t).is_empty(), "{:?}", left(&t));
    let entries = t.thread.record.page(0, usize::MAX).unwrap();
    // Nobody else gave it that.
    let woken = entries.iter().find(|one| one["prompt"] == over).unwrap();
    let why = "Background command \"Build & test\" completed (exit code 0)";
    assert_eq!(woken["woken"], why);
    let typed = entries.iter().find(|one| one["prompt"] == with_words);
    assert!(typed.unwrap()["woken"].is_null());
    // What was stopped was a command, and no helper.
    let stops = entries.iter().filter(|one| one["tool"] == "TaskStop");
    let does: Vec<_> = stops
        .map(|one| (&one["does"], &one["with_helper"]))
        .collect();
    assert_eq!(does, [(&json!("other"), &Value::Null); 2]);
}

#[test]
fn a_usage_limit_ends_one_wait_and_is_over_when_its_words_say() {
    let limit = "› go\n\n■ You’ve hit your usage limit. Visit https://chatgpt.com/settings/usage to purchase more credits or try again\nat Jan 5th, 2099 3:45 PM.\n\n› Ask";
    let mut t = Told::new();
    t.shows("Ready", limit, 4);
    t.shows("Ready", limit, 4);
    assert_eq!(t.thread.word(), "limited");
    assert!(t.thread.tells() && t.thread.settled());
    t.thread.told = true;
    assert!(!t.thread.tells() && !t.thread.done());
    let over = t.thread.resets.unwrap();
    assert!(!t.thread.due(over - Duration::from_secs(1)) && t.thread.due(over));
    // A halt ends that too.
    t.thread.ended(None, t.now);
    assert_eq!(t.thread.word(), "interrupted");
    assert!(t.thread.settled() && !t.thread.due(over));

    let mut t = Told::by(&Claude);
    let mut fails = |error: &str, said: &str| {
        let failed = json!({"error": error, "last_assistant_message": said});
        t.prompt("go", &json!({}));
        t.hook("StopFailure", &json!({}), failed);
        // What its window offers then is no question.
        t.shows("✳ Claude Code", "❯ Buy more\n  Wait\n esc to cancel", 4);
        t.shows("✳ Claude Code", "❯ Buy more\n  Wait\n esc to cancel", 4);
        let wait = t
            .thread
            .resets
            .map(|at| at.duration_since(Timestamp::now()).as_secs());
        (t.thread.word(), wait)
    };
    let hit = "You've hit your session limit · resets";
    // One that is said to be over and is not is tried twice more.
    let over = format!("{hit} Jan 5th, 2020 3:45pm");
    // Those with no time are no tries.
    for _ in 0..3 {
        assert_eq!(fails("rate_limit", "You've hit a limit"), ("limited", None));
    }
    for wait in [Some(599), Some(599), None] {
        assert_eq!(fails("rate_limit", &over), ("limited", wait));
    }
    let (word, wait) = fails("rate_limit", &format!("{hit} Jan 5th, 2099 3:45pm"));
    assert!(word == "limited" && wait.unwrap() > 1_000_000);
    assert_eq!(fails("rate_limit", &over), ("limited", Some(599)));
    let spent =
        "You've hit your monthly spend limit · raise it at https://claude.ai/settings/usage";
    assert_eq!(fails("rate_limit", spent), ("limited", None));
    assert_eq!(fails("", spent), ("limited", None));
    // Else it is, and the turn failed.
    let many = "API Error: Rate limit reached";
    assert_eq!(fails("rate_limit", many), ("asks", None));
    assert_eq!(fails("server_error", &over), ("asks", None));
    assert_eq!(fails("", &format!("I read: {over}")), ("asks", None));
}

#[test]
fn messages_that_a_usage_limit_may_have_cost_are_told() {
    let mut t = Told::by(&Claude);
    t.prompt("and this", &json!({}));
    let failed =
        json!({"error": "rate_limit", "last_assistant_message": "You've hit your session limit"});
    t.hook("StopFailure", &json!({}), failed.clone());
    assert!(t.thread.restarts().ends_with("ended:\n- and this"));
    // Also if it was halted since.
    t.thread.ended(None, t.now);
    assert!(t.thread.restarts().contains("- and this"));
    t.prompt("go on", &json!({}));
    t.prompt("and that", &json!({}));
    t.stop("done", &json!({}));
    assert_eq!(t.thread.restarts(), "");
    // Of many the last.
    t.prompt("go on", &json!({}));
    for number in 0..8 {
        t.prompt(&format!("message {number}"), &json!({}));
    }
    t.hook("StopFailure", &json!({}), failed);
    let told = t.thread.restarts();
    assert!(!told.contains("message 2") && told.contains("message 3"));
    assert!(told.ends_with("- message 7\nand 3 earlier ones"), "{told}");
}
