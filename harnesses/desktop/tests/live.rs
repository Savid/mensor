//! The harness on the very Mac it runs on, which has to be one that nobody uses, such as CI's.
#![cfg(target_os = "macos")]

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::rc::Rc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// The program and its helper in a folder of their own, so that macOS has not met them before.
struct Harness {
    dir: Rc<tempfile::TempDir>,
    /// What its policy has besides.
    option: Option<&'static str>,
}

impl Harness {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let helper = std::env::var_os("DESKTOP_HARNESS_APP").expect("the built helper's path");
        let copied = Command::new("/bin/cp")
            .arg("-R")
            .args([&helper, dir.path().as_os_str()])
            .status();
        assert!(copied.unwrap().success());
        let program = env!("CARGO_BIN_EXE_desktop-harness");
        fs::copy(program, dir.path().join("desktop-harness")).unwrap();
        Self {
            dir: Rc::new(dir),
            option: None,
        }
    }

    /// Another session of it, which gets the screen.
    fn with(&self, option: &'static str) -> Self {
        self.run(&["release"]);
        Self {
            dir: self.dir.clone(),
            option: Some(option),
        }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut policy = json!({"backend":"macos","launch":["com.apple.systempreferences","com.apple.Safari","org.example.slow","org.example.behind","org.example.asks","org.example.wants","org.example.needs"]});
        if let Some(option) = self.option {
            policy[option] = json!(true);
        }
        let mut command = Command::new(self.dir.path().join("desktop-harness"));
        command
            .args(["--json", "--policy", &policy.to_string(), "--dir"])
            .arg(
                self.dir
                    .path()
                    .join(self.option.map_or("d", |option| &option[..1])),
            )
            .args(args);
        command
    }

    fn run(&self, args: &[&str]) -> Value {
        let out = self.command(args).output().unwrap();
        let reply = serde_json::from_slice(&out.stdout);
        let mut reply: Value = reply.unwrap_or_else(|_| panic!("{args:?}: {out:?}"));
        reply.as_object_mut().unwrap().remove("media");
        eprintln!("{args:?}: {reply}");
        reply
    }

    /// The first row with `text` in what `command` shows, once there is one.
    fn row(&self, command: &str, text: &str) -> String {
        let began = Instant::now();
        loop {
            let shown = self.run(&[command]);
            let mut rows = shown["view"].as_str().unwrap().lines();
            if let Some(row) = rows.find(|row| row.contains(text)) {
                return row.to_owned();
            }
            assert!(began.elapsed() < Duration::from_secs(30), "no {text}");
        }
    }

    /// Presses the control whose row has `text`, once it stays as it was seen.
    fn press(&self, text: &str) {
        eventually(|| {
            let row = self.row("look", text);
            self.run(&["activate", id_of(&row)])["facts"]["sent"] == "activate"
        });
    }

    /// Runs `command` on the newest picture until it is done: something on the screen may still move.
    fn act(&self, command: &[&str]) -> Value {
        for _ in 0..10 {
            let shown = self.run(&["screenshot"]);
            let Some(frame) = shown["facts"]["frame"].as_str() else {
                dismiss();
                continue;
            };
            let reply = self.run(&[&[command[0], "--frame", frame], &command[1..]].concat());
            if reply["code"] == 0 {
                return reply;
            }
        }
        panic!("{command:?} was never done");
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.run(&["stop"]);
    }
}

/// Runs a script of `osascript`'s with Core Graphics.
fn ask_macos(script: &str) -> String {
    let out = Command::new("/usr/bin/osascript")
        .args(["-l", "JavaScript", "-e", "ObjC.import('CoreGraphics')"])
        .args(["-e", script])
        .output()
        .unwrap();
    String::from_utf8(out.stdout).unwrap()
}

/// Whether macOS asks for an access on the screen: its program runs a moment before its window is there.
fn asks() -> bool {
    let script = "ObjC.deepUnwrap(ObjC.castRefToObject($.CGWindowListCopyWindowInfo(1, 0))) \
                  .some(window => window.kCGWindowOwnerName == 'universalAccessAuthWarn')";
    ask_macos(script).trim() == "true"
}

/// Closes macOS's questions, which come when they like, outlive the helper that asked and stop everything.
fn dismiss() {
    let _ = Command::new("/usr/bin/killall")
        .args(["universalAccessAuthWarn", "UserNotificationCenter"])
        .stderr(Stdio::null())
        .status();
    std::thread::sleep(Duration::from_millis(500));
}

/// Lets the helper have an access, as a person would in System Settings.
fn allow(service: &str) {
    let row = format!(
        "INSERT OR REPLACE INTO access (service, client, client_type, auth_value, auth_reason, auth_version) \
         VALUES ('kTCCService{service}', 'io.github.savid.desktop-harness', 0, 2, 4, 1)"
    );
    let settings = "/Library/Application Support/com.apple.TCC/TCC.db";
    // macOS writes there too: its lock is waited for.
    let done = Command::new("sudo")
        .args(["-n", "sqlite3", "-cmd", ".timeout 30000", settings, &row])
        .status();
    assert!(done.unwrap().success());
}

/// From macOS 15 on it also asks at the first picture, and each month, whether the helper may go
/// without the system's window picker. CI's own image answers that for its agent in the same way.
fn allow_going_without_the_picker(helper: &Path) {
    let answers = "Library/Group Containers/group.com.apple.replayd/ScreenCaptureApprovals.plist";
    let answers = Path::new(&std::env::var_os("HOME").unwrap()).join(answers);
    fs::create_dir_all(answers.parent().unwrap()).unwrap();
    let done = Command::new("/usr/bin/defaults")
        .arg("write")
        .arg(answers)
        .arg(helper.canonicalize().unwrap())
        .args(["-date", "3024-01-01 00:00:00 +0000"])
        .status();
    assert!(done.unwrap().success());
    for keeper in ["cfprefsd", "replayd"] {
        let _ = Command::new("/usr/bin/killall")
            .arg(keeper)
            .stderr(Stdio::null())
            .status();
    }
}

/// How long ago macOS says a keyboard, mouse or trackpad was used, and how long ago there was input of any kind.
/// The first is asked for each kind of input: the clock of any kind also starts again at what a program posts.
fn idle() -> [Duration; 2] {
    let said = ask_macos(
        "const since = (of, kind) => $.CGEventSourceSecondsSinceLastEventType(of, kind); \
         const kinds = [1, 2, 3, 4, 5, 6, 7, 10, 11, 12, 22, 25, 26, 27]; \
         [Math.min(...kinds.map(kind => since(1, kind))), since(0, 0xffffffff)].join(' ')",
    );
    let mut said = said
        .split_whitespace()
        .map(|seconds| Duration::from_secs_f64(seconds.parse().unwrap()));
    [said.next().unwrap(), said.next().unwrap()]
}

/// A window with a line of text: see `live.swift`.
struct Line {
    _app: Ending,
    said: PathBuf,
}

impl Line {
    fn new(dir: &Path) -> Self {
        let (program, said) = (dir.join("line"), dir.join("said"));
        let source = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/live.swift");
        let built = Command::new("xcrun")
            .args(["swiftc", "-swift-version", "5", source, "-o"])
            .arg(&program)
            .status();
        assert!(built.unwrap().success());
        let app = Command::new(program).arg(&said).spawn().unwrap();
        let line = Self {
            _app: Ending(app),
            said,
        };
        eventually(|| line.said.exists());
        line
    }

    fn text(&self) -> String {
        fs::read_to_string(&self.said).unwrap()
    }
}

/// A program that ends with what holds it.
struct Ending(Child);

impl Drop for Ending {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn eventually(done: impl Fn() -> bool) {
    let began = Instant::now();
    while !done() {
        assert!(began.elapsed() < Duration::from_secs(30), "it never came");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A page with a link to another, for as long as the test runs.
fn site() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let site = format!("http://{}/", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let second = Some(Duration::from_secs(1));
            stream.set_read_timeout(second).unwrap();
            let mut asked = String::new();
            // Safari also opens connections that it asks nothing on.
            if BufReader::new(&stream).read_line(&mut asked).is_err() || asked.is_empty() {
                continue;
            }
            let page = if asked.starts_with("GET / ") {
                "<title>First</title><h1>First</h1><a href='/next'>Onwards</a>"
            } else {
                "<title>Next</title><h1>Arrived</h1>"
            };
            let head = "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nConnection: close";
            let _ = write!(
                stream,
                "{head}\r\nContent-Length: {}\r\n\r\n{page}",
                page.len()
            );
        }
    });
    site
}

#[test]
#[ignore = "takes the screen of a Mac that nobody uses, and sudo"]
fn it_asks_for_access_then_works_the_screen_as_no_person_would_and_stops_with_its_caller() {
    let harness = Harness::new();
    it_asks_for_access(&harness);
    let line = Line::new(harness.dir.path());
    // One that fails does not hide what the next ones find.
    let mut failed = Vec::new();
    let mut step = |name: &'static str, run: &dyn Fn()| {
        eprintln!("step: {name}");
        if catch_unwind(AssertUnwindSafe(run)).is_err() {
            failed.push(name);
            dismiss();
        }
    };
    step("its input arrives and passes for no person's", &|| {
        its_input_arrives_and_passes_for_no_person_s(&harness, &line);
    });
    step("a line stops with its caller", &|| {
        a_line_stops_with_its_caller(&harness, &line);
    });
    step("keys go to a window where nothing has the focus", &|| {
        keys_go_where_nothing_has_the_focus(&harness, &line);
    });
    step("with moving_screen it works what moves", &|| {
        with_moving_screen_it_works_what_moves(&harness.with("moving_screen"), &line);
    });
    step("System Settings takes no input", &|| {
        system_settings_takes_no_input(&harness);
    });
    step("a launch waits for the front or says who has it", &|| {
        a_launch_waits_for_the_front_or_says_who_has_it(&harness);
    });
    step(
        "with system_windows it works what macOS asks and its settings",
        &|| {
            with_system_windows_it_works_what_macos_asks_and_its_settings(&harness);
        },
    );
    drop(line);
    step("a link in Safari works", &|| {
        a_link_in_safari_works(&harness, &site());
    });
    step("with file_urls so does one in a file", &|| {
        with_file_urls_a_file_opens_in_a_browser_only(&harness);
    });
    assert!(failed.is_empty(), "failed steps: {failed:?}");
}

/// What every step needs: both accesses, each asked for and then given.
fn it_asks_for_access(harness: &Harness) {
    let asked = harness.run(&["state"]);
    assert_eq!(asked["stopped"]["reason"], "guard");
    let withheld = json!(["Accessibility", "Screen Recording"]);
    assert_eq!(asked["facts"]["missing_permissions"], withheld);

    assert_eq!(asked["facts"]["asked"], "Accessibility");

    // macOS shows one question at a time, and each stays when the helper has gone.
    eventually(asks);
    allow("Accessibility");
    let asked = harness.run(&["state"]);
    let withheld = json!(["Screen Recording"]);
    assert_eq!(asked["facts"]["missing_permissions"], withheld);
    // The first is still there, so the second would be lost.
    assert_eq!(asked["facts"]["asked"], Value::Null);
    dismiss();
    assert!(!asks());
    assert_eq!(
        harness.run(&["state"])["facts"]["asked"],
        "Screen Recording"
    );
    eventually(asks);
    allow("ScreenCapture");
    let helper = "desktop-harness.app/Contents/MacOS/desktop-macos";
    allow_going_without_the_picker(&harness.dir.path().join(helper));
    eventually(|| {
        dismiss();
        harness.run(&["state"])["stopped"]["reason"] == "done"
    });
}

fn its_input_arrives_and_passes_for_no_person_s(harness: &Harness, line: &Line) {
    let began = Instant::now();
    for command in [
        &["insert", "typed"][..],
        &["key", "a"],
        &["move", "--x", "300", "--y", "300"],
        &["scroll", "--x", "310", "--y", "300", "--direction", "down"],
        // The menu bar is a part of macOS that asks nothing.
        &["click", "--x", "700", "--y", "5"],
    ] {
        let sent = Instant::now();
        harness.act(command);
        let [person, any] = idle();
        assert!(any < sent.elapsed(), "{command:?} did not arrive");
        assert!(
            person > began.elapsed(),
            "{command:?} passes for a person's"
        );
    }
    eventually(|| line.text() == "typeda");
}

/// The caller goes in the middle of the line, which goes on under the list that it opens.
fn a_line_stops_with_its_caller(harness: &Harness, line: &Line) {
    let before = line.text();
    let shown = harness.run(&["screenshot"]);
    let frame = shown["facts"]["frame"].as_str().unwrap();
    let caller = harness
        .command(&["insert", "--submit", "--frame", frame, &"x".repeat(4000)])
        .stdout(Stdio::null())
        .spawn();
    let mut caller = Ending(caller.unwrap());
    eventually(|| line.text().len() > before.len() + 50);
    caller.0.kill().unwrap();
    let seen = line.text().len();
    caller.0.wait().unwrap();
    // The list is above the window, which still has the keyboard.
    eventually(|| harness.run(&["look"])["facts"]["title"] == "Line");
    let state = harness.run(&["state"]);
    let rows = state["view"].as_str().unwrap().lines();
    assert!(rows.filter(|row| row.contains(" line \"")).count() > 1);
    harness.act(&["insert", "--submit", "end"]);
    eventually(|| line.text().ends_with('\n'));
    let text = line.text();
    let sent = text.strip_prefix(&before).unwrap();
    let sent = sent.strip_suffix("end\n").unwrap();
    assert!(
        sent.len() < seen + 400 && sent.bytes().all(|c| c == b'x'),
        "{text}"
    );
}

/// But not to another application's panel that takes the keyboard from it.
fn keys_go_where_nothing_has_the_focus(harness: &Harness, line: &Line) {
    harness.act(&["insert", "none"]);
    eventually(|| line.text() == "none");
    harness.act(&["key", "b"]);
    eventually(|| line.text() == "noneb");
    let got = harness.dir.path().join("got");
    let got_by_it = || fs::read_to_string(&got).unwrap_or_default();
    let panel = Command::new(harness.dir.path().join("line"))
        .args([&line.said, &got])
        .spawn();
    let panel = Ending(panel.unwrap());
    // Long enough that it opens in the middle.
    let picture = || {
        let shown = harness.run(&["screenshot"]);
        shown["facts"]["frame"].as_str().unwrap().to_owned()
    };
    let text = "z".repeat(4000);
    let cut = harness.run(&["insert", "--frame", &picture(), &text]);
    assert_eq!(cut["stopped"]["reason"], "changed");
    assert!(cut["facts"]["characters_sent"].as_u64().unwrap() > 0);
    eventually(|| got.exists());
    std::thread::sleep(Duration::from_millis(500));
    // What was under way when it opened.
    let before = got_by_it();
    assert!(before.len() < 100, "{before}");
    let refused = harness.run(&["key", "--frame", &picture(), "c"]);
    assert_eq!(refused["facts"]["input_sent"], false);
    assert_eq!(got_by_it(), before);
    drop(panel);
    harness.act(&["key", "Return"]);
    eventually(|| line.text().ends_with('\n'));
}

/// The strip under the click is another at each look, and the window's title too.
fn with_moving_screen_it_works_what_moves(harness: &Harness, line: &Line) {
    harness.act(&["insert", "moving"]);
    eventually(|| line.text() == "moving");
    let shown = harness.run(&["screenshot"]);
    let (shown, (left, top)) = (&shown["facts"], front(harness));
    let wide = ask_macos("$.CGDisplayBounds($.CGMainDisplayID()).size.width");
    let scale = shown["width"].as_f64().unwrap() / wide.trim().parse::<f64>().unwrap();
    // The strip is 40 to 100 points below the content's top, which is under a title bar of about 30.
    let at = |point: f64| (point * scale).round().to_string();
    let (x, y) = (at(left + 300.0), at(top + 90.0));
    let frame = shown["frame"].as_str().unwrap();
    moves_on(harness);
    let clicked = harness.run(&["click", "--frame", frame, "--x", &x, "--y", &y]);
    assert_eq!(clicked["facts"]["target_changed"], true);
    eventually(|| line.text() == "clicked");
    let frame = clicked["facts"]["frame"].as_str().unwrap();
    // The strip is not in the field, but Return can be for anything in the window.
    moves_on(harness);
    let sent = harness.run(&["key", "--frame", frame, "Return"]);
    assert_eq!(sent["facts"]["target_changed"], true);
    eventually(|| line.text() == "moving\n");
    // Nor does a key need anything that has the focus there.
    harness.act(&["insert", "none"]);
    harness.act(&["insert", "moving"]);
    eventually(|| line.text() == "nonemoving");
    let shown = harness.run(&["screenshot"]);
    let frame = shown["facts"]["frame"].as_str().unwrap();
    moves_on(harness);
    let sent = harness.run(&["key", "--frame", frame, "b"]);
    assert_eq!(sent["facts"]["target_changed"], true);
    eventually(|| line.text() == "nonemovingb");
    harness.act(&["key", "Return"]);
    eventually(|| line.text() == "nonemovingb\n");
}

/// Waits until the strip and the title are others than at the last picture, which a slow Mac takes a while for.
fn moves_on(harness: &Harness) {
    let was = row_in_front(harness);
    eventually(|| row_in_front(harness) != was);
}

/// What `state` has of the window in front.
fn row_in_front(harness: &Harness) -> String {
    let state = harness.run(&["state"]);
    let mut rows = state["view"].as_str().unwrap().lines();
    let row = rows.find(|row| row.contains(" active at ["));
    row.unwrap().to_owned()
}

/// The top left corner of the window in front.
fn front(harness: &Harness) -> (f64, f64) {
    let row = row_in_front(harness);
    let at = row.split(" active at [").nth(1).unwrap();
    let (left, rest) = at.split_once(',').unwrap();
    let top = rest.split(']').next().unwrap();
    (left.parse().unwrap(), top.parse().unwrap())
}

/// Where access is given is for a person.
fn system_settings_takes_no_input(harness: &Harness) {
    let settings = "com.apple.systempreferences";
    harness.run(&["launch", settings]);
    eventually(|| harness.run(&["state"])["facts"]["frontmost_app"] == settings);
    eventually(|| {
        let shown = harness.run(&["screenshot"]);
        let Some(frame) = shown["facts"]["frame"].as_str() else {
            return false;
        };
        // Until its window has settled, it can be refused for that, or for a change.
        let refused = harness.run(&["key", "--frame", frame, "Tab"]);
        assert_ne!(refused["code"], 0);
        let why = refused["stopped"]["detail"].as_str().unwrap();
        why.starts_with("System Settings")
    });
    // Nor a click through the tint over it.
    let shown = harness.run(&["screenshot"]);
    let frame = shown["facts"]["frame"].as_str().unwrap();
    let refused = harness.run(&["click", "--frame", frame, "--x", "512", "--y", "400"]);
    let why = refused["stopped"]["detail"].as_str().unwrap();
    assert!(why.starts_with("System Settings"), "{why}");
}

/// macOS leaves an application behind that someone typed elsewhere during the start of. Another cannot come to the front.
fn a_launch_waits_for_the_front_or_says_who_has_it(harness: &Harness) {
    for id in ["slow", "behind", "asks"] {
        install(id);
    }
    let slow = launch_while(harness, "slow", type_spaces);
    assert_eq!(slow["code"], 0, "{}", slow["stopped"]);
    assert_eq!(slow["facts"]["frontmost_app"], "org.example.slow");
    let behind = harness.run(&["launch", "org.example.behind"]);
    assert_eq!(behind["stopped"]["reason"], "bound");
    let why = behind["stopped"]["detail"].as_str().unwrap();
    assert!(why.contains("org.example.slow is still in front"), "{why}");
    // That one can be in front for a moment as it starts, and then it is never activated.
    assert!(why.contains("(activate "), "{why}");
    assert!(why.contains("use focus"), "{why}");

    // Nothing is brought forward while macOS asks something.
    let asking = launch_while(harness, "asks", || {
        eventually(asks);
        type_spaces();
    });
    let front = ask_macos(
        "ObjC.import('AppKit'); $.NSWorkspace.sharedWorkspace.frontmostApplication.bundleIdentifier.js",
    );
    assert_eq!(asking["stopped"]["reason"], "guard");
    assert_eq!(asking["facts"]["sent"], "launch");
    assert_eq!(front.trim(), "org.example.slow");
    dismiss();
}

/// Makes an application of `slow.swift`.
fn install(id: &str) {
    let app = PathBuf::from(format!("/Applications/{id}.app/Contents"));
    fs::create_dir_all(app.join("MacOS")).unwrap();
    let info = format!(
        "<plist version=\"1.0\"><dict><key>CFBundleIdentifier</key><string>org.example.{id}</string>\
         <key>CFBundleExecutable</key><string>slow</string><key>CFBundlePackageType</key><string>APPL</string>\
         <key>NSAppleEventsUsageDescription</key><string>To test.</string></dict></plist>"
    );
    fs::write(app.join("Info.plist"), info).unwrap();
    let source = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/slow.swift");
    let built = Command::new("xcrun")
        .args(["swiftc", "-swift-version", "5", source, "-o"])
        .arg(app.join("MacOS/slow"))
        .status();
    assert!(built.unwrap().success());
    let signed = Command::new("/usr/bin/codesign")
        .args(["--force", "--sign", "-"])
        .arg(app.parent().unwrap())
        .status();
    assert!(signed.unwrap().success());
}

/// One application is allowed to control Finder by a press of the button, the other by a click where it is.
fn with_system_windows_it_works_what_macos_asks_and_its_settings(harness: &Harness) {
    let harness = harness.with("system_windows");
    for (id, allowed) in [("wants", "Wants: allowed"), ("needs", "Needs: allowed")] {
        install(id);
        harness.run(&["launch", &format!("org.example.{id}")]);
        let asker = "com.apple.UserNotificationCenter";
        eventually(|| harness.run(&["state"])["facts"]["system_panel"] == asker);
        // By then the window has come up whole.
        harness.row("look", "\"Allow\" activate");
        let asks = harness.run(&["state"]);
        assert_eq!(asks["facts"]["human_action_required"], Value::Null);
        if id == "wants" {
            harness.press("\"Allow\" activate");
        } else {
            // `at [382,119] size [260,282]`, and the button is on the right at the bottom.
            let window = harness.row("state", &format!("{asker} \""));
            let place = window.rsplit_once(" at ").unwrap().1;
            let numbers = place.split(|c: char| !c.is_ascii_digit());
            let [x, y, width, height] = numbers
                .filter_map(|number| number.parse::<i64>().ok())
                .collect::<Vec<_>>()[..]
            else {
                panic!("{window}")
            };
            let (x, y) = (x + width * 73 / 100, y + height * 89 / 100);
            harness.act(&["click", "--x", &x.to_string(), "--y", &y.to_string()]);
        }
        harness.row("state", allowed);
    }
    let settings = "com.apple.systempreferences";
    harness.run(&["launch", settings]);
    eventually(|| harness.run(&["state"])["facts"]["frontmost_app"] == settings);
    harness.act(&["key", "Tab"]);
    harness.act(&["click", "--x", "512", "--y", "400"]);

    // A switch there takes a press. The password it then wants is for a person.
    let page = "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility";
    let opened = Command::new("/usr/bin/open").arg(page).status();
    assert!(opened.unwrap().success());
    harness.press("AXCheckBox \"\" activate");
    eventually(|| harness.run(&["state"])["facts"]["human_action_required"] == true);
    let shown = harness.run(&["screenshot"]);
    let frame = shown["facts"]["frame"].as_str().unwrap();
    let typed = harness.run(&["insert", "--frame", frame, "guess"]);
    assert_eq!(typed["facts"]["input_sent"], false);
}

/// The ID that a row of a view begins with.
fn id_of(row: &str) -> &str {
    row.split(' ').next().unwrap()
}

/// Does something as soon as an application has begun to start.
fn launch_while(harness: &Harness, app: &str, act: impl FnOnce()) -> Value {
    let launch = harness
        .command(&["launch", &format!("org.example.{app}")])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let program = format!("/Applications/{app}.app/");
    eventually(|| {
        let found = Command::new("/usr/bin/pgrep")
            .args(["-f", &program])
            .stdout(Stdio::null())
            .status();
        found.unwrap().success()
    });
    act();
    let mut reply: Value =
        serde_json::from_slice(&launch.wait_with_output().unwrap().stdout).unwrap();
    reply.as_object_mut().unwrap().remove("media");
    eprintln!("launch {app} meanwhile: {reply}");
    reply
}

fn with_file_urls_a_file_opens_in_a_browser_only(harness: &Harness) {
    let folder = harness.dir.path().join("a page");
    fs::create_dir(&folder).unwrap();
    fs::write(
        folder.join("next.html"),
        "<title>Next</title><h1>Arrived</h1>",
    )
    .unwrap();
    let first = "<title>First</title><h1>First</h1><a href='next.html'>Onwards</a>";
    fs::write(folder.join("first.html"), first).unwrap();
    let url = format!("file://{}/first.html", folder.display()).replace(' ', "%20");
    let refused = harness.run(&["navigate", "--app", "com.apple.Safari", &url]);
    assert_eq!(refused["stopped"]["reason"], "refused");
    let harness = harness.with("file_urls");
    let settings = "com.apple.systempreferences";
    let refused = harness.run(&["navigate", "--app", settings, &url]);
    let why = refused["stopped"]["detail"].as_str().unwrap();
    assert!(why.contains("No permitted browser"), "{why}");
    a_link_in_safari_works(&harness, &url);
}

/// Spaces, as a keyboard types them.
fn type_spaces() {
    ask_macos(
        "for (let i = 0; i < 10; i++) { \
             for (const down of [true, false]) $.CGEventPost(0, $.CGEventCreateKeyboardEvent($(), 49, down)); \
             delay(0.1) }",
    );
}

/// A page's controls can be of another process than the browser, whose window they are in.
fn a_link_in_safari_works(harness: &Harness, site: &str) {
    harness.run(&["navigate", "--app", "com.apple.Safari", site]);
    let began = Instant::now();
    // Until the page has settled, its link can be refused for that.
    loop {
        let page = harness.run(&["browser_state"]);
        let mut rows = page["view"].as_str().unwrap().lines();
        if let Some(row) = rows.find(|row| row.contains("\"Onwards\" activate"))
            && harness.run(&["activate", row.split(' ').next().unwrap()])["code"] == 0
        {
            break;
        }
        assert!(began.elapsed() < Duration::from_secs(30), "no link");
    }
    eventually(|| {
        let page = harness.run(&["browser_state"]);
        page["view"].as_str().unwrap().contains("Arrived")
    });
}
