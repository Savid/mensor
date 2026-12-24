//! The harness against a fake phone: each command's reply, the guard on every path, and goldens of what a look sees.

use std::fmt::Write as _;
use std::path::Path;

use harness_kit::{Reason, Reply};
use serde_json::{Value, json};

use super::*;
use crate::fake::{self, Screen};

const SETTINGS: &str = "com.android.settings";
const SETTINGS_TITLE: &str = "com.android.settings/com.android.settings.Settings";
const LAUNCHER: &str = "com.android.launcher3";
const LAUNCHER_TITLE: &str =
    "com.android.launcher3/com.android.launcher3.uioverrides.QuickstepLauncher";
const CHAT: &str = "org.example.chat";

/// `uiautomator dump --compressed` of Settings, with every text, description and hint replaced.
const SETTINGS_XML: &str = include_str!("../tests/fixtures/settings.xml");

fn bars(front: fake::Listed<'static>) -> Vec<fake::Listed<'static>> {
    vec![
        ("com.android.systemui", "StatusBar", true),
        (LAUNCHER, LAUNCHER_TITLE, false),
        front,
        ("com.android.systemui", "NavigationBar0", true),
    ]
}

/// A button: its package, resource id, text, and bounds as left, top, right and bottom.
type Button<'a> = (&'a str, &'a str, &'a str, (u32, u32, u32, u32));

fn xml(nodes: &[Button<'_>]) -> String {
    let mut out = String::from("<?xml version='1.0' ?><hierarchy rotation=\"0\">");
    for (package, id, text, (x1, y1, x2, y2)) in nodes {
        let _ = write!(
            out,
            "<node text=\"{text}\" resource-id=\"{id}\" class=\"android.widget.Button\" package=\"{package}\" content-desc=\"\" clickable=\"true\" enabled=\"true\" bounds=\"[{x1},{y1}][{x2},{y2}]\" />"
        );
    }
    out.push_str("</hierarchy>");
    out
}

fn app(package: &'static str, activity: &'static str, title: &'static str, xml: String) -> Screen {
    Screen {
        window: fake::dumpsys(
            title,
            Some((activity, 41)),
            &bars((package, title, true)),
            false,
        ),
        xml: Ok(xml),
    }
}

fn settings() -> Screen {
    app(
        SETTINGS,
        "com.android.settings/.Settings",
        SETTINGS_TITLE,
        SETTINGS_XML.to_owned(),
    )
}

fn sub() -> Screen {
    app(
        SETTINGS,
        "com.android.settings/.SubSettings",
        "com.android.settings/com.android.settings.SubSettings",
        xml(&[
            (SETTINGS, "", "Text 21", (0, 300, 1440, 500)),
            (SETTINGS, "", "Text 22", (0, 500, 1440, 700)),
        ]),
    )
}

fn chat() -> Screen {
    app(
        CHAT,
        "org.example.chat/org.example.chat.ui.LaunchActivity",
        "org.example.chat/org.example.chat.ui.LaunchActivity",
        xml(&[(CHAT, "", "Text 31", (0, 300, 1440, 500))]),
    )
}

fn home() -> Screen {
    let mut windows = bars((LAUNCHER, LAUNCHER_TITLE, true));
    windows.remove(1);
    Screen {
        window: fake::dumpsys(
            LAUNCHER_TITLE,
            Some(("com.android.launcher3/.uioverrides.QuickstepLauncher", 1)),
            &windows,
            false,
        ),
        xml: Ok(xml(&[(
            LAUNCHER,
            "com.android.launcher3:id/workspace",
            "Text 41",
            (0, 300, 1440, 500),
        )])),
    }
}

fn shade() -> Screen {
    let mut windows = bars((SETTINGS, SETTINGS_TITLE, true));
    windows.push(("com.android.systemui", "NotificationShade", true));
    Screen {
        window: fake::dumpsys(
            "NotificationShade",
            Some(("com.android.settings/.Settings", 41)),
            &windows,
            false,
        ),
        xml: Ok(xml(&[(
            "com.android.systemui",
            "",
            "Text 51",
            (0, 300, 1440, 500),
        )])),
    }
}

/// A phone in Settings that can also show the screens above, by name.
fn phone() -> Phone<fake::Phone> {
    let mut device = fake::Phone::new(
        vec![
            ("settings", settings()),
            ("sub", sub()),
            ("chat", chat()),
            ("home", home()),
            ("shade", shade()),
        ],
        "settings",
    );
    device.moves = vec![
        ("cmd input tap", "settings", "sub"),
        ("cmd input keyevent KEYCODE_BACK", "sub", "settings"),
        ("cmd input keyevent KEYCODE_BACK", "settings", "home"),
        ("cmd input keyevent KEYCODE_HOME", "*", "home"),
        ("cmd activity start-activity", "home", "settings"),
        ("cmd input swipe", "shade", "settings"),
    ];
    Phone::with(device)
}

/// The startup policy most tests run under: the chat app denied.
const DENY: &str = r#"{"deny": ["org.example.chat"]}"#;

/// Runs one command as the daemon would, under the startup policy `policy`: its command line checked against its
/// spec. A `--deny PACKAGE` among `args` is added to the policy for this call.
fn call_in(phone: &mut Phone<fake::Phone>, policy: &str, command: &str, args: &[&str]) -> Reply {
    let mut deny = Vec::new();
    let mut rest = Vec::new();
    let mut words = args.iter();
    while let Some(&word) = words.next() {
        if word == "--deny" {
            deny.push(*words.next().unwrap());
        } else {
            rest.push(word.to_owned());
        }
    }
    let specs = harness_kit::specs::<Phone>();
    let spec = specs.iter().find(|s| s.name == command).unwrap();
    let input = harness_kit::spec::from_command_line(spec, &rest).unwrap();
    let args = spec.check(input).unwrap();
    let policy_spec = <Phone as harness_kit::Harness>::policy_spec();
    let policy =
        harness_kit::policy::check(&policy_spec, &serde_json::from_str(policy).unwrap()).unwrap();
    deny.extend(policy.texts("deny"));
    phone.policy = Policy::new(&deny);
    phone.command(command, &args)
}

/// A command under no startup policy but the `--deny` among `args`.
fn call(phone: &mut Phone<fake::Phone>, command: &str, args: &[&str]) -> Reply {
    call_in(phone, "{}", command, args)
}

/// A command under the startup policy `DENY`.
fn guarded(phone: &mut Phone<fake::Phone>, command: &str, args: &[&str]) -> Reply {
    call_in(phone, DENY, command, args)
}

fn device(phone: &mut Phone<fake::Phone>) -> &mut fake::Phone {
    &mut phone.device.run
}

/// The policy's options, then the command's: an operand ends the options.
fn with<'a>(args: &[&'a str], policy: &[&'a str]) -> Vec<&'a str> {
    let mut all = policy.to_vec();
    all.extend_from_slice(args);
    all
}

/// `at` is the session's clock: it is zeroed, so a golden does not depend on how fast the test ran.
fn zero_at(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (key, v) in map.iter_mut() {
                if key == "at" {
                    *v = json!(0);
                } else {
                    zero_at(v);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(zero_at),
        _ => {}
    }
}

fn golden(name: &str, reply: &Reply) {
    let mut facts = Value::Object(reply.facts.clone());
    zero_at(&mut facts);
    let facts = serde_json::to_string_pretty(&facts).unwrap();
    let events: Vec<String> = reply
        .trace
        .iter()
        .map(|e| {
            format!(
                "{}: {}",
                e.event,
                e.text.split(" in ").next().unwrap_or_default()
            )
        })
        .collect();
    let text = format!(
        "{}: {}\n--- view\n{}--- facts\n{facts}\n--- trace\n{}\n",
        reply.reason().name(),
        reply.stopped.detail,
        reply.view,
        events.join("\n")
    );
    harness_kit::golden::check(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/goldens"),
        name,
        &text,
    )
    .unwrap();
}

#[test]
fn a_look_lists_what_is_in_front_and_its_elements() {
    let mut phone = phone();
    let reply = guarded(&mut phone, "look", &[]);
    assert_eq!(reply.reason(), Reason::Done, "{}", reply.stopped.detail);
    golden("look.settings", &reply);
    assert_eq!(reply.facts["elements"]["source"], "seen");
    assert_eq!(reply.facts["screen"], json!([743, 1568]));
    // Read-only: nothing was acted on.
    assert!(device(&mut phone).acts().is_empty());
}

#[test]
fn ids_from_a_look_are_tapped_in_the_next_request() {
    let mut phone = phone();
    guarded(&mut phone, "look", &[]);
    // A screenshot between them leaves the elements remembered.
    device(&mut phone).capture = raw(4, 4);
    let shot = guarded(&mut phone, "screenshot", &[]);
    assert_eq!(shot.reason(), Reason::Done, "{}", shot.stopped.detail);
    let tap = guarded(&mut phone, "tap", &["e3"]);
    assert_eq!(tap.reason(), Reason::Done, "{}", tap.stopped.detail);
    golden("tap.settings", &tap);
    let table = Table::read(
        &tree::parse(SETTINGS_XML).unwrap(),
        &window::parse(&settings().window).unwrap(),
        false,
        None,
    );
    let (x, y) = table.centres[2];
    assert_eq!(
        device(&mut phone).acts(),
        [format!("cmd input tap {x} {y}")]
    );
    assert_eq!(
        tap.facts["foreground"]["value"],
        "com.android.settings/.SubSettings"
    );
    assert_eq!(tap.facts["changed"], true);
    // The ids are the sub page's now.
    let again = guarded(&mut phone, "tap", &["e9"]);
    assert_eq!(again.reason(), Reason::Refused);
    assert!(
        again.stopped.detail.contains("no element e9"),
        "{}",
        again.stopped.detail
    );
}

#[test]
fn ids_do_not_outlive_an_action_or_a_change_of_front() {
    let mut phone = phone();
    guarded(&mut phone, "look", &[]);
    let blind = guarded(&mut phone, "tap", &["--no_look", "--x", "1", "--y", "1"]);
    assert_eq!(blind.reason(), Reason::Done, "{}", blind.stopped.detail);
    assert_eq!(blind.facts["elements"]["source"], "unknown");
    let tap = call(&mut phone, "tap", &["e1"]);
    assert_eq!(tap.reason(), Reason::Refused);
    assert!(tap.stopped.detail.contains("look first"));
    // Another hand moved the screen since the look: a wait that lists nothing does not list what was there.
    let mut phone = self::phone();
    call(&mut phone, "look", &[]);
    device(&mut phone).now = "sub";
    let wait = call(&mut phone, "wait", &["--no_look"]);
    assert!(!wait.view.contains("Text 1"), "{}", wait.view);
    let tap = call(&mut phone, "tap", &["e1"]);
    assert_eq!(tap.reason(), Reason::Changed);
    assert_eq!(tap.facts["input_sent"], false);
    assert_eq!(tap.facts["elements"]["source"], "seen");
    assert!(tap.view.contains("Text 21"));
    assert!(device(&mut phone).acts().is_empty());
}

#[test]
fn an_action_that_brings_another_app_in_front_stops_changed() {
    let mut phone = phone();
    let back = call(&mut phone, "key", &["back"]);
    // Back leaves: the home screen in front is what it was for.
    assert_eq!(back.reason(), Reason::Done);
    let mut phone = self::phone();
    device(&mut phone)
        .moves
        .insert(0, ("cmd input tap", "settings", "home"));
    let tap = call(&mut phone, "tap", &["--x", "10", "--y", "10"]);
    assert_eq!(tap.reason(), Reason::Changed);
    assert!(
        tap.stopped
            .detail
            .contains("com.android.launcher3 is in front now"),
        "{}",
        tap.stopped.detail
    );
    // A launch expects its app.
    let launch = guarded(&mut phone, "launch", &[SETTINGS]);
    assert_eq!(launch.reason(), Reason::Done, "{}", launch.stopped.detail);
    assert_eq!(launch.stopped.detail, "launched com.android.settings");
}

#[test]
fn a_deny_list_denies_the_packages_under_each_and_lets_back_through() {
    let mut phone = phone();
    device(&mut phone).now = "chat";
    let deny = ["--deny", "org.example.ch"];
    assert_eq!(
        call(&mut phone, "look", &deny).reason(),
        Reason::Done,
        "org.example.chat is not under org.example.ch"
    );
    let deny = ["--deny", "org.example"];
    assert_eq!(
        call(&mut phone, "look", &deny).reason(),
        Reason::Refused,
        "org.example.chat is under org.example"
    );
    let deny = ["--deny", " org.example.chat "];
    let look = call(&mut phone, "look", &deny);
    assert_eq!(look.reason(), Reason::Refused);
    assert!(
        look.stopped
            .detail
            .contains("org.example.chat is on the screen")
    );
    assert_eq!(look.facts["foreground"]["source"], "seen");
    assert_eq!(look.facts["elements"]["source"], "unknown");
    assert!(!look.view.contains("Text 31"));
    let typed = call(&mut phone, "type", &with(&["hello"], &deny));
    assert_eq!(typed.reason(), Reason::Refused);
    assert!(device(&mut phone).acts().is_empty());
    let mut web = chat();
    web.window = web.window.replace(CHAT, "org.example.chat.web");
    device(&mut phone).screens.push(("web", web));
    device(&mut phone).now = "web";
    assert_eq!(call(&mut phone, "look", &deny).reason(), Reason::Refused);
}

#[test]
fn an_action_that_opens_the_shade_stops_changed_there() {
    let mut phone = phone();
    device(&mut phone)
        .moves
        .insert(0, ("cmd input swipe", "settings", "shade"));
    let swipe = guarded(
        &mut phone,
        "swipe",
        &[
            "--from_x", "300", "--from_y", "0", "--to_x", "300", "--to_y", "900",
        ],
    );
    assert_eq!(swipe.reason(), Reason::Changed, "{}", swipe.stopped.detail);
    assert_eq!(swipe.code, 2);
}

#[test]
fn what_comes_in_front_while_the_screen_is_read_is_checked() {
    let mut phone = phone();
    device(&mut phone).after_tree = Some("chat");
    let look = call(&mut phone, "look", &["--deny", CHAT]);
    assert_eq!(look.reason(), Reason::Refused);
    device(&mut phone).now = "settings";
    device(&mut phone).capture = raw(4, 4);
    device(&mut phone).after_capture = Some("chat");
    let shot = call(&mut phone, "screenshot", &["--deny", CHAT]);
    assert_eq!(shot.reason(), Reason::Refused);
    assert!(
        shot.stopped.detail.contains("it is denied"),
        "{}",
        shot.stopped.detail
    );
    assert!(shot.media.is_empty());
}

#[test]
fn windows_that_cannot_be_trusted_are_refused() {
    let mut phone = phone();
    let mut forged = settings();
    forged.window = forged.window.replace(
        "  Window #1 Window{a1 u0 ",
        "  Window #1 Window{a1 u0 Evil\nat the margin ",
    );
    device(&mut phone).screens.push(("forged", forged));
    device(&mut phone).now = "forged";
    // Without a deny list, stable unreadable metadata need not block a named tap.
    call(&mut phone, "look", &[]);
    let open = call(&mut phone, "tap", &["--settle_ms", "0", "e1"]);
    assert_eq!(open.reason(), Reason::Done, "{}", open.stopped.detail);
    let look = call(&mut phone, "look", &["--deny", CHAT]);
    assert_eq!(look.reason(), Reason::Refused);
    assert!(
        look.stopped.detail.contains("cannot be told"),
        "{}",
        look.stopped.detail
    );
    let tap = call(
        &mut phone,
        "tap",
        &with(&["--x", "1", "--y", "1"], &["--deny", CHAT]),
    );
    assert_eq!(tap.reason(), Reason::Refused);
}

#[test]
fn each_step_of_a_type_checks_what_is_in_front() {
    let mut phone = phone();
    device(&mut phone).moves.clear();
    guarded(&mut phone, "look", &[]);
    let typed = guarded(
        &mut phone,
        "type",
        &["--element", "e3", "--submit", "hi there"],
    );
    assert_eq!(typed.reason(), Reason::Done, "{}", typed.stopped.detail);
    let acts = device(&mut phone).acts().len();
    assert_eq!(acts, 3);
    assert!(
        device(&mut phone)
            .ran
            .contains(&"cmd input text hi%sthere".to_owned())
    );
    // The tap brings a denied app in front: the text is never typed into it.
    let mut phone = self::phone();
    guarded(&mut phone, "look", &[]);
    device(&mut phone)
        .moves
        .insert(0, ("cmd input tap", "settings", "chat"));
    let typed = guarded(&mut phone, "type", &["--element", "e3", "secret"]);
    assert_eq!(typed.reason(), Reason::Guard, "{}", typed.stopped.detail);
    assert!(
        typed.stopped.detail.starts_with("after 1 of 2 steps ran"),
        "{}",
        typed.stopped.detail
    );
    assert!(
        !device(&mut phone)
            .ran
            .iter()
            .any(|r| r.starts_with("cmd input text"))
    );
}

#[test]
fn a_tap_by_text_takes_the_one_element_showing_it_or_refuses() {
    let tap = |text: &str| {
        let mut phone = phone();
        guarded(&mut phone, "look", &[]);
        let reply = guarded(&mut phone, "tap", &["--settle_ms", "0", "--text", text]);
        (reply, device(&mut phone).acts().len())
    };
    let centre = |i: usize| {
        let table = Table::read(
            &tree::parse(SETTINGS_XML).unwrap(),
            &window::parse(&settings().window).unwrap(),
            false,
            None,
        );
        table.centres[i]
    };
    // The whole of a label wins over the labels that hold it (Text 12, Text 16, ...); case is ignored.
    let mut phone = phone();
    guarded(&mut phone, "look", &[]);
    let whole = guarded(&mut phone, "tap", &["--settle_ms", "0", "--text", "text 1"]);
    assert_eq!(whole.reason(), Reason::Done, "{}", whole.stopped.detail);
    let (x, y) = centre(0);
    assert_eq!(
        device(&mut phone).acts(),
        [format!("cmd input tap {x} {y}")]
    );
    let (within, _) = tap("Text 3");
    assert_eq!(within.reason(), Reason::Done, "{}", within.stopped.detail);
    // Two elements hold it, or none: nothing is tapped, and the caller is told which.
    let (several, acts) = tap("Text 2");
    assert_eq!((several.reason(), acts), (Reason::Refused, 0));
    assert!(
        several.stopped.detail.contains("(e3, e12)"),
        "{}",
        several.stopped.detail
    );
    let (none, acts) = tap("Text 99");
    assert_eq!((none.reason(), acts), (Reason::Refused, 0));
    // What came on the screen since the look is found, and what is on neither is told with what is there now.
    let mut phone = self::phone();
    guarded(&mut phone, "look", &[]);
    device(&mut phone).now = "sub";
    let gone = guarded(&mut phone, "tap", &["--text", "Text 99"]);
    assert_eq!(gone.reason(), Reason::Changed);
    assert!(gone.view.contains("Text 21"), "{}", gone.view);
    device(&mut phone).now = "settings";
    let came = guarded(&mut phone, "tap", &["--settle_ms", "0", "--text", "Text 5"]);
    assert_eq!(came.reason(), Reason::Done, "{}", came.stopped.detail);
    assert_eq!(
        came.stopped.detail, "tapped view \"Text 4 · Text 5\"",
        "what was tapped is said, not what was asked for"
    );
    // Of several, the one that can be tapped.
    let mut nodes = vec![tree::Node::default(); 2];
    for node in &mut nodes {
        node.text = "Wi-Fi".to_owned();
        node.flags.clickable = false;
        node.bounds = Rect::of(1, 1, 50, 50);
    }
    nodes[1].flags.clickable = true;
    let table = Table::read(
        &nodes,
        &window::parse(&settings().window).unwrap(),
        true,
        None,
    );
    assert_eq!(table.find("wi-fi"), Ok(1));
}

/// `steps` as the daemon gets it: its JSON on the command line.
fn steps(phone: &mut Phone<fake::Phone>, steps: &Value) -> Reply {
    guarded(phone, "steps", &["--steps", &steps.to_string()])
}

#[test]
fn steps_run_in_turn_and_stop_at_the_first_not_done() {
    let mut phone = phone();
    let all = json!([
        {"cmd": "look"},
        {"cmd": "tap", "text": "Text 3", "settle_ms": 0},
        {"cmd": "wait", "text": "Text 22"},
        {"cmd": "key", "key": "back", "settle_ms": 0},
    ]);
    let reply = steps(&mut phone, &all);
    assert_eq!(reply.reason(), Reason::Done, "{}", reply.stopped.detail);
    assert_eq!(reply.stopped.detail, "ran 4 steps");
    let events: Vec<&str> = reply.trace.iter().map(|e| e.event.as_str()).collect();
    assert_eq!(events, ["1 look", "2 tap", "3 wait", "4 key"]);
    assert_eq!(device(&mut phone).acts().len(), 2);
    // What the look showed, then the last step's view.
    assert_eq!(
        reply.view.matches("e1 view \"Text 1\"").count(),
        2,
        "{}",
        reply.view
    );
    assert_eq!(reply.facts["steps"], json!({"ran": 4, "of": 4}));
    // Changed is said of the whole run, which ends where it began.
    assert_eq!(steps(&mut phone, &all).facts["changed"], false);
    // A text that does not show ends the run there: back is not pressed.
    let mut phone = self::phone();
    let mut short = all.clone();
    short[2] = json!({"cmd": "wait", "text": "Text 99", "timeout_ms": 1});
    let reply = steps(&mut phone, &short);
    assert_eq!(reply.reason(), Reason::Bound, "{}", reply.stopped.detail);
    assert!(
        reply.stopped.detail.starts_with("step 3 of 4: "),
        "{}",
        reply.stopped.detail
    );
    assert_eq!(device(&mut phone).acts().len(), 1);
    assert_eq!(reply.facts["steps"], json!({"ran": 3, "of": 4}));
}

#[test]
fn every_step_is_checked_before_any_runs_and_each_under_the_policy() {
    let mut phone = phone();
    let reply = steps(
        &mut phone,
        &json!([{"cmd": "key", "key": "back"}, {"cmd": "key"}]),
    );
    assert_eq!(reply.reason(), Reason::Refused);
    assert!(
        reply.stopped.detail.contains("step 2: key needs key"),
        "{}",
        reply.stopped.detail
    );
    let reply = steps(
        &mut phone,
        &json!([{"cmd": "launch", "package": "a.b", "text": "x"}]),
    );
    assert_eq!(reply.reason(), Reason::Refused);
    assert!(
        reply.stopped.detail.contains("step 1: launch takes only"),
        "{}",
        reply.stopped.detail
    );
    assert!(device(&mut phone).acts().is_empty());
    // A step carries no policy: only the daemon's applies.
    let specs = harness_kit::specs::<Phone>();
    let spec = specs.iter().find(|s| s.name == "steps").unwrap();
    let widened = json!({"steps": [{"cmd": "look", "allow": [CHAT]}]});
    assert!(spec.check(widened.as_object().unwrap().clone()).is_err());
    // An id would be of a listing its caller has not seen.
    let reply = steps(
        &mut phone,
        &json!([{"cmd": "look"}, {"cmd": "tap", "element": "e1"}]),
    );
    assert_eq!(reply.reason(), Reason::Refused);
    assert!(device(&mut phone).acts().is_empty());
    // More images than a reply carries would lose the reply, and what was done with it.
    let shots = json!([{"cmd": "screenshot"}, {"cmd": "screenshot"}, {"cmd": "screenshot"},
        {"cmd": "screenshot"}, {"cmd": "screenshot"}]);
    assert_eq!(steps(&mut phone, &shots).reason(), Reason::Refused);
    // Each step goes through the policy: a denied launch after a look is refused, and nothing is pressed.
    let reply = steps(
        &mut phone,
        &json!([{"cmd": "look"}, {"cmd": "launch", "package": CHAT}]),
    );
    assert_eq!(reply.reason(), Reason::Guard, "{}", reply.stopped.detail);
    assert!(
        reply
            .stopped
            .detail
            .starts_with("after 1 of 2 steps ran: step 2 was refused"),
        "{}",
        reply.stopped.detail
    );
    assert!(device(&mut phone).acts().is_empty());
}

#[test]
fn a_point_past_the_screen_is_refused_not_moved_to_its_edge() {
    let mut phone = phone();
    let past = [
        "--from_x", "9", "--from_y", "9", "--to_x", "744", "--to_y", "9",
    ];
    for (command, args) in [("tap", &["--x", "744", "--y", "9"][..]), ("swipe", &past)] {
        let reply = call(&mut phone, command, args);
        assert_eq!(reply.reason(), Reason::Refused);
        assert!(
            reply.stopped.detail.contains("743x1568"),
            "{}",
            reply.stopped.detail
        );
    }
    assert!(device(&mut phone).acts().is_empty());
}

#[test]
fn typing_with_no_field_in_focus_says_so() {
    let mut phone = phone();
    let reply = call(&mut phone, "type", &["words"]);
    assert_eq!(reply.reason(), Reason::Done);
    assert!(
        reply.stopped.detail.contains("no element listed has focus"),
        "{}",
        reply.stopped.detail
    );
}

#[test]
fn only_what_input_text_can_type_is_typed() {
    let mut phone = phone();
    for text in ["naïve", "two\tthings"] {
        let reply = call(&mut phone, "type", &[text]);
        assert_eq!(reply.reason(), Reason::Refused, "{text}");
    }
    // Its length is in characters: what is wrong with 300 of them is that they cannot be typed.
    let reply = call(&mut phone, "type", &["é".repeat(300).as_str()]);
    assert!(
        reply.stopped.detail.contains("cannot be typed"),
        "{}",
        reply.stopped.detail
    );
    assert!(device(&mut phone).acts().is_empty());
}

#[test]
fn a_wait_ends_when_the_text_shows_or_the_screen_changes() {
    let mut phone = phone();
    device(&mut phone).after_tree = Some("sub");
    let wait = guarded(
        &mut phone,
        "wait",
        &["--text", "text 21", "--timeout_ms", "5000"],
    );
    assert_eq!(wait.reason(), Reason::Done, "{}", wait.stopped.detail);
    assert!(wait.view.contains("Text 21"));
    let gone = guarded(
        &mut phone,
        "wait",
        &["--gone", "Text 21", "--timeout_ms", "300"],
    );
    assert_eq!(gone.reason(), Reason::Bound);
    assert!(gone.stopped.detail.contains("still on the screen"));
    // With no target, a change since the last view ends it: here, a key pressed without looking.
    guarded(&mut phone, "key", &["--no_look", "back"]);
    let changed = guarded(&mut phone, "wait", &["--timeout_ms", "2000"]);
    assert_eq!(
        changed.reason(),
        Reason::Changed,
        "{}",
        changed.stopped.detail
    );
    let still = guarded(&mut phone, "wait", &["--timeout_ms", "300"]);
    assert_eq!(still.reason(), Reason::Bound);
    assert_eq!(still.stopped.detail, "nothing changed in 300 ms");
}

#[test]
fn a_wait_for_nothing_on_a_settled_screen_ends_without_its_timeout() {
    let mut phone = phone();
    guarded(&mut phone, "look", &[]);
    let started = std::time::Instant::now();
    let wait = guarded(&mut phone, "wait", &["--timeout_ms", "4000"]);
    assert_eq!(wait.reason(), Reason::Done, "{}", wait.stopped.detail);
    assert_eq!(
        wait.stopped.detail,
        "nothing changed; the screen is settled"
    );
    // About a second of an unchanged screen, viewed again and again with no fast reader to say it is quiet.
    let took = started.elapsed();
    assert!(took >= std::time::Duration::from_secs(1), "{took:?}");
    assert!(took < std::time::Duration::from_millis(2500), "{took:?}");
}

#[test]
fn a_wait_for_nothing_asks_the_reader_for_a_quiet_screen() {
    let reads = (0..5)
        .map(|_| Ok((SETTINGS_XML.to_owned(), true)))
        .collect();
    let (mut phone, fake) = with_working_reader(reads, Some(settles()));
    let started = std::time::Instant::now();
    let wait = guarded(&mut phone, "wait", &["--no_look", "--timeout_ms", "4000"]);
    assert_eq!(wait.reason(), Reason::Done, "{}", wait.stopped.detail);
    assert_eq!(
        wait.stopped.detail,
        "nothing changed; the screen is settled"
    );
    // The reader said it was quiet: no second of views besides.
    assert!(started.elapsed() < std::time::Duration::from_millis(900));
    let asked = fake.asked.lock().unwrap().clone();
    let quiet: Vec<_> = asked.iter().filter(|a| a.starts_with("quiet ")).collect();
    assert_eq!(quiet.len(), 1, "{asked:?}");
    assert!(quiet[0].starts_with("quiet 1000 "), "{asked:?}");
    assert!(
        wait.trace
            .iter()
            .any(|e| e.event == "quiet" && e.text.starts_with("quiet in")),
        "{:?}",
        wait.trace
    );
    // A text to wait for still waits for the text, not for quiet.
    fake.asked.lock().unwrap().clear();
    let gone = guarded(
        &mut phone,
        "wait",
        &["--gone", "Nothing such", "--timeout_ms", "300"],
    );
    assert_ne!(gone.reason(), Reason::Refused, "{}", gone.stopped.detail);
    assert!(
        !fake
            .asked
            .lock()
            .unwrap()
            .iter()
            .any(|a| a.starts_with("quiet")),
        "{:?}",
        fake.asked.lock().unwrap()
    );
}

#[test]
fn a_wait_for_nothing_on_a_screen_that_never_goes_quiet_says_so() {
    let works = Works {
        settles: false,
        ..Works::default()
    };
    let (mut phone, _) = with_working_reader(vec![], Some(works));
    guarded(&mut phone, "key", &["--key", "home", "--no_look"]);
    let wait = guarded(&mut phone, "wait", &["--no_look", "--timeout_ms", "600"]);
    assert_eq!(wait.reason(), Reason::Bound, "{}", wait.stopped.detail);
    assert!(
        wait.stopped.detail.contains("kept moving"),
        "{}",
        wait.stopped.detail
    );
}

#[test]
fn a_view_that_fails_after_an_action_does_not_fail_the_action() {
    let mut phone = phone();
    let mut moving = sub();
    moving.xml = Err("uiautomator failed: ERROR: could not get idle state.".to_owned());
    device(&mut phone).screens.push(("moving", moving));
    device(&mut phone).capture = raw(1440, 3040);
    device(&mut phone)
        .moves
        .insert(0, ("cmd input tap", "settings", "moving"));
    let tap = guarded(&mut phone, "tap", &["--x", "5", "--y", "5"]);
    assert_eq!(tap.reason(), Reason::Done, "{}", tap.stopped.detail);
    assert!(
        tap.facts["look_failed"]
            .as_str()
            .unwrap()
            .contains("A screenshot still works")
    );
    let look = guarded(&mut phone, "look", &[]);
    assert_eq!(look.reason(), Reason::Bound, "{}", look.stopped.detail);
    assert_eq!(look.facts["settled"], json!(false));
    assert_eq!(look.media.len(), 1, "the unsettled screen is shown instead");
    assert_eq!(look.media[0].problem(), None);
}

#[test]
fn an_unsettled_screen_is_shown_only_under_the_guard() {
    let mut phone = phone();
    let mut moving = sub();
    moving.xml = Err("uiautomator failed: ERROR: could not get idle state.".to_owned());
    device(&mut phone).screens.push(("moving", moving));
    device(&mut phone).capture = raw(1440, 3040);
    device(&mut phone)
        .moves
        .insert(0, ("cmd input tap", "settings", "moving"));
    let tap = guarded(&mut phone, "tap", &["--x", "5", "--y", "5"]);
    assert_eq!(tap.reason(), Reason::Done, "{}", tap.stopped.detail);
    assert_eq!(tap.facts["settled"], json!(false));
    assert_eq!(tap.media.len(), 1);
}

fn raw(width: u32, height: u32) -> Vec<u8> {
    let mut raw = Vec::new();
    for word in [width, height, 1, 0] {
        raw.extend_from_slice(&word.to_le_bytes());
    }
    for i in 0..width * height {
        raw.extend_from_slice(&[(i * 7).to_le_bytes()[0], 100, 200, 255]);
    }
    raw
}

#[test]
fn a_screenshot_is_a_png_one_pixel_a_screen_unit() {
    let mut phone = phone();
    device(&mut phone).capture = raw(1440, 3040);
    let shot = guarded(&mut phone, "screenshot", &[]);
    assert_eq!(shot.reason(), Reason::Done, "{}", shot.stopped.detail);
    assert_eq!(shot.media.len(), 1);
    let media = &shot.media[0];
    assert_eq!((media.width, media.height), (743, 1568));
    assert_eq!(media.problem(), None);
    assert_eq!(shot.facts["image"], json!([743, 1568]));
    // A region at the edge keeps the last pixel.
    let region = guarded(
        &mut phone,
        "screenshot",
        &[
            "--x", "700", "--y", "1500", "--width", "43", "--height", "68",
        ],
    );
    assert_eq!(region.reason(), Reason::Done, "{}", region.stopped.detail);
    assert_eq!((region.media[0].width, region.media[0].height), (83, 132));
    let partial = guarded(&mut phone, "screenshot", &["--x", "7"]);
    assert_eq!(partial.reason(), Reason::Refused);
}

#[test]
fn an_open_policy_reads_and_works_anything() {
    let mut phone = phone();
    device(&mut phone).now = "chat";
    let look = call(&mut phone, "look", &[]);
    assert_eq!(look.reason(), Reason::Done);
}

#[test]
fn a_startup_policy_with_a_blank_name_does_not_start() {
    let policy = |json: &str| {
        let spec = <Phone as harness_kit::Harness>::policy_spec();
        harness_kit::policy::check(&spec, &serde_json::from_str(json).unwrap()).unwrap()
    };
    let open = |json: &str| {
        <Phone as harness_kit::Harness>::open(Path::new("."), &policy(json)).map(|_| ())
    };
    assert!(
        open(r#"{"deny": [" "]}"#)
            .unwrap_err()
            .contains("without spaces")
    );
    assert!(open(r#"{"deny": ["org.example.chat "]}"#).is_err());
    assert!(open(r#"{"deny": ["org.example.chat"]}"#).is_ok());
}

fn waking() -> Phone<fake::Phone> {
    let mut phone = phone();
    phone.wake = true;
    phone
}

fn presses(phone: &mut Phone<fake::Phone>) -> Vec<String> {
    device(phone)
        .ran
        .iter()
        .filter(|l| {
            l.starts_with("cmd input")
                || l.starts_with("cmd window")
                || l.starts_with("cmd activity")
        })
        .cloned()
        .collect()
}

#[test]
fn a_screen_that_is_off_is_woken_and_the_command_runs() {
    let mut phone = waking();
    device(&mut phone).lock = (false, true, false);
    let look = guarded(&mut phone, "look", &[]);
    assert_eq!(look.reason(), Reason::Done, "{}", look.stopped.detail);
    assert_eq!(look.facts["woke"], json!(true));
    assert!(look.trace.iter().any(|e| e.event == "wake"));
    assert!(look.trace.iter().any(|e| e.event == "unlock"));
    assert_eq!(
        presses(&mut phone),
        [
            "cmd input keyevent KEYCODE_WAKEUP",
            "cmd window dismiss-keyguard"
        ]
    );
}

#[test]
fn a_lock_screen_that_is_not_secure_is_dismissed() {
    let mut phone = waking();
    device(&mut phone).lock = (true, true, false);
    let shot_phone = &mut phone;
    device(shot_phone).capture = raw(1440, 3040);
    let shot = guarded(shot_phone, "screenshot", &[]);
    assert_eq!(shot.reason(), Reason::Done, "{}", shot.stopped.detail);
    assert_eq!(shot.facts["woke"], json!(true));
    assert_eq!(shot.media.len(), 1);
    assert_eq!(presses(&mut phone), ["cmd window dismiss-keyguard"]);
}

#[test]
fn a_secure_lock_screen_is_refused_and_nothing_is_pressed() {
    for (awake, showing) in [(false, true), (true, true)] {
        let mut phone = waking();
        device(&mut phone).lock = (awake, showing, true);
        let tap = guarded(&mut phone, "tap", &["--x", "5", "--y", "5"]);
        assert_eq!(tap.reason(), Reason::Refused, "{}", tap.stopped.detail);
        assert!(tap.stopped.detail.contains("PIN, pattern or password"));
        assert!(presses(&mut phone).is_empty(), "{:?}", presses(&mut phone));
    }
}

#[test]
fn an_unlocked_secure_phone_runs_the_command_without_waking() {
    let mut phone = waking();
    device(&mut phone).lock = (true, false, true);
    let look = guarded(&mut phone, "look", &[]);
    assert_eq!(look.reason(), Reason::Done, "{}", look.stopped.detail);
    assert!(look.facts.get("woke").is_none());
    assert!(presses(&mut phone).is_empty());
}

#[test]
fn without_wake_a_sleeping_screen_is_left_alone() {
    let mut phone = phone();
    device(&mut phone).lock = (false, true, false);
    let _ = guarded(&mut phone, "look", &[]);
    assert!(
        !device(&mut phone)
            .ran
            .iter()
            .any(|l| l == "dumpsys window policy")
    );
    assert!(presses(&mut phone).is_empty());
}

#[test]
fn the_keyguard_is_read_from_dumpsys_window_policy() {
    let text = "    KeyguardServiceDelegate\n      showing=true\n      secure=false\n      screenState=SCREEN_STATE_OFF\n      interactiveState=INTERACTIVE_STATE_SLEEP\n      KeyguardStateMonitor\n        mIsShowing=true\n        mSimSecure=true\n    Looper state:\n";
    let trust = |locked: u8| {
        move || {
            Ok(format!(
                "Trust manager state:\n User \"x (current)\" (id=11, flags=0x10): trustState=TRUSTED, deviceLocked=0\n User \"Work\" (id=10, flags=0x1030) (profile with unified challenge): deviceLocked=1\n User \"Owner\" (id=0, flags=0x4c13) (current): trustState=UNTRUSTED, trustManaged=0, deviceLocked={locked}, strongAuthRequired=0x0\n"
            ))
        }
    };
    let lock = device::Lock::parse(text, || panic!("told by the keyguard")).unwrap();
    assert_eq!(
        lock,
        device::Lock {
            showing: true,
            secure: true,
            awake: false
        },
        "a SIM PIN makes it secure"
    );
    assert!(device::Lock::parse("nothing here", trust(0)).is_err());
    // Android 17's says nothing of secure: the current user's lock tells.
    let text = "    KeyguardServiceDelegate\n      showing=true\n      occluded=false\n      trusted=false\n      simSecure=false\n      interactiveState=INTERACTIVE_STATE_AWAKE\n    Looper state:\n";
    for locked in [0, 1] {
        let lock = device::Lock::parse(text, trust(locked)).unwrap();
        assert_eq!(lock.secure, locked == 1);
    }
    assert!(device::Lock::parse(text, || Ok(String::new())).is_err());
}

#[test]
fn the_lock_screens_window_is_waited_out_before_the_command() {
    let mut phone = waking();
    device(&mut phone).lock = (true, true, false);
    device(&mut phone).now = "shade";
    device(&mut phone).unlocks_to = Some(("settings", 3));
    let look = guarded(&mut phone, "look", &[]);
    assert_eq!(look.reason(), Reason::Done, "{}", look.stopped.detail);
    assert_eq!(look.facts["woke"], json!(true));
    assert!(
        look.view.starts_with("com.android.settings/"),
        "{}",
        look.view
    );
}

#[test]
fn a_denied_launch_is_refused_before_the_screen_is_woken() {
    let mut phone = waking();
    device(&mut phone).lock = (false, true, false);
    let launch = call_in(
        &mut phone,
        r#"{"deny": ["org.example.chat"]}"#,
        "launch",
        &["org.example.chat"],
    );
    assert_eq!(
        launch.reason(),
        Reason::Refused,
        "{}",
        launch.stopped.detail
    );
    assert!(presses(&mut phone).is_empty(), "{:?}", presses(&mut phone));
    assert!(
        !device(&mut phone)
            .ran
            .iter()
            .any(|l| l == "dumpsys window policy")
    );
}

/// A fast reader for tests: each read gives the next of `reads` (an error, or XML and whether it settled), and
/// what was asked of it is kept.
/// One read the fake reader gives: XML and whether it settled, or why it failed.
type Read = Result<(String, bool), String>;

#[derive(Clone, Default)]
struct FakeReader {
    reads: std::sync::Arc<std::sync::Mutex<Vec<Read>>>,
    log: std::sync::Arc<std::sync::Mutex<Vec<&'static str>>>,
    /// What the reader does beyond reading: `None` for a reader that only reads, else how it answers.
    works: Option<Works>,
    /// What was injected, asked to wait for, and taken, as the helper's request lines.
    asked: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
}

/// How a fake reader that works the screen answers.
#[derive(Clone, Default)]
struct Works {
    /// An injection is refused with this, when set; lost when `lost`.
    refuse: Option<String>,
    lost: bool,
    /// The screen answers in time.
    settles: bool,
}

impl reader::Reader for FakeReader {
    fn dump(&mut self, _all: bool) -> Result<reader::Dump, String> {
        self.log.lock().unwrap().push("dump");
        let next = self.reads.lock().unwrap().remove(0);
        next.map(|(xml, settled)| reader::Dump { xml, settled })
    }

    fn close(&mut self) {
        self.log.lock().unwrap().push("close");
    }

    fn inject(&mut self, what: &reader::Inject<'_>) -> Result<(), reader::Failed> {
        let Some(works) = &self.works else {
            return Err(reader::Failed::Lost("reads only".to_owned()));
        };
        if works.lost {
            return Err(reader::Failed::Lost("the reader ended".to_owned()));
        }
        if let Some(why) = &works.refuse {
            return Err(reader::Failed::Said(why.clone()));
        }
        self.asked.lock().unwrap().push(format!("{what:?}"));
        Ok(())
    }

    fn mark(&mut self) -> Result<(), reader::Failed> {
        match &self.works {
            Some(_) => {
                self.asked.lock().unwrap().push("mark".to_owned());
                Ok(())
            }
            None => Err(reader::Failed::Lost("reads only".to_owned())),
        }
    }

    fn settle(&mut self, max_ms: u64, package: Option<&str>) -> Result<bool, reader::Failed> {
        let Some(works) = &self.works else {
            return Err(reader::Failed::Lost("reads only".to_owned()));
        };
        self.asked
            .lock()
            .unwrap()
            .push(format!("settle {max_ms} {package:?}"));
        Ok(works.settles)
    }

    fn quiet(&mut self, quiet_ms: u64, max_ms: u64) -> Result<bool, reader::Failed> {
        let Some(works) = &self.works else {
            return Err(reader::Failed::Lost("reads only".to_owned()));
        };
        self.asked
            .lock()
            .unwrap()
            .push(format!("quiet {quiet_ms} {max_ms}"));
        if !works.settles {
            // A screen that never goes quiet keeps the reader waiting as long as it may.
            std::thread::sleep(std::time::Duration::from_millis(max_ms));
        }
        Ok(works.settles)
    }

    fn panel(&mut self, on: bool) -> Result<(), reader::Failed> {
        if self.works.is_none() {
            return Err(reader::Failed::Lost("reads only".to_owned()));
        }
        self.asked
            .lock()
            .unwrap()
            .push(if on { "panel on" } else { "panel off" }.to_owned());
        Ok(())
    }

    fn shot(
        &mut self,
        width: u32,
        height: u32,
        region: Option<[u32; 4]>,
    ) -> Result<reader::Shot, reader::Failed> {
        if self.works.is_none() {
            return Err(reader::Failed::Lost("reads only".to_owned()));
        }
        self.asked
            .lock()
            .unwrap()
            .push(format!("shot {width}x{height} {region:?}"));
        Ok(reader::Shot {
            width,
            height,
            jpeg: vec![0xff, 0xd8, 0xff, 0xd9],
        })
    }
}

fn with_reader(reads: Vec<Read>) -> (Phone<fake::Phone>, FakeReader) {
    with_working_reader(reads, None)
}

fn with_working_reader(reads: Vec<Read>, works: Option<Works>) -> (Phone<fake::Phone>, FakeReader) {
    let mut phone = phone();
    let fake = FakeReader {
        works,
        ..FakeReader::default()
    };
    *fake.reads.lock().unwrap() = reads;
    phone.device.reader = Some(Box::new(fake.clone()));
    (phone, fake)
}

fn ran(phone: &mut Phone<fake::Phone>, prefix: &str) -> usize {
    device(phone)
        .ran
        .iter()
        .filter(|line| line.starts_with(prefix))
        .count()
}

fn settles() -> Works {
    Works {
        settles: true,
        ..Works::default()
    }
}

#[test]
fn a_reader_that_works_the_screen_injects_and_waits_for_the_screen_to_answer() {
    let (mut phone, fake) = with_working_reader(
        vec![
            Ok((SETTINGS_XML.to_owned(), true)),
            Ok((SETTINGS_XML.to_owned(), true)),
        ],
        Some(settles()),
    );
    guarded(&mut phone, "look", &[]);
    let started = std::time::Instant::now();
    let reply = guarded(&mut phone, "tap", &["--x", "100", "--y", "200"]);
    assert_eq!(reply.reason(), Reason::Done, "{}", reply.stopped.detail);
    // No fixed pause: the reader said the screen had answered.
    assert!(started.elapsed() < std::time::Duration::from_millis(350));
    assert_eq!(ran(&mut phone, "cmd input"), 0);
    let asked = fake.asked.lock().unwrap().clone();
    assert!(asked.iter().any(|a| a.starts_with("Tap(")), "{asked:?}");
    assert!(asked.contains(&"settle 1500 None".to_owned()), "{asked:?}");
    assert!(
        reply.trace.iter().any(|e| e.event == "settle"),
        "{:?}",
        reply.trace
    );
}

#[test]
fn a_fresh_launch_clears_the_task_so_planned_steps_start_on_the_apps_first_screen() {
    let mut phone = phone();
    guarded(
        &mut phone,
        "key",
        &["--key", "home", "--no_look", "--settle_ms", "1"],
    );
    let launch = json!({"cmd": "launch", "package": "com.android.settings", "settle_ms": 1});
    let mut fresh = launch.clone();
    fresh["fresh"] = json!(true);
    let reply = steps(&mut phone, &json!([fresh, launch]));
    assert_eq!(reply.reason(), Reason::Done, "{}", reply.stopped.detail);
    let flags: Vec<_> = device(&mut phone)
        .ran
        .iter()
        .filter(|r| r.starts_with("cmd activity start-activity"))
        .map(|r| {
            r.split(" -f ")
                .nth(1)
                .unwrap()
                .split(' ')
                .next()
                .unwrap()
                .to_owned()
        })
        .collect();
    assert_eq!(flags, ["0x10008000", "0x10200000"]);
}

#[test]
fn a_launch_with_a_url_opens_it_in_that_app_only_and_only_an_http_address() {
    let open = |package: &str, url: &str| {
        let mut phone = phone();
        guarded(
            &mut phone,
            "key",
            &["--key", "home", "--no_look", "--settle_ms", "1"],
        );
        let step = json!({"cmd": "launch", "package": package, "url": url, "settle_ms": 1});
        let reply = steps(&mut phone, &json!([step]));
        let started: Vec<_> = device(&mut phone)
            .ran
            .iter()
            .filter(|r| r.starts_with("cmd activity start-activity"))
            .cloned()
            .collect();
        (reply.reason(), started)
    };
    let (reason, started) = open("com.android.settings", "https://example.com/a?q=b");
    assert_eq!(reason, Reason::Done);
    assert_eq!(
        started,
        [
            "cmd activity start-activity -a android.intent.action.VIEW -d https://example.com/a?q=b -f 0x10000000 -n com.android.settings/.Main"
        ]
    );
    for (package, url) in [
        ("com.android.settings", "file:///sdcard/a"),
        ("com.android.settings", "intent://a#Intent;end"),
        ("com.android.settings", "https://a b"),
        ("org.example.chat", "https://example.com"),
    ] {
        let (reason, started) = open(package, url);
        assert_eq!(reason, Reason::Refused, "{package} {url}");
        assert!(started.is_empty(), "{package} {url}");
    }
}

#[test]
fn steps_read_the_elements_only_to_tap_one_and_at_the_end() {
    let mut phone = phone();
    guarded(
        &mut phone,
        "key",
        &["--key", "home", "--no_look", "--settle_ms", "1"],
    );
    let at = |cmd: Value| {
        let mut cmd = cmd;
        cmd["settle_ms"] = json!(1);
        cmd
    };
    let before = device(&mut phone).ran.len();
    let reply = steps(
        &mut phone,
        &json!([
            at(json!({"cmd": "launch", "package": "com.android.settings"})),
            at(
                json!({"cmd": "swipe", "from_x": 1, "from_y": 9, "to_x": 1, "to_y": 1, "no_look": true})
            ),
            at(json!({"cmd": "tap", "text": "Text 1"})),
        ]),
    );
    assert_eq!(reply.reason(), Reason::Done, "{}", reply.stopped.detail);
    let dumps = device(&mut phone).ran[before..]
        .iter()
        .filter(|r| r.starts_with("uiautomator dump"))
        .count();
    assert_eq!(
        dumps, 2,
        "the tap's own read of its target, and the final look"
    );
    assert!(!reply.view.is_empty());
}

#[test]
fn a_launch_is_marked_in_the_reader_and_waits_for_its_app() {
    let (mut phone, fake) =
        with_working_reader(vec![Ok((SETTINGS_XML.to_owned(), true))], Some(settles()));
    guarded(&mut phone, "key", &["--key", "home", "--no_look"]);
    fake.asked.lock().unwrap().clear();
    let reply = guarded(&mut phone, "launch", &["com.android.settings"]);
    assert_eq!(reply.reason(), Reason::Done, "{}", reply.stopped.detail);
    let asked = fake.asked.lock().unwrap().clone();
    assert_eq!(
        asked,
        ["mark", "settle 3000 Some(\"com.android.settings\")"]
    );
}

#[test]
fn a_settle_given_by_the_caller_is_a_fixed_pause() {
    let (mut phone, fake) = with_working_reader(vec![], Some(settles()));
    let started = std::time::Instant::now();
    let reply = guarded(
        &mut phone,
        "key",
        &["--key", "back", "--no_look", "--settle_ms", "200"],
    );
    assert_eq!(reply.reason(), Reason::Done, "{}", reply.stopped.detail);
    assert!(started.elapsed() >= std::time::Duration::from_millis(200));
    assert!(
        !fake
            .asked
            .lock()
            .unwrap()
            .iter()
            .any(|a| a.starts_with("settle")),
        "{:?}",
        fake.asked.lock().unwrap()
    );
}

#[test]
fn an_injection_the_reader_refuses_is_not_done_another_way() {
    let works = Works {
        refuse: Some("the input dispatcher refused the event".to_owned()),
        ..Works::default()
    };
    let (mut phone, _) = with_working_reader(vec![], Some(works));
    let reply = guarded(&mut phone, "key", &["--key", "back", "--no_look"]);
    assert_eq!(reply.reason(), Reason::Error, "{}", reply.stopped.detail);
    assert!(
        reply.stopped.detail.contains("refused"),
        "{}",
        reply.stopped.detail
    );
    assert_eq!(ran(&mut phone, "cmd input"), 0);
}

#[test]
fn an_injection_with_the_reader_lost_is_done_by_cmd_input_after_a_pause() {
    let works = Works {
        lost: true,
        ..Works::default()
    };
    let (mut phone, fake) = with_working_reader(vec![], Some(works));
    let reply = guarded(&mut phone, "key", &["--key", "enter", "--no_look"]);
    assert_eq!(reply.reason(), Reason::Done, "{}", reply.stopped.detail);
    assert_eq!(ran(&mut phone, "cmd input keyevent KEYCODE_ENTER"), 1);
    // The act was not the reader's, so it is not asked to wait for the screen.
    assert!(
        !fake
            .asked
            .lock()
            .unwrap()
            .iter()
            .any(|a| a.starts_with("settle"))
    );
}

#[test]
fn a_screenshot_from_the_reader_is_a_jpeg_of_the_screen_in_units() {
    let (mut phone, fake) = with_working_reader(vec![], Some(settles()));
    let shot = guarded(&mut phone, "screenshot", &[]);
    assert_eq!(shot.reason(), Reason::Done, "{}", shot.stopped.detail);
    assert_eq!(shot.media[0].media_type, "image/jpeg");
    assert_eq!((shot.media[0].width, shot.media[0].height), (743, 1568));
    assert_eq!(ran(&mut phone, "screencap"), 0);
    let region = guarded(
        &mut phone,
        "screenshot",
        &["--x", "0", "--y", "0", "--width", "100", "--height", "50"],
    );
    assert_eq!(region.reason(), Reason::Done, "{}", region.stopped.detail);
    let asked = fake.asked.lock().unwrap().clone();
    assert_eq!(
        asked
            .iter()
            .filter(|a| a.starts_with("shot"))
            .collect::<Vec<_>>(),
        [
            "shot 743x1568 None",
            // A region smaller than the units' edge is shot at its own pixels, as before.
            "shot 194x97 Some([0, 0, 194, 97])"
        ],
    );
}

fn uiautomators(phone: &mut Phone<fake::Phone>) -> usize {
    device(phone)
        .ran
        .iter()
        .filter(|line| line.starts_with("uiautomator"))
        .count()
}

#[test]
fn the_fast_reader_reads_the_elements_and_uiautomator_does_not_run() {
    let (mut phone, fake) = with_reader(vec![Ok((SETTINGS_XML.to_owned(), true))]);
    let reply = guarded(&mut phone, "look", &[]);
    assert_eq!(reply.reason(), Reason::Done, "{}", reply.stopped.detail);
    golden("look.settings", &reply);
    assert!(reply.facts.get("settled").is_none());
    assert_eq!(uiautomators(&mut phone), 0);
    assert_eq!(*fake.log.lock().unwrap(), ["dump"]);
}

#[test]
fn a_fast_reader_that_fails_is_closed_before_uiautomator_reads() {
    let (mut phone, fake) = with_reader(vec![Err("the reader ended".to_owned())]);
    let reply = guarded(&mut phone, "look", &[]);
    assert_eq!(reply.reason(), Reason::Done, "{}", reply.stopped.detail);
    golden("look.settings", &reply);
    assert_eq!(*fake.log.lock().unwrap(), ["dump", "close"]);
    assert_eq!(uiautomators(&mut phone), 1);
}

#[test]
fn a_fast_reader_that_keeps_failing_is_given_up() {
    let failures = (0..3).map(|_| Err("no".to_owned())).collect();
    let (mut phone, fake) = with_reader(failures);
    for _ in 0..4 {
        let reply = guarded(&mut phone, "look", &[]);
        assert_eq!(reply.reason(), Reason::Done, "{}", reply.stopped.detail);
    }
    // Three failed reads, then uiautomator alone.
    assert_eq!(
        fake.log
            .lock()
            .unwrap()
            .iter()
            .filter(|w| **w == "dump")
            .count(),
        3
    );
    assert_eq!(uiautomators(&mut phone), 4);
}

#[test]
fn a_screen_still_changing_is_read_and_said_to_be_unsettled() {
    let (mut phone, _) = with_reader(vec![
        Ok((SETTINGS_XML.to_owned(), false)),
        Ok((SETTINGS_XML.to_owned(), true)),
    ]);
    let moving = guarded(&mut phone, "look", &[]);
    assert_eq!(moving.reason(), Reason::Done, "{}", moving.stopped.detail);
    assert_eq!(moving.facts["settled"], json!(false));
    assert!(moving.view.contains("still changing"), "{}", moving.view);
    assert!(
        moving.media.is_empty(),
        "the elements were read: no screenshot is needed"
    );
    let still = guarded(&mut phone, "look", &[]);
    assert!(still.facts.get("settled").is_none());
    // An action that reads nothing does not carry an earlier read's word.
    let quiet = guarded(&mut phone, "key", &["--key", "back", "--no_look"]);
    assert!(quiet.facts.get("settled").is_none(), "{:?}", quiet.facts);
}

#[test]
fn what_the_fast_reader_reads_goes_through_the_guard() {
    let other = xml(&[(CHAT, "", "Text 31", (0, 300, 1440, 500))]);
    let (mut phone, _) = with_reader(vec![Ok((other, true))]);
    let reply = guarded(&mut phone, "look", &[]);
    assert_eq!(reply.reason(), Reason::Refused, "{}", reply.stopped.detail);
    assert!(!reply.view.contains("Text 31"), "{}", reply.view);
}

/// What the reader was asked about the panel, in order.
fn panel_asks(fake: &FakeReader) -> Vec<String> {
    fake.asked
        .lock()
        .unwrap()
        .iter()
        .filter(|a| a.starts_with("panel"))
        .cloned()
        .collect()
}

#[test]
fn a_dark_phone_turns_the_panel_off_before_each_command_and_the_command_still_works() {
    let (mut phone, fake) = with_working_reader(
        vec![
            Ok((SETTINGS_XML.to_owned(), true)),
            Ok((SETTINGS_XML.to_owned(), true)),
        ],
        Some(settles()),
    );
    phone.dark = true;
    let look = guarded(&mut phone, "look", &[]);
    assert_eq!(look.reason(), Reason::Done, "{}", look.stopped.detail);
    let tap = guarded(&mut phone, "tap", &["--x", "100", "--y", "200"]);
    assert_eq!(tap.reason(), Reason::Done, "{}", tap.stopped.detail);
    // Before each: a power button pressed between them lit the panel, and the next command darkens it again.
    assert_eq!(panel_asks(&fake), ["panel off", "panel off"]);
    let asked = fake.asked.lock().unwrap().clone();
    let off = asked.iter().position(|a| a == "panel off").unwrap();
    let tapped = asked.iter().position(|a| a.starts_with("Tap(")).unwrap();
    assert!(
        off < tapped,
        "the panel goes dark before the act: {asked:?}"
    );
}

#[test]
fn a_phone_that_is_not_dark_leaves_the_panel_alone() {
    let (mut phone, fake) =
        with_working_reader(vec![Ok((SETTINGS_XML.to_owned(), true))], Some(settles()));
    let reply = guarded(&mut phone, "look", &[]);
    assert_eq!(reply.reason(), Reason::Done, "{}", reply.stopped.detail);
    assert!(panel_asks(&fake).is_empty());
}

#[test]
fn the_light_file_lights_the_panel_once_and_its_removal_darkens_it_at_the_next_command() {
    let (mut phone, fake) = with_working_reader(
        vec![
            Ok((SETTINGS_XML.to_owned(), true)),
            Ok((SETTINGS_XML.to_owned(), true)),
            Ok((SETTINGS_XML.to_owned(), true)),
        ],
        Some(settles()),
    );
    let tmp = tempfile::tempdir().unwrap();
    let light = tmp.path().join("light");
    std::fs::write(&light, b"").unwrap();
    phone.dark = true;
    phone.light = Some(light.clone());
    guarded(&mut phone, "look", &[]);
    guarded(&mut phone, "look", &[]);
    assert_eq!(
        panel_asks(&fake),
        ["panel on"],
        "lit once while the file is there"
    );
    std::fs::remove_file(&light).unwrap();
    guarded(&mut phone, "look", &[]);
    assert_eq!(panel_asks(&fake), ["panel on", "panel off"]);
}

#[test]
fn a_dark_daemon_turns_the_panel_off_as_it_starts_unless_the_light_file_is_there() {
    let (mut phone, fake) = with_working_reader(Vec::new(), Some(settles()));
    assert_eq!(phone.start_dark(), None);
    assert!(panel_asks(&fake).is_empty(), "not dark: left alone");
    phone.dark = true;
    let tmp = tempfile::tempdir().unwrap();
    let light = tmp.path().join("light");
    std::fs::write(&light, b"").unwrap();
    phone.light = Some(light.clone());
    assert_eq!(phone.start_dark(), None);
    assert!(panel_asks(&fake).is_empty(), "the light file keeps it lit");
    std::fs::remove_file(&light).unwrap();
    assert_eq!(phone.start_dark(), None);
    assert_eq!(panel_asks(&fake), ["panel off"]);
}

#[test]
fn a_panel_that_cannot_be_powered_does_not_stop_the_command() {
    // A reader that only reads cannot power the panel: the look goes on, and says so.
    let (mut phone, _) = with_reader(vec![Ok((SETTINGS_XML.to_owned(), true))]);
    phone.dark = true;
    let reply = guarded(&mut phone, "look", &[]);
    assert_eq!(reply.reason(), Reason::Done, "{}", reply.stopped.detail);
    assert!(
        reply.trace.iter().any(|e| e.event == "panel failed"),
        "{:?}",
        reply.trace
    );
}

#[test]
fn the_policy_turns_dark_on_and_takes_an_absolute_light_path_only() {
    let policy = |json: &str| {
        let spec = <Phone as harness_kit::Harness>::policy_spec();
        harness_kit::policy::check(&spec, &serde_json::from_str(json).unwrap()).unwrap()
    };
    // A dark daemon powers the panel as it opens, through the helper whose jar goes in the session's folder.
    let tmp = tempfile::tempdir().unwrap();
    let open = |json: &str| <Phone as harness_kit::Harness>::open(tmp.path(), &policy(json));
    let phone = open(r#"{"dark": true, "light": "/data/adb/android-harness.d/light"}"#).unwrap();
    assert!(phone.dark);
    assert_eq!(
        phone.light.as_deref(),
        Some(Path::new("/data/adb/android-harness.d/light"))
    );
    assert!(!open("{}").unwrap().dark);
    assert!(
        open(r#"{"dark": true, "light": "light"}"#)
            .err()
            .unwrap()
            .contains("absolute path")
    );
}

const CHROME_TITLE: &str = "com.android.chrome/com.google.android.apps.chrome.Main";

/// Chrome in front, as it shows a page on a phone: its view of the page under its toolbar and bottom bar, which
/// leave 1440 by 2519 pixels of it, the address bar showing `example.org`.
fn chrome(secure: bool) -> Screen {
    let node = |id: &str, class: &str, text: &str, desc: &str, bounds: &str| {
        format!(
            "<node text=\"{text}\" resource-id=\"{id}\" class=\"{class}\" package=\"{}\" content-desc=\"{desc}\" \
             enabled=\"true\" bounds=\"{bounds}\" />",
            page::CHROME
        )
    };
    let xml = [
        "<?xml version='1.0' ?><hierarchy rotation=\"0\">".to_owned(),
        node(
            "",
            "android.widget.FrameLayout",
            "",
            "Web View",
            "[0,113][1440,3040]",
        ),
        node(
            "com.android.chrome:id/toolbar",
            "android.widget.FrameLayout",
            "",
            "",
            "[0,113][1440,281]",
        ),
        node(
            "com.android.chrome:id/url_bar",
            "android.widget.EditText",
            "example.org",
            "",
            "[396,113][1140,281]",
        ),
        node(
            "com.android.chrome:id/bottom_bar_container",
            "android.widget.LinearLayout",
            "",
            "",
            "[0,2800][1440,2968]",
        ),
        "</hierarchy>".to_owned(),
    ]
    .concat();
    let mut screen = app(page::CHROME, CHROME_TITLE, CHROME_TITLE, xml);
    if secure {
        let owner = "package=com.android.chrome appop=NONE\n";
        screen.window = screen
            .window
            .replace(owner, &format!("{owner}      fl=LAYOUT_IN_SCREEN SECURE\n"));
    }
    screen
}

/// Chrome in front with a page that does not show "Performance", read through a fake Chrome; also as `loading`, with
/// its progress bar, and as `ticking`, a screen that differs from it, for a page that keeps changing.
fn chrome_with_a_page() -> Phone<fake::Phone> {
    let fake_chrome = page::fake::Chrome::default();
    {
        let mut state = fake_chrome.0.borrow_mut();
        state.tabs = vec![("T1".into(), "https://example.org/wiki".into())];
        state.page = json!({"v": "visible", "w": 480, "h": 839.67, "i": json!([
            ["text", "Rust is a language", [16, 100, 440, 60], "", []],
        ])});
    }
    let with = |node: &str| {
        let mut screen = chrome(false);
        screen.xml = screen
            .xml
            .map(|xml| xml.replace("</hierarchy>", &format!("{node}</hierarchy>")));
        screen
    };
    let loading = with(
        "<node text=\"\" resource-id=\"com.android.chrome:id/toolbar_progress_bar\" \
         class=\"android.widget.ProgressBar\" package=\"com.android.chrome\" content-desc=\"\" \
         enabled=\"true\" bounds=\"[0,278][1440,284]\" />",
    );
    let ticking = with(
        "<node text=\"1 new\" resource-id=\"\" class=\"android.widget.TextView\" \
         package=\"com.android.chrome\" content-desc=\"\" enabled=\"true\" bounds=\"[0,113][300,200]\" />",
    );
    let mut phone = Phone::with(fake::Phone::new(
        vec![
            ("chrome", chrome(false)),
            ("loading", loading),
            ("ticking", ticking),
        ],
        "chrome",
    ));
    phone.device.pages = Some(page::Pages::new(Box::new(fake_chrome)));
    phone
}

fn wait_for_performance(phone: &mut Phone<fake::Phone>, ms: &str) -> Reply {
    call(
        phone,
        "wait",
        &["--text", "Performance", "--timeout_ms", ms],
    )
}

#[test]
fn a_wait_for_a_text_a_loaded_page_does_not_show_ends_once_the_page_is_still() {
    let mut phone = chrome_with_a_page();
    let started = Instant::now();
    let wait = wait_for_performance(&mut phone, "8000");
    assert_eq!(wait.reason(), Reason::Bound, "{}", wait.stopped.detail);
    assert!(
        wait.stopped.detail.contains("stopped changing"),
        "{}",
        wait.stopped.detail
    );
    assert!(started.elapsed() < Duration::from_secs(4));
}

#[test]
fn a_wait_for_a_text_to_go_runs_to_its_time_on_a_still_page() {
    let mut phone = chrome_with_a_page();
    let started = Instant::now();
    let args = ["--gone", "Rust is a language", "--timeout_ms", "2000"];
    assert_eq!(call(&mut phone, "wait", &args).reason(), Reason::Bound);
    assert!(started.elapsed() > Duration::from_millis(1800));
}

#[test]
fn a_wait_for_a_text_runs_to_its_time_while_the_page_loads() {
    let mut phone = chrome_with_a_page();
    device(&mut phone).now = "loading";
    let wait = wait_for_performance(&mut phone, "1500");
    assert!(
        wait.stopped.detail.contains("did not show in 1500 ms"),
        "{}",
        wait.stopped.detail
    );
}

#[test]
fn a_wait_for_a_text_runs_to_its_time_while_the_page_changes() {
    let mut phone = chrome_with_a_page();
    device(&mut phone).moves = vec![
        ("uiautomator dump", "chrome", "ticking"),
        ("uiautomator dump", "ticking", "chrome"),
    ];
    let wait = wait_for_performance(&mut phone, "1500");
    assert!(
        wait.stopped.detail.contains("did not show in 1500 ms"),
        "{}",
        wait.stopped.detail
    );
}

#[test]
fn a_wait_for_a_text_runs_to_its_time_when_the_page_cannot_be_read() {
    let mut phone = chrome_with_a_page();
    phone.device.pages = None;
    let wait = wait_for_performance(&mut phone, "1500");
    assert!(
        wait.stopped.detail.contains("did not show in 1500 ms"),
        "{}",
        wait.stopped.detail
    );
}

#[test]
fn a_look_in_chrome_lists_the_page_and_a_tap_by_text_finds_it() {
    let long = format!("Rust is a language{}", " that is long".repeat(10));
    let fake_chrome = page::fake::Chrome::default();
    {
        let mut state = fake_chrome.0.borrow_mut();
        state.tabs = vec![("T1".into(), "https://example.org/wiki".into())];
        state.page = json!({"v": "visible", "w": 480, "h": 839.67, "i": json!([
            ["text", long, [16, 100, 440, 60], "", []],
            ["link", "Rust (fungus)", [100, 200, 80, 20], "", []],
        ])});
    }
    let mut phone = Phone::with(fake::Phone::new(
        vec![("chrome", chrome(false)), ("incognito", chrome(true))],
        "chrome",
    ));
    phone.device.pages = Some(page::Pages::new(Box::new(fake_chrome.clone())));
    let look = call(&mut phone, "look", &[]);
    assert_eq!(look.reason(), Reason::Done, "{}", look.stopped.detail);
    let view = look.view;
    assert!(
        view.contains(&format!("text \"{}\"", long.trim())),
        "{view}"
    );
    assert!(view.contains("link \"Rust (fungus)\" @"), "{view}");
    let tap = call(
        &mut phone,
        "tap",
        &["--settle_ms", "0", "--text", "rust (fungus)"],
    );
    assert_eq!(tap.reason(), Reason::Done, "{}", tap.stopped.detail);
    assert_eq!(device(&mut phone).acts(), ["cmd input tap 420 911"]);
    // An incognito window is read as any other.
    device(&mut phone).now = "incognito";
    let look = call(&mut phone, "look", &[]);
    assert_eq!(look.reason(), Reason::Done, "{}", look.stopped.detail);
    assert!(look.view.contains("Rust"), "{}", look.view);
}

#[test]
fn net_shows_what_was_recorded_while_chrome_was_in_front_and_runs_as_a_step() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("net");
    let mut phone = Phone::with(fake::Phone::new(
        vec![("chrome", chrome(false)), ("incognito", chrome(true))],
        "chrome",
    ));
    let net = net::Net::new(&dir, net::STORE_MAX);
    let kept = json!({"at": net::now(), "method": "GET", "url": "https://example.org/api", "kind": "fetch",
        "status": 200, "status_text": "OK", "body": "{\"answer\": 42}", "body_size": 14,
        "response_headers": {"Set-Cookie": "a=1"}});
    net.store().add(kept).unwrap();
    phone.net = Some(net.clone());
    // Chrome seen in front keeps the recorder on, an incognito window too.
    call(&mut phone, "look", &[]);
    assert!(net.on());
    device(&mut phone).now = "incognito";
    call(&mut phone, "look", &[]);
    assert!(net.on());
    let list = call(&mut phone, "net", &[]);
    assert!(
        list.view.starts_with("n1 GET 200 fetch 14 B ")
            && list.view.ends_with(" https://example.org/api"),
        "{}",
        list.view
    );
    let shown = call(&mut phone, "net", &["1"]);
    assert!(
        shown.view.contains("< 200 OK")
            && shown.view.contains("< Set-Cookie: a=1")
            && shown.view.contains("{\"answer\": 42}"),
        "{}",
        shown.view
    );
    let ran = call(
        &mut phone,
        "steps",
        &["--steps", r#"[{"cmd": "net", "url_has": "API"}]"#],
    );
    assert_eq!(ran.reason(), Reason::Done, "{}", ran.stopped.detail);
    assert!(ran.view.starts_with("n1 GET"), "{}", ran.view);
    // Denied, Chrome's traffic is not told, nor recorded once a look has met it.
    let deny = r#"{"deny": ["com.android.chrome"]}"#;
    for command in ["net", "look"] {
        let denied = call_in(&mut phone, deny, command, &[]);
        assert_eq!(denied.reason(), Reason::Refused);
    }
    assert!(!net.on());
}

#[test]
fn replaced_controls_are_never_tapped_even_in_the_same_window() {
    for args in [vec!["e1"], vec!["--text", "Text 1"]] {
        let mut phone = phone();
        guarded(&mut phone, "look", &[]);
        let screen = &mut device(&mut phone).screens[0].1;
        screen.xml = Ok(xml(&[(SETTINGS, "new_id", "New row", (1, 1, 20, 20))]));
        let reply = guarded(&mut phone, "tap", &args);
        assert_eq!(reply.reason(), Reason::Changed);
        assert_eq!(reply.facts["input_sent"], false);
        assert!(reply.view.contains("New row"));
        assert!(device(&mut phone).acts().is_empty());
    }
}

#[test]
fn typing_stops_when_a_tap_navigates_within_the_same_package() {
    let mut phone = phone();
    guarded(&mut phone, "look", &[]);
    let reply = guarded(&mut phone, "type", &["--element", "e3", "--submit", "Text"]);
    assert_eq!(reply.reason(), Reason::Changed);
    assert_eq!(device(&mut phone).acts().len(), 1);
}

#[test]
fn an_error_after_an_act_says_the_act_was_done() {
    let mut phone = phone();
    let size = |s: &Screen| s.window.replace("cur=1440x3040", "cur=?");
    let broken = size(&device(&mut phone).screens[1].1);
    device(&mut phone).screens[1].1.window = broken;
    let reply = call(&mut phone, "tap", &["--x", "1", "--y", "1"]);
    assert_eq!(reply.reason(), Reason::Error);
    assert!(
        reply.stopped.detail.starts_with("after 1 of 1 steps ran: "),
        "{}",
        reply.stopped.detail
    );
}

#[test]
fn an_unconfirmed_launch_stops_the_batch_before_input() {
    let mut phone = phone();
    device(&mut phone).now = "home";
    device(&mut phone).moves.clear();
    let reply = steps(
        &mut phone,
        &json!([
            {"cmd":"launch","package":SETTINGS,"settle_ms":0},
            {"cmd":"key","key":"enter","settle_ms":0}
        ]),
    );
    assert_eq!(reply.reason(), Reason::Bound, "{}", reply.stopped.detail);
    assert_eq!(reply.facts["steps"]["ran"], 1);
    assert_eq!(device(&mut phone).acts().len(), 1);
}

#[test]
fn an_incomplete_view_cannot_confirm_text_disappeared() {
    let mut phone = phone();
    let mut rows = vec![(SETTINGS, "", "Text 1", (10, 10, 50, 50)); 301];
    rows.push((SETTINGS, "", "Last row", (10, 90, 50, 130)));
    device(&mut phone).screens[0].1.xml = Ok(xml(&rows));
    let reply = guarded(
        &mut phone,
        "wait",
        &["--gone", "Last row", "--timeout_ms", "20"],
    );
    assert_eq!(reply.reason(), Reason::Bound);
    assert!(reply.stopped.detail.contains("incomplete"));
}

#[test]
fn a_background_label_change_does_not_block_the_same_target() {
    let mut phone = phone();
    let rows = |label| {
        xml(&[
            (SETTINGS, "choose", "Choose", (10, 10, 50, 50)),
            (SETTINGS, "clock", label, (10, 90, 50, 130)),
        ])
    };
    device(&mut phone).screens[0].1.xml = Ok(rows("12:00"));
    guarded(&mut phone, "look", &[]);
    device(&mut phone).screens[0].1.xml = Ok(rows("12:01"));
    let reply = guarded(&mut phone, "tap", &["--text", "Choose", "--settle_ms", "0"]);
    assert_eq!(reply.reason(), Reason::Done);
    assert_eq!(device(&mut phone).acts().len(), 1);
}

#[test]
fn a_denied_overlay_blocks_a_cached_control_without_returning_its_contents() {
    let mut phone = phone();
    guarded(&mut phone, "look", &[]);
    let mut windows = bars((SETTINGS, SETTINGS_TITLE, true));
    windows.push((CHAT, "Permission", true));
    let screen = &mut device(&mut phone).screens[0].1;
    screen.window = fake::dumpsys(
        SETTINGS_TITLE,
        Some(("com.android.settings/.Settings", 41)),
        &windows,
        false,
    );
    screen.xml = Ok(xml(&[(CHAT, "", "Private", (10, 10, 50, 50))]));
    let reply = guarded(&mut phone, "tap", &["e1"]);
    assert_eq!(reply.reason(), Reason::Refused);
    assert!(!reply.view.contains("Private"));
    assert!(device(&mut phone).acts().is_empty());
}

#[test]
fn unrelated_insertions_cannot_redirect_a_cached_tap() {
    let nested = |prefix: &str| {
        format!(
            r#"<hierarchy>{prefix}<node class="Layout" bounds="[0,0][100,100]"><node text="Choose" clickable="true" bounds="[10,10][50,50]"/></node></hierarchy>"#
        )
    };
    let extra = r#"<node text="Clock" bounds="[10,100][100,150]"/>"#;
    for args in [&["e1"][..], &["--text", "Choose"]] {
        let mut phone = phone();
        device(&mut phone).screens[0].1.xml = Ok(nested(""));
        guarded(&mut phone, "look", &[]);
        device(&mut phone).screens[0].1.xml = Ok(nested(extra));
        let reply = guarded(&mut phone, "tap", args);
        assert_eq!(reply.reason(), Reason::Done, "{}", reply.stopped.detail);
        assert!(
            device(&mut phone)
                .ran
                .contains(&"cmd input tap 30 30".into())
        );
    }
}

#[test]
fn a_duplicate_rechecked_control_withholds_a_tap_by_id() {
    let mut phone = phone();
    let choose = (SETTINGS, "choose", "Choose", (10, 10, 50, 50));
    device(&mut phone).screens[0].1.xml = Ok(xml(&[choose]));
    guarded(&mut phone, "look", &[]);
    device(&mut phone).screens[0].1.xml = Ok(xml(&[choose, choose]));
    let reply = guarded(&mut phone, "tap", &["e1"]);
    assert_eq!(reply.reason(), Reason::Changed);
    assert!(device(&mut phone).acts().is_empty());
}

fn field(name: &str, y: u32) -> String {
    format!(
        r#"<hierarchy><node focused="true" package="{SETTINGS}" resource-id="{name}" class="EditText" bounds="[0,{y}][100,{}]"/></hierarchy>"#,
        y + 100
    )
}

fn after_typing(next: Screen) -> Phone<fake::Phone> {
    let mut phone = phone();
    device(&mut phone).screens[0].1.xml = Ok(field("first", 0));
    device(&mut phone).screens.push(("changed", next));
    device(&mut phone).moves = vec![("cmd input text", "settings", "changed")];
    phone
}

#[test]
fn a_field_change_in_the_same_window_withholds_enter() {
    let mut next = settings();
    next.xml = Ok(field("second", 0));
    for separate in [false, true] {
        let mut phone = after_typing(next.clone());
        let reply = if separate {
            steps(
                &mut phone,
                &json!([{"cmd":"type","text":"Text","settle_ms":0}, {"cmd":"key","key":"enter"}]),
            )
        } else {
            guarded(&mut phone, "type", &["--submit", "Text"])
        };
        assert_eq!(reply.reason(), Reason::Changed, "{}", reply.stopped.detail);
        assert_eq!(device(&mut phone).acts().len(), 1);
    }
}

#[test]
fn a_keyboard_can_move_a_uniquely_identified_field_without_stealing_focus() {
    let mut next = settings();
    next.xml = Ok(field("first", 200));
    let mut views = bars((SETTINGS, SETTINGS_TITLE, true));
    views.push(("org.example.ime", "InputMethod", true));
    next.window = fake::dumpsys(
        SETTINGS_TITLE,
        Some(("com.android.settings/.Settings", 41)),
        &views,
        false,
    );
    let mut phone = after_typing(next);
    device(&mut phone).after_tree = Some("changed");
    let reply = guarded(&mut phone, "type", &["--submit", "Text"]);
    assert_eq!(reply.reason(), Reason::Done, "{}", reply.stopped.detail);
    assert_eq!(device(&mut phone).acts().len(), 2);
}

#[test]
fn a_moving_field_without_an_id_needs_the_same_unique_hint_and_nearby_bounds() {
    let input = |hint: &str, y: u32, duplicate: bool| {
        let other = if duplicate {
            r#"<node class="EditText" hint="Search" bounds="[0,500][100,600]"/>"#
        } else {
            ""
        };
        format!(
            r#"<hierarchy><node class="EditText" hint="{hint}" focused="true" bounds="[0,{y}][100,{}]"/>{other}</hierarchy>"#,
            y + 100
        )
    };
    // The original field spans y=200..300. A matching hint elsewhere
    // on the screen can belong to another control in the same window.
    for (hint, y, duplicate, expected) in [
        ("Search", 150, false, Reason::Done),
        ("Search", 250, false, Reason::Done),
        ("Search", 149, false, Reason::Changed),
        ("Search", 251, false, Reason::Changed),
        ("Search", 0, false, Reason::Changed),
        ("Search", 150, true, Reason::Changed),
        ("Other", 150, false, Reason::Changed),
        ("", 150, false, Reason::Changed),
    ] {
        let mut next = settings();
        next.xml = Ok(input(hint, y, duplicate));
        let mut phone = after_typing(next);
        device(&mut phone).screens[0].1.xml = Ok(input("Search", 200, false));
        let reply = guarded(
            &mut phone,
            "type",
            &["--submit", "--settle_ms", "0", "Text"],
        );
        assert_eq!(reply.reason(), expected, "{}", reply.stopped.detail);
        assert_eq!(
            device(&mut phone).acts().len(),
            if expected == Reason::Done { 2 } else { 1 }
        );
    }
}

#[test]
fn a_truncated_native_tree_cannot_authorize_return() {
    let mut next = settings();
    next.xml = Ok(field("first", 0).replace("</hierarchy>", "<truncated/></hierarchy>"));
    let mut phone = after_typing(next);
    let reply = guarded(
        &mut phone,
        "type",
        &["--submit", "--settle_ms", "0", "Text"],
    );
    assert_eq!(reply.reason(), Reason::Changed);
    assert_eq!(device(&mut phone).acts().len(), 1);
}

#[test]
fn a_failed_focus_read_after_typing_withholds_enter_without_a_policy_refusal() {
    let mut next = settings();
    next.xml = Err("unavailable".into());
    let mut phone = after_typing(next);
    let reply = guarded(&mut phone, "type", &["--submit", "Text"]);
    assert_eq!(reply.reason(), Reason::Changed, "{}", reply.stopped.detail);
    assert_eq!(device(&mut phone).acts().len(), 1);
}

#[test]
fn the_fallback_hides_an_unmarked_editable_value_and_its_children() {
    let mut phone = phone();
    device(&mut phone).screens[0].1.xml = Ok(r#"<hierarchy>
        <node class="android.widget.EditText" password="false" text="Private" bounds="[0,0][100,100]">
            <node text="Private" bounds="[0,0][40,40]"/>
        </node><node text="Public" bounds="[0,110][100,200]"/></hierarchy>"#.into());
    let reply = guarded(&mut phone, "look", &["--all"]);
    assert!(reply.view.contains("Public"), "{}", reply.view);
    assert!(!reply.view.contains("Private"));
    assert!(!phone.elements.value().unwrap().shows("Private"));
}

#[test]
fn a_wait_that_reads_no_elements_is_under_the_policy_too() {
    let mut phone = phone();
    device(&mut phone).now = "chat";
    let wait = guarded(&mut phone, "wait", &["--no_look", "--timeout_ms", "2000"]);
    assert_eq!(wait.reason(), Reason::Guard, "{}", wait.stopped.detail);
}

#[test]
fn a_tap_by_text_needs_no_listing() {
    // Nor in a session whose listing goes with each request's lock.
    let tmp = tempfile::tempdir().unwrap();
    let mut phone = phone();
    phone.screen = Some(screen::Screen::new(&tmp.path().join("display"), Duration::ZERO).unwrap());
    let reply = guarded(&mut phone, "tap", &["--settle_ms", "0", "--text", "Text 1"]);
    assert_eq!(reply.reason(), Reason::Done, "{}", reply.stopped.detail);
}

#[test]
fn an_expired_listing_does_not_suggest_another_standalone_look() {
    let mut phone = phone();
    let tmp = tempfile::tempdir().unwrap();
    phone.screen = Some(screen::Screen::new(&tmp.path().join("display"), Duration::ZERO).unwrap());
    let reply = guarded(&mut phone, "tap", &["e1"]);
    assert!(reply.stopped.detail.contains("screen_idle_ms=0"));
}

/// Use the helper for one native-only read. The fallback would redact
/// Chrome's address bar and independently make the observation incomplete.
fn native_chrome_read(phone: &mut Phone<fake::Phone>) {
    let xml = device(phone).screens[0].1.xml.clone().unwrap();
    let (mut reader, _) = with_reader(vec![Ok((xml, true))]);
    phone.device.reader = reader.device.reader.take();
}

#[test]
fn gone_distinguishes_ui_only_chrome_from_a_failed_page_read() {
    let mut phone = chrome_with_a_page();
    let args = ["--gone", "Missing", "--timeout_ms", "20"];
    phone.device.pages = None;
    let fallback = call(&mut phone, "wait", &args);
    assert_eq!(fallback.reason(), Reason::Bound);
    assert_eq!(fallback.facts["incomplete"], "editable text redacted");
    native_chrome_read(&mut phone);
    assert_eq!(call(&mut phone, "wait", &args).reason(), Reason::Done);
    phone.device.reader = None;
    phone.device.pages = Some(page::Pages::new(Box::new(page::fake::Chrome::default())));
    let reply = call(&mut phone, "wait", &args);
    assert_eq!(reply.reason(), Reason::Bound);
    assert_eq!(reply.facts["incomplete"], "Chrome page unavailable");
}

#[test]
fn a_truncated_reader_dump_cannot_confirm_absence() {
    let mut phone = phone();
    device(&mut phone).screens[0].1.xml =
        Ok(xml(&[]).replace("</hierarchy>", "<truncated/></hierarchy>"));
    let reply = guarded(
        &mut phone,
        "wait",
        &["--gone", "Missing", "--timeout_ms", "20"],
    );
    assert_eq!(reply.reason(), Reason::Bound);
    assert_eq!(reply.facts["incomplete"], "accessibility tree truncated");
}

#[test]
fn labels_beyond_the_borrowing_limit_are_still_searchable() {
    let mut phone = phone();
    device(&mut phone).screens[0].1.xml = Ok(
        r#"<hierarchy><node clickable="true" bounds="[0,0][500,500]">
        <node text="One" bounds="[0,0][100,100]"/>
        <node text="Two" bounds="[0,100][100,200]"/>
        <node text="Three" bounds="[0,200][100,300]"/>
        <node text="Four" bounds="[0,300][100,400]"/>
        </node></hierarchy>"#
            .into(),
    );
    let reply = guarded(
        &mut phone,
        "wait",
        &["--gone", "Four", "--timeout_ms", "20"],
    );
    assert_eq!(reply.reason(), Reason::Bound);
    assert!(reply.stopped.detail.contains("still on the screen"));
}

#[test]
fn missing_chrome_page_bounds_do_not_prove_text_is_gone() {
    let mut phone = chrome_with_a_page();
    let screen = &mut device(&mut phone).screens[0].1;
    screen.xml = screen
        .xml
        .as_ref()
        .map(|xml| xml.replace("Web View", ""))
        .map_err(Clone::clone);
    let args = ["--gone", "Rust", "--timeout_ms", "20"];
    let wait = call(&mut phone, "wait", &args);
    assert_eq!(wait.reason(), Reason::Bound);
    assert_eq!(
        wait.facts["incomplete"],
        "a frame, a shadow tree or too much on the page"
    );
    phone.device.pages = None;
    native_chrome_read(&mut phone);
    assert_eq!(call(&mut phone, "wait", &args).reason(), Reason::Done);
}

#[test]
fn a_partial_chrome_page_can_confirm_presence_but_not_absence() {
    let mut phone = chrome_with_a_page();
    let chrome = page::fake::Chrome::default();
    {
        let mut state = chrome.0.borrow_mut();
        state.tabs = vec![("T1".into(), "https://example.org/".into())];
        state.page = page::fake::page(json!([["text", "Visible", [10, 100, 50, 20], "", []]]));
        state.page["truncated"] = json!(true);
    }
    phone.device.pages = Some(page::Pages::new(Box::new(chrome)));
    let found = call(
        &mut phone,
        "wait",
        &["--text", "Visible", "--timeout_ms", "20"],
    );
    assert_eq!(found.reason(), Reason::Done);
    let wait = call(
        &mut phone,
        "wait",
        &["--gone", "Embedded", "--timeout_ms", "20"],
    );
    assert_eq!(wait.reason(), Reason::Bound);
    assert_eq!(
        wait.facts["incomplete"],
        "a frame, a shadow tree or too much on the page"
    );
}

#[test]
fn fallback_redaction_does_not_prove_a_visible_value_is_gone() {
    let mut phone = phone();
    device(&mut phone).screens[0].1.xml = Ok(r#"<hierarchy><node class="android.widget.EditText" text="Loading" hint="Search" bounds="[0,0][100,100]"/></hierarchy>"#.into());
    let reply = guarded(
        &mut phone,
        "wait",
        &["--gone", "Loading", "--timeout_ms", "20"],
    );
    assert_eq!(reply.reason(), Reason::Bound, "{}", reply.stopped.detail);
    assert_eq!(reply.facts["incomplete"], "editable text redacted");
    assert!(!reply.view.contains("Loading"));
}

#[test]
fn an_empty_fallback_field_remains_tappable_by_hint() {
    let mut phone = phone();
    device(&mut phone).moves.clear();
    device(&mut phone).screens[0].1.xml = Ok(r#"<hierarchy><node class="android.widget.EditText" hint="Search" bounds="[0,0][100,100]"/></hierarchy>"#.into());
    let view = guarded(&mut phone, "look", &[]);
    assert!(!view.facts.contains_key("incomplete"));
    let tap = guarded(&mut phone, "tap", &["--text", "Search", "--settle_ms", "0"]);
    assert_eq!(tap.reason(), Reason::Done, "{}", tap.stopped.detail);
    assert_eq!(device(&mut phone).acts().len(), 1);
}
