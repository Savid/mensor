//! The public commands never accept shell snippets or arbitrary executable paths.
use harness_kit::{Field, Spec};
use serde_json::Value;

/// Why there can be no video as `policy` asks for it, instead of none without a word.
pub(super) fn check_video(policy: &Value) -> Result<(), String> {
    let has = |name: &str| !policy[name].is_null();
    if has("video") != has("video_viewer") {
        return Err("video and video_viewer go together".into());
    }
    let images =
        policy["allow"].as_array().is_none_or(Vec::is_empty) && policy["no_images"] != true;
    let portal = policy["backend"] == "wayland" || policy["backend"] == "mutter-test";
    if has("video") && !(images && portal) {
        return Err("video needs the backend wayland, without allow or no_images".into());
    }
    Ok(())
}

pub(super) fn policy() -> Spec {
    Spec::new(
        "policy",
        "One desktop per daemon, disabled unless a backend is selected.",
    )
    .field(Field::choice(
        "backend",
        "wayland uses the user portal. mutter-test requires an isolated Docker or KVM lab. macos uses the installed desktop-macos transport beside the resolved harness executable.",
        &["wayland", "x11", "mutter-test", "hyprland", "sway", "macos"],
    ))
    .field(Field::line(
        "screen_lock",
        "Absolute cooperative lock path, defaults to desktop.lock in XDG_RUNTIME_DIR.",
        1,
        1024,
    ))
    .field(Field::int(
        "screen_idle_ms",
        "Give up the screen, and forget frames and IDs, after this many idle ms. Default 60000.",
        100,
        120_000,
    ))
    .field(Field::int(
        "wait_limit_ms",
        "Maximum label wait before returning control, default 15000 ms.",
        100,
        15_000,
    ))
    .field(Field::line(
        "remember_consent",
        "Portal only. Absolute path of a file that keeps the person's permission for the next session. By default each one asks.",
        1,
        1024,
    ))
    .field(Field::line(
        "video",
        "wayland and mutter-test. Absolute path of a socket, this session's own, that gives the shared monitor as H.264 to video_viewer.",
        1,
        100,
    ))
    .field(Field::int(
        "video_viewer",
        "Process id of the program that may watch video. The video ends with it.",
        1,
        4_194_304,
    ))
    .field(Field::flag(
        "read_only",
        "Forbid input, focus and launches.",
    ))
    .field(Field::flag(
        "no_images",
        "Forbid screenshots and coordinate or keyboard input.",
    ))
    .field(Field::texts(
        "allow",
        "Linux only. Restrict to these exact AT-SPI app names. Disables screenshots and raw input.",
        64,
        (1, 256),
    ))
    .field(Field::flag(
        "launch_installed",
        "Allow all visible installed desktop entries on a dedicated guest.",
    ))
    .field(Field::int(
        "image_size",
        "Longest edge of a screenshot in pixels, when the request names none. Default 1600.",
        320,
        2560,
    ))
    .field(Field::texts(
        "launch",
        "Allowed desktop file IDs including .desktop or macOS bundle IDs. No launches by default.",
        32,
        (1, 200),
    ))
}

fn frame(s: Spec) -> Spec {
    s.field(
        Field::line(
            "frame",
            "Copy facts.frame from the latest image exactly. Single use.",
            1,
            32,
        )
        .required(),
    )
}

fn point(s: Spec) -> Spec {
    frame(s)
        .field(Field::int("x", "Pixel x in the latest returned image.", 0, 16383).required())
        .field(Field::int("y", "Pixel y in the latest returned image.", 0, 16383).required())
}

pub(super) fn commands() -> Vec<Spec> {
    let element = || Field::line("element", "Current element ID.", 1, 32).required();
    vec![
        Spec::new(
            "status",
            "Check backend capabilities without starting screen capture.",
        ),
        Spec::new(
            "state",
            "List the windows with their IDs, and which has focus. No screenshot.",
        ),
        Spec::new(
            "browser_state",
            "Read what the focused browser shows of its page now: URL, text, tabs, links, buttons and fields, with an ID each. Scroll or find with ctrl+f for the rest. Dialogs and the browser's own controls need look.",
        ),
        navigate(),
        Spec::new(
            "look",
            "Read the active window's controls, with an ID each, and a focused terminal's text. IDs last until the next input or wait.",
        ),
        close(),
        Spec::new("focus", "Bring a window from state to the front.")
            .field(Field::line("window", "Window ID.", 1, 32).required())
            .operand("window"),
        Spec::new(
            "apps",
            "List launchable applications and their desktop file or bundle IDs.",
        ),
        Spec::new(
            "launch",
            "Launch an explicitly permitted installed application.",
        )
        .field(Field::line("app", "Desktop file ID including .desktop or macOS bundle ID.", 1, 200).required())
        .operand("app"),
        Spec::new("activate", "Press, toggle or open a control marked activate. Click the others in a screenshot.")
            .field(element())
            .operand("element"),
        Spec::new(
            "type",
            "Replace the whole contents of a control marked editable. The focus stays where it was: activate the field to submit it, or click it before a key. Terminals take insert.",
        )
        .field(element())
        .field(Field::text("text", "Replacement text.", 0, 4096).required())
        .operand("text"),
        Spec::new(
            "wait",
            "Wait for a title, accessible label or available terminal text. Omit text to wait for a change in the active window or its controls.",
        )
        .field(Field::line("text", "Case sensitive substring.", 1, 256))
        .operand("text")
        .field(Field::int(
            "timeout",
            "Maximum milliseconds, default 3000. The session may cap this. A slow application can add seconds.",
            1,
            15000,
        )),
        Spec::new(
            "screenshot",
            "See the screen. The frame it returns is what click, key, insert and the others need. They return a new one themselves.",
        )
        .field(Field::int(
            "size",
            "Longest edge of the image in pixels. The session sets the default.",
            320,
            2560,
        )),
        point(Spec::new("click", "Click in the last screenshot. Context menus require button=right."))
            .field(Field::choice(
                "button",
                "Mouse button. Omitted means left. Right opens a context menu where available.",
                &["left", "middle", "right"],
            ))
            .field(Field::flag("double", "Click twice.")),
        point(Spec::new("move", "Move the pointer to a point.")),
        scroll(),
        frame(Spec::new("page", "Page up or down once in the focused view."))
            .field(Field::choice("direction", "Page direction.", &["up", "down"]).required()),
        point(Spec::new("drag", "Drag with the left button."))
            .field(Field::int("to_x", "Destination x.", 0, 16383).required())
            .field(Field::int("to_y", "Destination y.", 0, 16383).required()),
        key(),
        frame(Spec::new(
            "insert",
            "Type a line where the keyboard focus is. X11, the portal and the Mutter lab take printable ASCII only, for other text use type.",
        ))
        .field(Field::text("text", "Text to insert.", 1, 4096).required())
        .field(Field::flag(
            "submit",
            "Press Return after inserting one line in the same window.",
        ))
        .operand("text"),
        Spec::new("release", "Give up the screen now, for a person or another session. Frames and IDs go with it."),
    ]
}

fn scroll() -> Spec {
    point(Spec::new("scroll", "Fine wheel scrolling over a point."))
        .field(
            Field::choice(
                "direction",
                "Scroll direction.",
                &["up", "down", "left", "right"],
            )
            .required(),
        )
        .field(Field::int("ticks", "Wheel steps, default 3.", 1, 30))
}

fn close() -> Spec {
    Spec::new(
        "close",
        "Gracefully close one or more observed application windows by ID. Stops at a pending confirmation. Reports closed and pending windows.",
    )
    .field(Field::texts(
        "windows",
        "List of distinct closeable window IDs from state, in order.",
        16,
        (1, 32),
    ).required())
}

fn key() -> Spec {
    frame(Spec::new(
        "key",
        "Press one key or chord in the focused window.",
    ))
    .field(Field::line(
            "key",
            "An XKB name such as Return, Escape, Tab, BackSpace, Page_Down, Down, F5, minus or a, after any of ctrl, alt, shift, super and primary (Command on a Mac, ctrl elsewhere): ctrl+s, ctrl+shift+Tab.",
            1,
            80,
        ).required())
    .operand("key")
}

fn navigate() -> Spec {
    Spec::new(
        "navigate",
        "Open a URL in the requested browser. This launches it if needed. Each call submits one navigation request.",
    )
    .field(Field::line("url", "Web URL or domain (defaults to HTTPS).", 1, 4096).required())
    .field(Field::line(
        "app",
        "Browser web handler ID from apps, e.g. firefox.desktop, or 'default' for the system handler.",
        1, 200,
    ).required())
    .operand("url")
}
