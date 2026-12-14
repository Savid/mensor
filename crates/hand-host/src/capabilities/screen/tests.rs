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
}

fn window(package: &str) -> Window {
    Window {
        focus: Some(format!("{package}/{package}.Main")),
        activity: Some(format!("{package}/.Main")),
        visible: vec![package.to_owned(), "com.android.systemui".to_owned()],
        locked: false,
        size: (1440, 3040),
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
        let nodes = self.state.lock().unwrap().nodes.clone();
        Box::pin(async move { Ok(nodes) })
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
    let screen = Screen::new(Guard::new(Arc::clone(&fake), DEFAULT_DENY.iter().copied()));
    (fake, screen)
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
    // Swiping up to unlock is allowed.
    output(
        &screen,
        "swipe",
        json!({"from": [370, 1400], "to": [370, 400], "settleMs": 0, "look": false}),
    )
    .await;

    // With nothing denied, nothing is refused.
    let open = Screen::new(Guard::new(Arc::clone(&fake), Vec::<String>::new()));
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
        DEFAULT_DENY.iter().copied(),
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
        OpensOnTap(Arc::clone(&fake)),
        DEFAULT_DENY.iter().copied(),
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

/// A [`Device`] where a tap brings a denied app to the front.
struct OpensOnTap(Arc<Fake>);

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
            self.0.state.lock().unwrap().window = window(TELEGRAM);
        }
        self.0.act(act)
    }
}
