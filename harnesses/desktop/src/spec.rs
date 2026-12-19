//! The public commands never accept shell snippets or arbitrary executable paths.
use harness_kit::{Field, Spec};

pub(super) fn policy() -> Spec {
    Spec::new(
        "policy",
        "One desktop per daemon, disabled unless a backend is selected.",
    )
    .field(Field::choice(
        "backend",
        "wayland uses the user portal, mutter-test requires an isolated Docker or KVM lab.",
        &["wayland", "x11", "mutter-test", "hyprland", "sway"],
    ))
    .field(Field::line(
        "screen_lock",
        "Absolute cooperative lock path, defaults to desktop.lock in XDG_RUNTIME_DIR.",
        1,
        1024,
    ))
    .field(Field::int(
        "screen_idle_ms",
        "Release after this many idle ms, default 15000.",
        100,
        120_000,
    ))
    .field(Field::int(
        "wait_limit_ms",
        "Maximum label wait before returning control, default 15000 ms.",
        100,
        15_000,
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
        "Restrict to these exact AT-SPI app names. Disables screenshots and raw input.",
        64,
        (1, 256),
    ))
    .field(Field::flag(
        "launch_installed",
        "Allow all visible installed desktop entries on a dedicated guest.",
    ))
    .field(Field::flag(
        "compact",
        "Keep structured facts and omit duplicate detail in the text view.",
    ))
    .field(Field::flag(
        "auto_observe",
        "After actions refresh the windows, accessible controls or input frame.",
    ))
    .field(Field::flag(
        "terminal_text",
        "Include visible focused terminal text with target checks and images enabled. May expose sensitive output.",
    ))
    .field(Field::int(
        "image_size",
        "Default screenshot long edge, including automatic frames.",
        320,
        2560,
    ))
    .field(Field::flag(
        "target_checks",
        "X11, Hyprland or Sway. Check shortcut window, focused input or pointer region instead of unrelated pixels.",
    ))
    .field(Field::flag(
        "allow_motion",
        "Allow small pixel changes in a stable X11, Hyprland or Sway window.",
    ))
    .field(Field::texts(
        "launch",
        "Allowed installed desktop file IDs, including .desktop. No launches by default.",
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
            "Inspect windows, focus and IDs for close. Only closeable windows can be closed. No screenshot.",
        ),
        Spec::new(
            "browser_state",
            "Read visible browser text, links, tabs and playback controls without a screenshot.",
        ),
        media(),
        navigate(),
        Spec::new("look", "Read the active window's controls and visible terminal text when enabled."),
        Spec::new("windows", "List visible windows with IDs for focus."),
        close(),
        Spec::new("focus", "Request focus for a window from windows.")
            .field(Field::line("window", "Window ID.", 1, 32).required())
            .operand("window"),
        Spec::new(
            "apps",
            "List launchable applications and their desktop file IDs.",
        ),
        Spec::new(
            "launch",
            "Launch an explicitly permitted installed application.",
        )
        .field(Field::line("app", "Desktop file ID including .desktop.", 1, 200).required())
        .operand("app"),
        Spec::new("activate", "Invoke an accessible control's action.")
            .field(element())
            .operand("element"),
        Spec::new(
            "type",
            "Replace an editable=true field. For terminal commands use insert with submit=true.",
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
            "Maximum milliseconds, default 3000. The session may cap this. Prefer short waits.",
            1,
            15000,
        )),
        Spec::new(
            "screenshot",
            "Capture a frame for raw input. Wayland may request permission.",
        )
        .field(Field::int(
            "size",
            "Maximum image edge in pixels, default 1600.",
            320,
            2560,
        )),
        point(Spec::new("click", "Click in the last screenshot."))
            .field(Field::choice(
                "button",
                "Default left.",
                &["left", "middle", "right"],
            ))
            .field(Field::flag("double", "Click twice.")),
        point(Spec::new("move", "Move the pointer to a point.")),
        scroll(),
        frame(Spec::new("page", "Page up or down once in the focused view. Prefer this for reading."))
            .field(Field::choice("direction", "Page direction.", &["up", "down"]).required()),
        point(Spec::new("drag", "Drag with the left button."))
            .field(Field::int("to_x", "Destination x.", 0, 16383).required())
            .field(Field::int("to_y", "Destination y.", 0, 16383).required()),
        key(),
        shortcut(),
        frame(Spec::new(
            "insert",
            "Type a whole line. For a terminal command use submit=true in this call. Printable ASCII on X11 and focused Mutter lab fields, text on Hyprland or Sway.",
        ))
        .field(Field::text("text", "Text to insert.", 1, 4096).required())
        .field(Field::flag(
            "submit",
            "Press Return after inserting one line in the same window.",
        ))
        .operand("text"),
        Spec::new("release", "Drop the connection and screen lock."),
    ]
}

fn scroll() -> Spec {
    point(Spec::new(
        "scroll",
        "Fine wheel scrolling over a point. Use page for a screenful.",
    ))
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

fn media() -> Spec {
    Spec::new(
        "media",
        "Play or pause the single accessible player in the focused browser. Try before clicking video controls.",
    )
    .field(Field::line("window", "Observed focused window ID.", 1, 32).required())
    .field(Field::choice("action", "Desired action.", &["play", "pause"]).required())
}

fn close() -> Spec {
    Spec::new(
        "close",
        "Gracefully close one or more observed application windows by ID. Stops at a pending confirmation. Check closed and pending.",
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
        "Send a key such as Return or a chord using the latest frame from screenshot or input.",
    ))
    .field(Field::line("key", "XKB key or chord.", 1, 80).required())
    .operand("key")
}

fn shortcut() -> Spec {
    Spec::new(
        "shortcut",
        "Send a Ctrl/Alt/Super chord to the observed focused X11, Hyprland or Sway window. Requires target checks.",
    )
    .field(Field::line("window", "Focused window ID from state.", 1, 32).required())
    .field(Field::line("key", "Chord such as ctrl+l or alt+Left.", 1, 80).required())
    .operand("key")
}

fn navigate() -> Spec {
    Spec::new(
        "navigate",
        "Open a URL in the requested browser. This launches it if needed. Send once, then check navigation. Never launch or resend to verify.",
    )
    .field(Field::line("url", "Web URL or domain (defaults to HTTPS).", 1, 4096).required())
    .field(Field::line(
        "app",
        "Use the requested browser's web handler ID from apps, e.g. firefox.desktop. Use 'default' only if no browser was specified.",
        1, 200,
    ).required())
    .operand("url")
}
