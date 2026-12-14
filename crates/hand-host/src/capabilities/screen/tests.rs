use std::sync::Mutex;

use mensor_hand::Capability;
use mensor_protocol::Reply;
use serde_json::{Value, json};

use super::*;

const TELEGRAM: &str = "org.telegram.messenger";

/// A screen held in memory. A launch brings that app to the front, with
/// one button; any other action changes nothing.
struct Fake {
    state: Mutex<FakeState>,
}

struct FakeState {
    window: Window,
    nodes: Vec<Node>,
    acts: Vec<Act>,
    captures: usize,
    /// Brought to the front by the next capture, to show a race.
    after_capture: Option<Window>,
    /// Brought to the front by the next read of the elements.
    after_tree: Option<Window>,
    /// System settings by key.
    settings: Vec<(&'static str, String)>,
    /// The fragments the app in front shows.
    fragments: Vec<String>,
}

const LAUNCHER: &str = "com.android.launcher3";

fn surface(package: &str, title: &str) -> Surface {
    Surface {
        package: package.into(),
        title: title.into(),
    }
}

fn window(package: &str) -> Window {
    let title = format!("{package}/{package}.Main");
    Window {
        focus: Some(title.clone()),
        focus_package: Some(package.to_owned()),
        activity: Some(format!("{package}/.Main")),
        visible: vec![package.to_owned(), "com.android.systemui".to_owned()],
        surfaces: vec![
            surface("com.android.systemui", "StatusBar"),
            surface(LAUNCHER, "Taskbar"),
            surface(package, &title),
        ],
        size: (1440, 3040),
        ..Window::default()
    }
}

fn button(package: &str, text: &str, x: u32, y: u32) -> Node {
    Node {
        class: "android.widget.Button".into(),
        text: text.into(),
        package: package.into(),
        bounds: Rect::of(x, y, 200, 100),
        flags: Flags {
            clickable: true,
            ..Flags::default()
        },
        ..Node::default()
    }
}

impl Fake {
    fn new(package: &str) -> Self {
        Self {
            state: Mutex::new(FakeState {
                window: window(package),
                nodes: vec![
                    button(package, "First", 100, 100),
                    button(package, "Second", 1000, 2000),
                ],
                acts: Vec::new(),
                captures: 0,
                after_capture: None,
                after_tree: None,
                settings: vec![
                    ("heads_up_notifications_enabled", "0".into()),
                    ("zen_mode", "2".into()),
                ],
                fragments: Vec::new(),
            }),
        }
    }
}

impl Device for Arc<Fake> {
    fn window(&self) -> BoxFuture<'_, Result<Window, ScreenError>> {
        let window = self.state.lock().unwrap().window.clone();
        Box::pin(async move { Ok(window) })
    }

    fn tree(&self, _all: bool) -> BoxFuture<'_, Result<Vec<Node>, ScreenError>> {
        let mut state = self.state.lock().unwrap();
        let nodes = state.nodes.clone();
        if let Some(next) = state.after_tree.take() {
            state.window = next;
        }
        Box::pin(async move { Ok(nodes) })
    }

    fn setting<'a>(
        &'a self,
        _namespace: &'a str,
        key: &'a str,
    ) -> BoxFuture<'a, Result<Option<String>, ScreenError>> {
        let state = self.state.lock().unwrap();
        let value = state
            .settings
            .iter()
            .find(|(name, _)| *name == key)
            .map(|(_, value)| value.clone());
        Box::pin(async move { Ok(value) })
    }

    fn home(&self) -> BoxFuture<'_, Result<Vec<String>, ScreenError>> {
        Box::pin(async { Ok(vec![LAUNCHER.to_owned()]) })
    }

    fn fragments<'a>(
        &'a self,
        _activity: &'a str,
        _task: Option<u32>,
    ) -> BoxFuture<'a, Result<Vec<String>, ScreenError>> {
        let fragments = self.state.lock().unwrap().fragments.clone();
        Box::pin(async move { Ok(fragments) })
    }

    fn capture(&self) -> BoxFuture<'_, Result<Frame, ScreenError>> {
        let mut state = self.state.lock().unwrap();
        state.captures += 1;
        let (width, height) = state.window.size;
        if let Some(next) = state.after_capture.take() {
            state.window = next;
        }
        let frame = Frame {
            width,
            height,
            rgb: vec![200; (width * height * 3) as usize],
        };
        Box::pin(async move { Ok(frame) })
    }

    fn act<'a>(&'a self, act: &'a Act) -> BoxFuture<'a, Result<(), ScreenError>> {
        let mut state = self.state.lock().unwrap();
        state.acts.push(act.clone());
        if let Act::Launch(package) = act {
            state.window = window(package);
            state.nodes = vec![button(package, "Inside", 600, 1400)];
        }
        Box::pin(async { Ok(()) })
    }
}

fn guarded(package: &str) -> (Arc<Fake>, Screen) {
    let fake = Arc::new(Fake::new(package));
    let screen = Screen::new(Guard::new(Arc::clone(&fake), Policy::deny(DEFAULT_DENY)));
    (fake, screen)
}

/// A screen showing `package` that reads and works only `allow`.
fn allowing(package: &str, allow: &[&str]) -> (Arc<Fake>, Screen) {
    let fake = Arc::new(Fake::new(package));
    let policy = Policy::deny(DEFAULT_DENY).allow(allow);
    (Arc::clone(&fake), Screen::new(Guard::new(fake, policy)))
}

fn set(fake: &Fake, change: impl FnOnce(&mut FakeState)) {
    change(&mut fake.state.lock().unwrap());
}

async fn output(screen: &Screen, operation: &str, input: Value) -> Value {
    match screen.call(operation, input).await {
        Reply::Output(output) => output,
        other => panic!("{operation} gave {other:?}"),
    }
}

async fn error(screen: &Screen, operation: &str, input: Value) -> String {
    match screen.call(operation, input).await {
        Reply::Error(error) => error,
        other => panic!("{operation} did not fail: {other:?}"),
    }
}

#[test]
fn units_shrink_the_long_edge_to_the_limit_and_back() {
    let units = Units::new((1440, 3040));
    assert_eq!(units.size(), (743, 1568));
    assert_eq!(units.from_native((540, 1820)), (279, 939));
    let (x, y) = units.to_native((279, 939));
    assert!(x.abs_diff(540) <= 2 && y.abs_diff(1820) <= 2);
    assert_eq!(units.to_native((5000, 5000)), (1439, 3039));
    let small = Units::new((720, 1280));
    assert_eq!(small.size(), (720, 1280));
    assert_eq!(small.to_native((10, 20)), (10, 20));
    // An edge may lie on the screen's edge, past the last pixel.
    assert_eq!(units.to_edge((743, 1568)), (1440, 3040));
    assert_eq!(small.to_edge((720, 1280)), (720, 1280));
    assert_eq!(small.to_native((720, 1280)), (719, 1279));
}

#[tokio::test]
async fn a_look_numbers_the_elements_and_a_tap_finds_them() {
    let (fake, screen) = guarded("com.android.settings");
    let look = output(&screen, "look", json!({})).await;
    assert_eq!(look["foreground"], "com.android.settings/.Main");
    assert_eq!(look["screen"], json!([743, 1568]));
    assert_eq!(look["changed"], true);
    let lines = look["elements"].as_str().unwrap();
    assert!(
        lines.starts_with("e1 button \"First\" @103,77 click\ne2 button \"Second\""),
        "{lines}"
    );

    let tapped = output(&screen, "tap", json!({"element": "e2", "settleMs": 0})).await;
    assert_eq!(
        fake.state.lock().unwrap().acts,
        [Act::Tap { x: 1100, y: 2050 }]
    );
    // The tap answers with the view after it, which is the same screen here.
    assert_eq!(tapped["changed"], false);
    assert!(
        tapped["elements"]
            .as_str()
            .unwrap()
            .contains("e2 button \"Second\"")
    );

    let tapped = output(
        &screen,
        "tap",
        json!({"x": 103, "y": 103, "settleMs": 0, "look": false}),
    )
    .await;
    assert!(tapped.get("elements").is_none());
    let acts = fake.state.lock().unwrap().acts.clone();
    let Act::Tap { x, y } = acts[1] else {
        panic!("{acts:?}")
    };
    assert!(x.abs_diff(200) <= 2 && y.abs_diff(200) <= 2, "{x},{y}");
    // A view with no elements leaves no ids behind it.
    assert!(
        error(&screen, "tap", json!({"element": "e1"}))
            .await
            .contains("look again")
    );
    assert!(
        error(&screen, "tap", json!({"element": "button"}))
            .await
            .contains("not an element id")
    );
    assert!(
        error(&screen, "tap", json!({"x": 1}))
            .await
            .contains("both x and y")
    );
}

#[tokio::test]
async fn a_view_after_an_action_says_what_changed() {
    let (_, screen) = guarded("com.android.settings");
    output(&screen, "look", json!({})).await;
    let launched = output(
        &screen,
        "launch",
        json!({"package": "com.android.chrome", "settleMs": 0}),
    )
    .await;
    assert_eq!(launched["foreground"], "com.android.chrome/.Main");
    assert_eq!(launched["changed"], true);
    assert!(
        launched["elements"]
            .as_str()
            .unwrap()
            .starts_with("e1 button \"Inside\"")
    );
    // Without elements, only what is in front is compared.
    let pressed = output(
        &screen,
        "key",
        json!({"key": "volume_up", "settleMs": 0, "look": false}),
    )
    .await;
    assert_eq!(pressed["changed"], false);
    assert_eq!(pressed["foreground"], "com.android.chrome/.Main");
}

#[tokio::test]
async fn a_denied_app_is_never_read_and_only_left() {
    let (fake, screen) = guarded("com.android.settings");
    // Launching a denied app is refused outright.
    let refused = error(&screen, "launch", json!({"package": TELEGRAM})).await;
    assert!(refused.starts_with("refused: "), "{refused}");
    assert!(fake.state.lock().unwrap().acts.is_empty());

    // Put there another way, it is named, and nothing more.
    *fake.state.lock().unwrap() = Fake::new(TELEGRAM).state.into_inner().unwrap();
    let look = output(&screen, "look", json!({})).await;
    assert_eq!(look["foreground"], format!("{TELEGRAM}/.Main"));
    assert!(look.get("elements").is_none());
    assert!(look["refused"].as_str().unwrap().contains(TELEGRAM));
    assert!(
        error(&screen, "screenshot", json!({}))
            .await
            .starts_with("refused: ")
    );
    assert_eq!(fake.state.lock().unwrap().captures, 0);
    for (operation, input) in [
        ("tap", json!({"x": 10, "y": 10})),
        ("swipe", json!({"from": [1, 2], "to": [3, 4]})),
        ("type", json!({"text": "hi"})),
        ("key", json!({"key": "enter"})),
    ] {
        assert!(
            error(&screen, operation, input)
                .await
                .starts_with("refused: "),
            "{operation}"
        );
    }
    assert!(fake.state.lock().unwrap().acts.is_empty());
    // Back and home go through, and answer with the view: still refused.
    let back = output(&screen, "key", json!({"key": "back", "settleMs": 0})).await;
    assert!(back.get("refused").is_some() && back.get("elements").is_none());
    output(&screen, "key", json!({"key": "home", "settleMs": 0})).await;
    assert_eq!(
        fake.state.lock().unwrap().acts,
        [Act::Key(Key::Back), Act::Key(Key::Home)]
    );
}

#[tokio::test]
async fn a_denied_app_seen_only_in_the_elements_or_after_a_capture_is_refused() {
    let (fake, screen) = guarded("com.android.settings");
    fake.state
        .lock()
        .unwrap()
        .nodes
        .push(button(TELEGRAM, "Chat", 0, 0));
    let look = output(&screen, "look", json!({})).await;
    assert!(look.get("elements").is_none() && look.get("refused").is_some());

    fake.state.lock().unwrap().after_capture = Some(window(TELEGRAM));
    assert!(
        error(&screen, "screenshot", json!({}))
            .await
            .starts_with("refused: ")
    );
}

#[tokio::test]
async fn the_shade_is_not_read_but_can_be_worked() {
    let (fake, screen) = guarded("com.android.settings");
    {
        let mut state = fake.state.lock().unwrap();
        state.window.focus = Some(window::SHADE.into());
        state.window.locked = true;
    }
    let look = output(&screen, "look", json!({})).await;
    assert_eq!(look["window"], window::SHADE);
    assert_eq!(look["locked"], true);
    assert!(look["refused"].as_str().unwrap().contains("lock screen"));
    assert!(
        error(&screen, "screenshot", json!({}))
            .await
            .starts_with("refused: ")
    );
    // Only leaving, waking and swiping up, to close it or unlock, go
    // through: nothing that could open a message, or answer one.
    for (operation, input) in [
        ("tap", json!({"x": 10, "y": 10})),
        ("swipe", json!({"from": [370, 400], "to": [370, 1400]})),
        ("type", json!({"text": "hi"})),
        ("key", json!({"key": "enter"})),
        ("key", json!({"key": "recents"})),
    ] {
        assert!(
            error(&screen, operation, input.clone())
                .await
                .starts_with("refused: "),
            "{operation} {input}"
        );
    }
    assert!(fake.state.lock().unwrap().acts.is_empty());
    output(
        &screen,
        "swipe",
        json!({"from": [370, 1400], "to": [370, 400], "settleMs": 0, "look": false}),
    )
    .await;
    for key in ["back", "home", "wake"] {
        output(
            &screen,
            "key",
            json!({"key": key, "settleMs": 0, "look": false}),
        )
        .await;
    }
    assert_eq!(fake.state.lock().unwrap().acts.len(), 4);

    // With nothing denied, nothing is refused.
    let open = Screen::new(Guard::new(
        Arc::clone(&fake),
        Policy::deny(Vec::<String>::new()),
    ));
    assert!(
        output(&open, "look", json!({}))
            .await
            .get("elements")
            .is_some()
    );
}

#[tokio::test]
async fn a_screenshot_is_one_pixel_a_screen_unit() {
    let (_, screen) = guarded("com.android.settings");
    let Reply::Shown { output, media } = screen.call("screenshot", json!({})).await else {
        panic!("no image")
    };
    assert_eq!(output["image"], json!([743, 1568]));
    assert_eq!((media[0].width, media[0].height), (743, 1568));
    assert_eq!(media[0].media_type, "image/png");
    assert!(media[0].problem().is_none());

    let Reply::Shown { output, media } = screen
        .call("screenshot", json!({"region": [0, 0, 100, 50]}))
        .await
    else {
        panic!("no image")
    };
    assert_eq!(output["region"], json!([0, 0, 100, 50]));
    // A region is shown at the phone's own resolution: about 1.94 pixels a unit.
    assert!(
        media[0].width.abs_diff(194) <= 2 && media[0].height.abs_diff(97) <= 2,
        "{media:?}"
    );
    assert!(
        error(&screen, "screenshot", json!({"region": [0, 0, 0, 5]}))
            .await
            .contains("width")
    );
}

#[tokio::test]
async fn a_wait_ends_when_the_screen_changes_or_the_text_is_there() {
    let (fake, screen) = guarded("com.android.settings");
    output(&screen, "look", json!({})).await;
    let found = output(&screen, "wait", json!({"text": "second"})).await;
    assert_eq!(found["met"], "appeared");
    let timed_out = output(&screen, "wait", json!({"ms": 300})).await;
    assert_eq!(timed_out["met"], "timeout");

    let other = Arc::clone(&fake);
    let change = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(200)).await;
        other.state.lock().unwrap().nodes.pop();
    });
    let changed = output(&screen, "wait", json!({"ms": 5000})).await;
    change.await.unwrap();
    assert_eq!(changed["met"], "changed");
    let gone = output(&screen, "wait", json!({"gone": "Second", "ms": 1000})).await;
    assert_eq!(gone["met"], "gone");
    assert!(
        error(&screen, "wait", json!({"text": "x", "look": false}))
            .await
            .contains("needs look")
    );
}

#[tokio::test]
async fn only_what_input_text_can_type_is_typed() {
    let (fake, screen) = guarded("com.android.settings");
    output(&screen, "look", json!({})).await;
    output(
        &screen,
        "type",
        json!({"text": "hello there", "element": "e1", "submit": true, "settleMs": 0}),
    )
    .await;
    assert_eq!(
        fake.state.lock().unwrap().acts,
        [
            Act::Tap { x: 200, y: 150 },
            Act::Text("hello there".into()),
            Act::Key(Key::Enter)
        ]
    );
    for bad in ["", "naïve", "two\nlines", "100%s"] {
        assert!(
            !error(&screen, "type", json!({"text": bad}))
                .await
                .is_empty(),
            "{bad}"
        );
    }
    assert!(
        error(&screen, "launch", json!({"package": "rm -rf"}))
            .await
            .contains("not a package")
    );
    assert!(
        error(&screen, "zoom", json!({}))
            .await
            .contains("no operation named zoom")
    );
}

#[test]
fn every_operation_is_declared_with_an_object_schema() {
    let (_, screen) = guarded("com.android.settings");
    let declared = screen.declare();
    let names: Vec<&str> = declared
        .operations
        .iter()
        .map(|op| op.name.as_str())
        .collect();
    assert_eq!(
        names,
        [
            "look",
            "screenshot",
            "tap",
            "swipe",
            "type",
            "key",
            "launch",
            "wait"
        ]
    );
    for op in &declared.operations {
        assert_eq!(op.input["type"], "object", "{}", op.name);
        assert!(op.input["properties"].get("hand").is_none());
    }
    assert!(
        declared.operations[2].input["properties"]
            .get("settleMs")
            .is_some()
    );
}

/// A [`Device`] whose elements cannot be read, as when uiautomator cannot
/// get the screen idle.
struct Unsettled(Arc<Fake>);

impl Device for Unsettled {
    fn window(&self) -> BoxFuture<'_, Result<Window, ScreenError>> {
        self.0.window()
    }

    fn tree(&self, _all: bool) -> BoxFuture<'_, Result<Vec<Node>, ScreenError>> {
        Box::pin(async {
            Err(ScreenError::Failed(
                "the screen's elements cannot be read now".into(),
            ))
        })
    }

    fn capture(&self) -> BoxFuture<'_, Result<Frame, ScreenError>> {
        self.0.capture()
    }

    fn act<'a>(&'a self, act: &'a Act) -> BoxFuture<'a, Result<(), ScreenError>> {
        self.0.act(act)
    }
}

#[tokio::test]
async fn an_action_whose_view_fails_is_still_done() {
    let fake = Arc::new(Fake::new("com.android.settings"));
    let screen = Screen::new(Guard::new(
        Unsettled(Arc::clone(&fake)),
        Policy::deny(DEFAULT_DENY),
    ));
    let tapped = output(&screen, "tap", json!({"x": 10, "y": 10, "settleMs": 0})).await;
    assert_eq!(fake.state.lock().unwrap().acts.len(), 1);
    assert_eq!(tapped["foreground"], "com.android.settings/.Main");
    assert!(
        tapped["lookFailed"]
            .as_str()
            .unwrap()
            .contains("cannot be read")
    );
    assert!(
        error(&screen, "look", json!({}))
            .await
            .contains("cannot be read")
    );
}

#[tokio::test]
async fn a_step_refused_after_others_ran_says_so() {
    // The tap on e1 brings a denied app to the front, so the typing after it is refused.
    let fake = Arc::new(Fake::new("com.android.settings"));
    let screen = Screen::new(Guard::new(
        OpensOnTap(Arc::clone(&fake), window(TELEGRAM)),
        Policy::deny(DEFAULT_DENY),
    ));
    output(&screen, "look", json!({})).await;
    let refused = error(
        &screen,
        "type",
        json!({"text": "hi", "element": "e1", "settleMs": 0}),
    )
    .await;
    assert!(
        refused.starts_with("refused: after 1 of 2 steps ran"),
        "{refused}"
    );
    assert_eq!(
        fake.state.lock().unwrap().acts,
        [Act::Tap { x: 200, y: 150 }]
    );
}

/// A [`Device`] where a tap brings a window to the front.
struct OpensOnTap(Arc<Fake>, Window);

impl Device for OpensOnTap {
    fn window(&self) -> BoxFuture<'_, Result<Window, ScreenError>> {
        self.0.window()
    }

    fn tree(&self, all: bool) -> BoxFuture<'_, Result<Vec<Node>, ScreenError>> {
        self.0.tree(all)
    }

    fn capture(&self) -> BoxFuture<'_, Result<Frame, ScreenError>> {
        self.0.capture()
    }

    fn act<'a>(&'a self, act: &'a Act) -> BoxFuture<'a, Result<(), ScreenError>> {
        if matches!(act, Act::Tap { .. }) {
            self.0.state.lock().unwrap().window = self.1.clone();
        }
        self.0.act(act)
    }

    fn home(&self) -> BoxFuture<'_, Result<Vec<String>, ScreenError>> {
        self.0.home()
    }
}

#[tokio::test]
async fn a_deny_list_is_trimmed_and_denies_the_packages_under_each() {
    let fake = Arc::new(Fake::new("org.telegram.messenger.web"));
    let screen = Screen::new(Guard::new(
        Arc::clone(&fake),
        Policy::deny([" com.discord ", "org.telegram.messenger", ""]),
    ));
    let look = output(&screen, "look", json!({})).await;
    assert!(
        look["refused"]
            .as_str()
            .unwrap()
            .contains("org.telegram.messenger.web")
    );
    // A package that only starts the same is not under it.
    set(&fake, |state| {
        *state = Fake::new("org.telegram.messengerx")
            .state
            .into_inner()
            .unwrap();
    });
    assert!(
        output(&screen, "look", json!({}))
            .await
            .get("elements")
            .is_some()
    );
    set(&fake, |state| {
        *state = Fake::new("com.discord").state.into_inner().unwrap();
    });
    assert!(
        output(&screen, "look", json!({}))
            .await
            .get("refused")
            .is_some()
    );
    for fork in ["org.thunderdog.challegram", "im.molly.app"] {
        let (_, screen) = guarded(fork);
        let look = output(&screen, "look", json!({})).await;
        assert!(look.get("refused").is_some(), "{fork}");
    }
}

#[tokio::test]
async fn an_allow_list_reads_and_works_only_its_apps() {
    let (fake, screen) = allowing("com.android.settings", &["com.android.settings"]);
    // The app, the status bar and the taskbar around it are fine.
    let look = output(&screen, "look", json!({})).await;
    assert!(look.get("elements").is_some(), "{look}");
    output(
        &screen,
        "tap",
        json!({"element": "e1", "settleMs": 0, "look": false}),
    )
    .await;
    assert!(matches!(
        screen.call("screenshot", json!({})).await,
        Reply::Shown { .. }
    ));
    // The keyboard is too.
    set(&fake, |state| {
        state
            .window
            .surfaces
            .push(surface("com.android.inputmethod.latin", "InputMethod"));
    });
    assert!(
        output(&screen, "look", json!({}))
            .await
            .get("elements")
            .is_some()
    );

    // Only its apps are launched.
    let refused = error(&screen, "launch", json!({"package": "com.android.chrome"})).await;
    assert!(
        refused.contains("opens only com.android.settings"),
        "{refused}"
    );
    output(
        &screen,
        "launch",
        json!({"package": "com.android.settings", "settleMs": 0}),
    )
    .await;
}

#[tokio::test]
async fn an_allow_list_refuses_every_other_app_on_the_screen() {
    let (fake, screen) = allowing("com.android.settings", &["com.android.settings"]);
    // Another app's window on the screen, even one not in focus, stops all
    // but leaving.
    set(&fake, |state| {
        *state = Fake::new("com.android.settings")
            .state
            .into_inner()
            .unwrap();
        state
            .window
            .surfaces
            .push(surface("org.example.chat", "PopupWindow:1"));
    });
    let look = output(&screen, "look", json!({})).await;
    assert!(
        look["refused"]
            .as_str()
            .unwrap()
            .contains("org.example.chat"),
        "{look}"
    );
    assert!(
        error(&screen, "tap", json!({"x": 1, "y": 1}))
            .await
            .starts_with("refused: ")
    );
    assert!(
        error(&screen, "screenshot", json!({}))
            .await
            .starts_with("refused: ")
    );
    output(
        &screen,
        "key",
        json!({"key": "back", "settleMs": 0, "look": false}),
    )
    .await;

    // So does another app in front, or the home screen.
    for front in ["com.android.chrome", LAUNCHER] {
        set(&fake, |state| {
            *state = Fake::new(front).state.into_inner().unwrap();
        });
        assert!(
            output(&screen, "look", json!({}))
                .await
                .get("refused")
                .is_some(),
            "{front}"
        );
        assert!(
            error(&screen, "swipe", json!({"from": [1, 9], "to": [1, 2]}))
                .await
                .starts_with("refused: ")
        );
    }
    // An element of another app is refused even when the windows were not.
    set(&fake, |state| {
        *state = Fake::new("com.android.settings")
            .state
            .into_inner()
            .unwrap();
        state.nodes.push(button("org.example.chat", "Hi", 0, 0));
    });
    assert!(
        output(&screen, "look", json!({}))
            .await
            .get("refused")
            .is_some()
    );

    // A denied app is denied even when allowed.
    let (_, both) = allowing(TELEGRAM, &[TELEGRAM]);
    assert!(
        output(&both, "look", json!({}))
            .await
            .get("refused")
            .is_some()
    );
    assert!(
        error(&both, "launch", json!({"package": TELEGRAM}))
            .await
            .contains("may not open")
    );
}

#[tokio::test]
async fn windows_that_cannot_be_trusted_are_refused() {
    let (fake, screen) = guarded("com.android.settings");
    set(&fake, |state| {
        state.window.unreadable = Some("a window's title runs over lines".into());
    });
    let look = output(&screen, "look", json!({})).await;
    assert!(
        look["refused"]
            .as_str()
            .unwrap()
            .contains("runs over lines")
    );
    assert!(
        error(&screen, "tap", json!({"x": 1, "y": 1}))
            .await
            .starts_with("refused: ")
    );
    assert!(
        error(&screen, "screenshot", json!({}))
            .await
            .starts_with("refused: ")
    );
    output(
        &screen,
        "key",
        json!({"key": "home", "settleMs": 0, "look": false}),
    )
    .await;
}

#[tokio::test]
async fn the_recent_apps_and_the_home_apps_menus_are_not_read() {
    let (fake, screen) = guarded(LAUNCHER);
    // The home screen itself is read, but its pixels are not taken.
    assert!(
        output(&screen, "look", json!({}))
            .await
            .get("elements")
            .is_some()
    );
    assert!(
        error(&screen, "screenshot", json!({}))
            .await
            .contains("home screen")
    );
    assert_eq!(fake.state.lock().unwrap().captures, 0);
    for mark in [
        "overview_panel",
        "popup_container",
        "deep_shortcuts_container",
        "snapshot",
    ] {
        set(&fake, |state| {
            let mut node = button(LAUNCHER, "", 0, 0);
            node.id = format!("{LAUNCHER}:id/{mark}");
            state.nodes = vec![node];
        });
        let look = output(&screen, "look", json!({})).await;
        assert!(
            look["refused"].as_str().unwrap().contains("recent apps"),
            "{mark}"
        );
    }
    // A recents activity of its own, as some launchers have.
    set(&fake, |state| {
        *state = Fake::new(LAUNCHER).state.into_inner().unwrap();
        state.window.activity = Some(format!("{LAUNCHER}/com.android.quickstep.RecentsActivity"));
    });
    assert!(
        output(&screen, "look", json!({})).await["refused"]
            .as_str()
            .unwrap()
            .contains("recent apps")
    );
}

#[tokio::test]
async fn settings_pages_of_other_apps_notifications_are_not_read() {
    let (fake, screen) = guarded("com.android.settings");
    set(&fake, |state| {
        state.window.activity =
            Some("com.android.settings/.notification.history.NotificationHistoryActivity".into());
    });
    let look = output(&screen, "look", json!({})).await;
    assert!(
        look["refused"]
            .as_str()
            .unwrap()
            .contains("NotificationHistory")
    );
    set(&fake, |state| {
        state.window.activity = Some("com.android.settings/.SubSettings".into());
        state.fragments = vec!["ReportFragment".into(), "ConversationListSettings".into()];
    });
    let look = output(&screen, "look", json!({})).await;
    assert!(
        look["refused"]
            .as_str()
            .unwrap()
            .contains("ConversationListSettings")
    );
    assert!(
        error(&screen, "screenshot", json!({}))
            .await
            .starts_with("refused: ")
    );
    // Other pages are read.
    set(&fake, |state| {
        state.fragments = vec!["TopLevelSettings".into()];
    });
    assert!(
        output(&screen, "look", json!({}))
            .await
            .get("elements")
            .is_some()
    );
}

#[tokio::test]
async fn settings_that_keep_messages_off_the_screen_must_go_on_holding() {
    let (fake, screen) = guarded("com.android.settings");
    assert!(
        output(&screen, "look", json!({}))
            .await
            .get("elements")
            .is_some()
    );
    for (key, value) in [("heads_up_notifications_enabled", "1"), ("zen_mode", "0")] {
        set(&fake, |state| {
            state
                .settings
                .iter_mut()
                .find(|(name, _)| *name == key)
                .unwrap()
                .1 = value.into();
        });
        let look = output(&screen, "look", json!({})).await;
        assert!(look["refused"].as_str().unwrap().contains(key), "{look}");
        assert!(error(&screen, "screenshot", json!({})).await.contains(key));
        set(&fake, |state| {
            *state = Fake::new("com.android.settings")
                .state
                .into_inner()
                .unwrap();
        });
        assert!(
            output(&screen, "look", json!({}))
                .await
                .get("elements")
                .is_some()
        );
    }
    // Settings that did not hold at the start are not asked to.
    let fake = Arc::new(Fake::new("com.android.settings"));
    set(&fake, |state| state.settings.clear());
    let screen = Screen::new(Guard::new(Arc::clone(&fake), Policy::deny(DEFAULT_DENY)));
    assert!(
        output(&screen, "look", json!({}))
            .await
            .get("elements")
            .is_some()
    );
    set(&fake, |state| {
        state.settings = vec![("zen_mode", "0".into())];
    });
    assert!(
        output(&screen, "look", json!({}))
            .await
            .get("elements")
            .is_some()
    );
}

#[tokio::test]
async fn what_comes_in_front_while_the_elements_are_read_is_checked() {
    let (fake, screen) = guarded("com.android.settings");
    let mut shade = window("com.android.settings");
    shade.focus = Some(window::SHADE.into());
    set(&fake, |state| state.after_tree = Some(shade));
    let look = output(&screen, "look", json!({})).await;
    assert!(look.get("elements").is_none(), "{look}");
    assert!(look["refused"].as_str().unwrap().contains("shade"));
}

#[tokio::test]
async fn each_step_of_a_type_checks_what_is_in_front() {
    // Under an allow list, a tap that opens another app stops the typing.
    let fake = Arc::new(Fake::new("com.android.settings"));
    let screen = Screen::new(Guard::new(
        OpensOnTap(Arc::clone(&fake), window("com.android.chrome")),
        Policy::deny(DEFAULT_DENY).allow(["com.android.settings"]),
    ));
    output(&screen, "look", json!({})).await;
    let refused = error(
        &screen,
        "type",
        json!({"text": "hi", "element": "e1", "submit": true}),
    )
    .await;
    assert!(
        refused.starts_with("refused: after 1 of 3 steps ran"),
        "{refused}"
    );
    // And so does the shade coming down.
    let mut shade = window("com.android.settings");
    shade.focus = Some(window::SHADE.into());
    let fake = Arc::new(Fake::new("com.android.settings"));
    let screen = Screen::new(Guard::new(
        OpensOnTap(Arc::clone(&fake), shade),
        Policy::deny(DEFAULT_DENY),
    ));
    output(&screen, "look", json!({})).await;
    let refused = error(&screen, "type", json!({"text": "hi", "element": "e1"})).await;
    assert!(
        refused.starts_with("refused: after 1 of 2 steps ran"),
        "{refused}"
    );
    assert_eq!(fake.state.lock().unwrap().acts.len(), 1);
}

#[tokio::test]
async fn a_wait_after_an_action_not_looked_at_sees_the_elements_change() {
    let (fake, screen) = guarded("com.android.settings");
    output(&screen, "look", json!({})).await;
    output(
        &screen,
        "tap",
        json!({"x": 1, "y": 1, "settleMs": 0, "look": false}),
    )
    .await;
    set(&fake, |state| {
        state.nodes.pop();
    });
    let waited = output(&screen, "wait", json!({"ms": 2000})).await;
    assert_eq!(waited["met"], "changed");
}

/// A [`Device`] whose elements take a while to read, and that counts how
/// many calls run at once.
struct Slow {
    fake: Arc<Fake>,
    took: Duration,
    running: std::sync::atomic::AtomicUsize,
    most: std::sync::atomic::AtomicUsize,
}

impl Device for Arc<Slow> {
    fn window(&self) -> BoxFuture<'_, Result<Window, ScreenError>> {
        self.fake.window()
    }

    fn tree(&self, all: bool) -> BoxFuture<'_, Result<Vec<Node>, ScreenError>> {
        use std::sync::atomic::Ordering::SeqCst;
        Box::pin(async move {
            let now = self.running.fetch_add(1, SeqCst) + 1;
            self.most.fetch_max(now, SeqCst);
            sleep(self.took).await;
            self.running.fetch_sub(1, SeqCst);
            self.fake.tree(all).await
        })
    }

    fn capture(&self) -> BoxFuture<'_, Result<Frame, ScreenError>> {
        self.fake.capture()
    }

    fn act<'a>(&'a self, act: &'a Act) -> BoxFuture<'a, Result<(), ScreenError>> {
        self.fake.act(act)
    }
}

fn slow(took: Duration) -> (Arc<Slow>, Screen) {
    let slow = Arc::new(Slow {
        fake: Arc::new(Fake::new("com.android.settings")),
        took,
        running: 0.into(),
        most: 0.into(),
    });
    (
        Arc::clone(&slow),
        Screen::new(Guard::new(slow, Policy::deny(DEFAULT_DENY))),
    )
}

#[tokio::test]
async fn a_wait_does_not_start_a_look_it_cannot_finish() {
    let (_, screen) = slow(Duration::from_millis(400));
    output(&screen, "look", json!({})).await;
    let started = Instant::now();
    let waited = output(&screen, "wait", json!({"ms": 600})).await;
    assert_eq!(waited["met"], "timeout");
    // One look of 400ms, then not another that would end at 800ms or more.
    assert!(
        started.elapsed() < Duration::from_millis(750),
        "{:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn operations_run_one_at_a_time() {
    let (slow, screen) = slow(Duration::from_millis(50));
    let screen = Arc::new(screen);
    let calls: Vec<_> = (0..4)
        .map(|_| {
            let screen = Arc::clone(&screen);
            tokio::spawn(async move { screen.call("look", json!({})).await })
        })
        .collect();
    for call in calls {
        call.await.unwrap();
    }
    assert_eq!(slow.most.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_region_at_the_edge_keeps_the_last_pixel() {
    let fake = Arc::new(Fake::new("com.android.settings"));
    set(&fake, |state| state.window.size = (720, 1280));
    let screen = Screen::new(Guard::new(Arc::clone(&fake), Policy::deny(DEFAULT_DENY)));
    let Reply::Shown { media, .. } = screen
        .call("screenshot", json!({"region": [700, 1260, 20, 20]}))
        .await
    else {
        panic!("no image")
    };
    assert_eq!((media[0].width, media[0].height), (20, 20));
}
