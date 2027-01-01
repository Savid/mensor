"""Private adapter for the Rust daemon. Only load the embedded modules it sends at startup."""
import base64
import contextlib
import ctypes
import io
import itertools
import json
import os
import re
import secrets
import select
import signal
import sys
import time
from typing import NamedTuple

# A daemon that crashes must not leave this process typing. The exit still releases held input.
signal.signal(signal.SIGTERM, lambda *_: sys.exit(1))
ctypes.CDLL(None).prctl(1, signal.SIGTERM)  # PR_SET_PDEATHSIG

# Never share the protocol socket with a desktop application or library diagnostics.
source = os.fdopen(os.dup(0), "rb")
sink = os.fdopen(os.dup(0), "wb")
# The daemon's word that nobody waits for the request under way: see `Gone` in bridge.rs.
gone = os.dup(1)
with open(os.devnull, "r+b") as null:
    os.dup2(null.fileno(), 0)
    os.dup2(null.fileno(), 1)
config = json.loads(source.readline())
policy = config["policy"]
backend = policy["backend"]
allowed = policy.get("allow", [])
private = backend == "mutter-test"
readonly = policy.get("read_only", False)
images = not (allowed or policy.get("no_images"))
moving = policy.get("moving_screen", False)
files = policy.get("file_urls", False)
direct = backend in ("hyprland", "sway")
managed = direct or backend == "x11"
local_capture = managed or private
last_view = None
observed_focus = None
visual = None
tree = None
frame = None
# A counter prevents reuse within the worker. Random digits keep the next
# reference unpredictable and distinguish workers after a restart.
frame_ids = itertools.count(1)
seen = set()
windows = {}
lapsed = False
dialog_told = False
browser_view = False
RAW_ACTIONS = {"move", "click", "drag", "scroll", "page", "key", "insert"}


def over(seconds=0):
    """Whether nobody waits for this request any more, or no longer does within these seconds."""
    return bool(select.select([gone], [], [], seconds)[0])


def wanted():
    """Asked right before anything is done, as what comes first can take a while."""
    if over():
        raise ValueError("nobody waits for this any more")


def load(name):
    module = {"__name__": name}
    exec(compile(config[name], name + ".py", "exec"), module)
    return module


targets = load("targets")


def display():
    global visual
    if visual is None:
        if direct:
            visual = load("wlroots")[backend.title()](read_only=readonly)
        elif backend == "x11":
            visual = load("x11")["X11"]()
        else:
            visual = load("wayland")["Wayland"](private=private, read_only=readonly,
                                               remember=policy.get("remember_consent"))
    return visual


def accessibility():
    global tree
    if tree is None:
        foreground = (lambda: display().active()) if managed else None
        headless = private and os.environ.get("WAYLAND_DISPLAY") == "wayland-test"
        try:
            module = load("accessibility")
        except ValueError as e:  # GI's word for a typelib that is not installed.
            raise RuntimeError(str(e)) from None
        tree = module["Accessibility"](headless=headless, foreground=foreground,
                                                      page_text=images, files=files)
    return tree


def check_app(info):
    if allowed and info["app"] not in allowed:
        raise ValueError("active application outside startup policy")


def signature(info):
    return (info["window"], info["title"], info.get("terminal_text"),
            tuple((e["id"], e.get("focused")) for e in info["elements"]))


def observe(browser=False, *, retry=True):
    global browser_view, last_view, observed_focus
    browser_view = browser
    seen.clear()
    reader = accessibility()
    try:
        if allowed:
            check_app(reader.active())
        before = active() if browser and managed and images else None
        info = reader.browser(read_text=images) if browser else reader.look(terminal_text=managed and images)
        if before and before.get("id") and active() == before:
            observed_focus = before
            info["focused"] = before["id"]
    except reader.Transition:
        if not retry:
            raise
        time.sleep(.06)
        return observe(browser, retry=False)
    check_app(info)
    last_view = None if browser else signature(info)
    seen.update(item["id"] for item in info["elements"])
    seen.update(item["id"] for item in info.get("tabs", []))
    return info


def screen_result(reason, detail, **facts):
    # Do not attach controls from a previous scan to the new screen.
    reset()
    result = action_result(facts, True)
    result.update(reason=reason, detail=detail)
    return result


def wait_for(args):
    global dialog_told
    reader = accessibility()
    timeout = min(args.get("timeout", 3000), policy.get("wait_limit_ms", 15000))
    end = time.monotonic() + timeout / 1000
    visual_wait = images and local_capture
    text = args.get("text")
    baseline = last_view
    # An app can open a new window between the last action and this call,
    # before it registers any accessible controls.
    previous = None
    if visual_wait:
        previous = frame.foreground if frame else observed_focus
    # Probe instead of listening: at-spi2-core turns accessibility off for the whole
    # session when the last client that registered for events leaves.
    initial = None
    while True:
        if visual_wait and managed:
            current = active()
            if current and current.get("id"):
                if previous is not None and not targets["same_window"](previous, current):
                    return screen_result("changed", "Focus changed. Check the new screen.")
                if text and text in current["title"]:
                    return screen_result("done", "Matched the active window title.")
                if previous is not None and current["title"] != previous["title"]:
                    return screen_result("changed", "Title changed. Check the new screen.")
                previous = current
        try:
            info = observe(retry=False)
        except reader.Transition:
            info = None
        if info is not None:
            if initial and reader.observed_window != initial:
                if visual_wait:
                    return screen_result("changed", "Active window changed. Check the new screen.")
                return {"reason": "changed", "facts": info, "detail": "active window changed"}
            initial = reader.observed_window
            dialog_told = dialog_told and info.get("dialog", False)
            if text and any(text in s for s in [info["title"], *(e["name"] for e in info["elements"])]):
                return done(info)
            if info.get("dialog") and visual_wait and not dialog_told:
                dialog_told = True
                return screen_result("changed", "A dialog needs attention. Inspect the screen.")
            if text and text in info.get("terminal_text", ""):
                if visual_wait:
                    return screen_result("done", "Matched visible terminal text.")
                return done(info)
            if not text:
                if baseline is not None and baseline != last_view:
                    if visual_wait:
                        return screen_result("done", "Accessible content changed.")
                    return done(info)
                baseline = last_view
            if (visual_wait and "terminal_text" not in info
                    and any(e["role"] == "terminal" and e["focused"] for e in info["elements"])):
                return screen_result("bound", "Terminal output is not searchable by wait. "
                                     "Read this screen. Use insert with submit=true for a command.")
        remaining = end - time.monotonic()
        if remaining <= 0:
            if visual_wait:
                detail = "No accessible focus" if info is None else "Label not found"
                if not text:
                    detail = "No change observed"
                return screen_result("bound", detail + ". Inspect the current screen before continuing.")
            if info is None:
                return {"reason": "bound", "detail": "focus unavailable, use state or screenshot"}
            return {"reason": "bound", "facts": info, "detail": "wait expired"}
        if over(min(remaining, .1 if visual_wait else .25)):
            return {"reason": "bound", "detail": "nobody waits any more"}


def active():
    try:
        if managed:
            return display().active()
        return accessibility().active()
    except (RuntimeError, ValueError, ImportError):
        return None


def same_front(before, now):
    """Whether the same window is in front. Where the screen may move, its title may too."""
    return before == now or bool(moving and before and now and dict(before, title=None) == dict(now, title=None))


def pixels():
    from PIL import Image
    raw = display().capture()
    with Image.open(io.BytesIO(raw)) as im:
        if im.width * im.height > 40_000_000:
            raise RuntimeError("monitor exceeds 40 megapixels")
        return im.convert("RGB")


class InputTarget(NamedTuple):
    role: str
    identity: str
    bounds: tuple | None


class Frame(NamedTuple):
    token: str
    size: tuple
    native: tuple
    foreground: dict | None
    pixels: object
    field: InputTarget | None
    screen: str | None
    layers: list | None
    above: list | None
    control: str | None


def input_target(foreground, *, continuing=False):
    if not foreground:
        return None
    try:
        if not managed:
            field = accessibility().focused_input(window=foreground["window"], continuing=continuing)
        elif foreground.get("pid"):
            field = accessibility().focused_input(foreground["pid"])
        else:
            return None
        if field:
            role, identity = field
            bounds = display().client_bounds(foreground) if backend == "x11" else None
            return InputTarget(role, identity, bounds)
    except (ImportError, RuntimeError, AttributeError, ValueError):
        pass
    return None


def focused_control(foreground):
    """What input_target just found to have the keyboard instead of a field, on a desktop whose compositor does not
    say. None for GNOME Shell's: its prompts are the person's."""
    if managed or not foreground or foreground["app"] == "gnome-shell":
        return None
    return accessibility().control


def unreadable():
    """What the caller can do where no application says that it has the keyboard."""
    why = ("accessibility is off in this session, so browsers and Electron applications cannot be read"
           if accessibility().enabled() is False else "the application in front cannot be read")
    return why + ": take a screenshot, then click or scroll what it shows"


def snapshot(args):
    global frame, last_view
    frame = None
    before = active()
    field = input_target(before)
    control = focused_control(before)
    # Read before the image, so that a change in between makes the frame stale, not wrong.
    screen = accessibility().terminal_screen() if field and field.role == "terminal" else None
    layers = display().layers() if managed else None
    above = display().above() if managed and moving else None
    im = pixels()
    native = im.size
    pixels_seen = im.copy()
    foreground = active()
    if managed and foreground is None:
        raise RuntimeError("cannot verify active compositor window")
    if managed and not same_front(before, foreground):
        raise ValueError("window changed during screenshot, take another")
    if not managed:
        # A loading app may still be changing focus. Preserve the screenshot,
        # but never authorize a line from an ambiguous observation.
        if before != foreground or (field, control) != (input_target(foreground), focused_control(foreground)):
            field = control = None
    elif field != input_target(foreground):
        raise ValueError("input focus changed during screenshot, take another")
    im.thumbnail((args.get("size", policy.get("image_size", 1600)),) * 2)
    output = io.BytesIO()
    im.save(output, "PNG", compress_level=2)
    mime = "image/png"
    if output.tell() > 3 * 1024**2:
        output = io.BytesIO()
        im.save(output, "JPEG", quality=80)
        mime = "image/jpeg"
    if output.tell() > 3 * 1024**2:
        raise RuntimeError("image too large, request a smaller size")
    token = f"f{next(frame_ids)}{secrets.randbelow(100_000_000):08d}"
    frame = Frame(token, im.size, native, foreground, pixels_seen, field, screen, layers, above, control)
    facts = dict(frame=token, width=im.width, height=im.height,
                 native_width=native[0], native_height=native[1])
    if backend == "wayland":
        # The window with the keyboard may be on a monitor that is not shared, and nothing says where it is.
        shown_as = foreground or {}
        facts.update(focused_app=shown_as.get("app"), focused_title=shown_as.get("title"), **display().notes())
    if field and field.role == "terminal":
        facts["input_role"] = "terminal"
        if managed:
            try:
                info = accessibility().look(terminal_text=True)
                if "terminal_text" in info and active() == foreground and input_target(foreground) == field:
                    facts["terminal_text"] = info["terminal_text"]
                    last_view = signature(info)
            except (ImportError, RuntimeError, ValueError):
                pass
    return dict(reason="done", facts=facts,
                image=dict(mediaType=mime, width=im.width, height=im.height,
                           data=base64.b64encode(output.getvalue()).decode("ascii")))


MODIFIERS = {"ctrl": "Control_L", "control": "Control_L", "primary": "Control_L", "shift": "Shift_L",
             "alt": "Alt_L", "super": "Super_L", "cmd": "Super_L", "meta": "Super_L"}
# What browsers and other tools call these keys. The rest go by their XKB names.
KEYS = {"enter": "Return", "return": "Return", "esc": "Escape", "escape": "Escape", "tab": "Tab",
        "backspace": "BackSpace", "delete": "Delete", "del": "Delete", "insert": "Insert",
        "home": "Home", "end": "End", "pageup": "Page_Up", "page_up": "Page_Up",
        "pagedown": "Page_Down", "page_down": "Page_Down", "up": "Up", "down": "Down",
        "left": "Left", "right": "Right", "arrowup": "Up", "arrowdown": "Down",
        "arrowleft": "Left", "arrowright": "Right", "space": "space",
        "-": "minus", "=": "equal", "/": "slash", ".": "period", ",": "comma"}


# The desktop takes Super itself, wherever the focus is. The others only move.
SUPER = ["Super_L"]
MOVES = (["Tab"], ["Page_Up"], ["Page_Down"])


def chord(name):
    *prefix, key = name.split("+")
    mods = [MODIFIERS.get(s.lower()) for s in prefix]
    key = KEYS.get(key.lower(), key.upper() if re.fullmatch("f[0-9]+", key) else key)
    if None in mods or len(set(mods)) != len(mods) or not re.fullmatch("[A-Za-z0-9_]+", key):
        raise ValueError(f"unknown key {name!r}, use names such as Return, Page_Down, F5, minus or ctrl+shift+s")
    if len(key) == 1 and key.isupper():
        # Ctrl+A means the A key. A letter alone means the capital.
        key = key.lower()
        mods = mods or ["Shift_L"]
    return mods + [key]


def unchanged(now, expected, field):
    """Whether the keyboard's surroundings are as observed, but for a blinking caret."""
    if now.size != expected.size:
        return False
    if field and field.bounds:
        now, expected = now.crop(field.bounds), expected.crop(field.bounds)
    return targets["only_a_caret"](expected, now, 24, range(65))


class TargetChanged(ValueError):
    """Detected before sending input. No action should be replayed."""


def raw(cmd, args, insert_deadline, notes):
    """Sends it, and adds to `notes` what the caller should know of it."""
    global frame
    if frame is None or args.get("frame") != frame.token:
        raise TargetChanged(("frame expired while the screen was idle" if lapsed else
                             "frame already used or replaced") + ", take a screenshot")
    _, (w, h), (nw, nh), foreground, observed, field, screen, layers, above, control = frame

    def point(prefix=""):
        x, y = args[prefix + "x"], args[prefix + "y"]
        if not (0 <= x < w and 0 <= y < h):
            raise ValueError("point outside screenshot")
        return ((2*x + 1) * nw // (2*w), (2*y + 1) * nh // (2*h))

    points, keys = [], None
    if cmd == "page":
        if field or not foreground or not (foreground.get("id") or foreground.get("window")):
            raise ValueError("page requires a focused view outside a text field or terminal, use scroll instead")
        keys = ["Page_Down" if args["direction"] == "down" else "Page_Up"]
    elif cmd == "key":
        keys = chord(args["key"])
    elif cmd == "insert":
        if not managed and not field:
            raise ValueError(unreadable() if not foreground else accessibility().missed
                             or "click a terminal or editable field first, which returns a new frame")
    else:
        x, y = point()
        points.append((x, y))
    if cmd == "drag":
        tx, ty = point("to_")
        points.append((tx, ty))
    frame = None
    dev = display()
    if managed and not points and not foreground.get("id"):
        raise TargetChanged("no focused window")

    def check_field(error=ValueError, *, continuing=False, submit=False):
        # A window may get a new title from what is typed. For Return only a terminal's may.
        if (input_target(foreground, continuing=continuing) != field
                or submit and field.role != "terminal" and not same_front(foreground, active())):
            raise error("input focus changed, check the field before continuing")

    # Chords can act on the whole document even with an editable field
    # focused, and Return on a dialog's default button. Terminals keep the
    # same widget across shell prompts. Through the portal any field can be
    # a terminal that does not say so, such as one in a browser.
    if managed:
        still = (not field or field.role == "terminal" or args.get("submit")
                 or cmd == "key" and (len(keys) > 1 or keys == ["Return"]))
    else:
        still = not (keys == SUPER or control and keys in MOVES)

    # Where nothing says which window is in front, only the picture can tell another one.
    loose = moving and foreground and (foreground.get("id") or foreground.get("window"))

    def looks(now, same, otherwise):
        """Where it refuses without `moving_screen`, that asks what pixels told too. Elsewhere it asks no more."""
        if same:
            return
        if not loose or now.size != observed.size:
            raise TargetChanged(otherwise)
        # X11 has told what is on top at a point.
        if managed and (direct or not points) and dev.above() != above:
            raise TargetChanged("something opened or closed above the window, take a new screenshot")
        notes["target_changed"] = True

    def verify():
        if points or still:
            now = pixels()
            if points:
                if managed and not dev.same_layers(layers, dev.layers(), points):
                    raise TargetChanged("pointer target changed, take a new screenshot")
                looks(now, targets["same_region"](observed, now, points), "pointer target changed, take a new screenshot")
            else:
                looks(now, unchanged(now, observed, field), "screen changed, take a new screenshot" + (
                    "" if managed else ". If something on it keeps moving, click or scroll with that one instead"))
        if not points:
            check_field(TargetChanged)
            if focused_control(foreground) != control:
                raise TargetChanged("input focus changed, take a new screenshot")
            if screen is not None and accessibility().terminal_screen() != screen:
                looks(now, False, "terminal output changed, take a new screenshot")
        if not same_front(foreground, active()):
            raise TargetChanged("active window changed, take a new screenshot")
        wanted()

    if keys:
        return dev.chord(keys, target=(foreground or {}).get("id"), verify=verify)
    if cmd == "insert" and not managed:
        # It asks once it knows the keys to press, and again while it types.
        return dev.insert(args["text"], submit=args.get("submit", False), foreground=foreground,
                          validate=lambda **typing: check_field(**typing) if typing else verify(),
                          deadline=insert_deadline, over=over)
    verify()
    if cmd == "insert":
        options = {"role": field.role} if direct and field else {}
        if loose:
            options["renamed"] = True
        return dev.insert(args["text"], submit=args.get("submit", False), foreground=foreground,
                          validate=check_field if field else None, deadline=insert_deadline, over=over,
                          **options)
    dev.move(x, y)
    try:
        # The press can arrive even when its acknowledgement does not, so its release is
        # registered first.
        wanted()
        with contextlib.ExitStack() as up:
            if cmd == "drag":
                up.callback(dev.button, "left", False)
                dev.button("left", True)
                try:
                    for i in range(1, 13):
                        dev.move(x + (tx-x)*i//12, y + (ty-y)*i//12)
                        time.sleep(.02)  # A toolkit starts a drag, and finds its target, from motion over time.
                        wanted()
                except Exception:
                    dev.back(x, y)  # What it holds is not dropped on the way, wherever a person has moved it.
                    raise
            elif cmd == "scroll":
                dx, dy = {"left": (-1, 0), "right": (1, 0),
                          "up": (0, -1), "down": (0, 1)}[args["direction"]]
                n = args.get("ticks", 3)
                dev.scroll(dx*n, dy*n)
            elif cmd == "click":
                button = args.get("button", "left")
                for i in range(2 if args.get("double") else 1):
                    if i:
                        wanted()
                    with contextlib.ExitStack() as press:
                        press.callback(dev.button, button, False)
                        dev.button(button, True)
                        time.sleep(.04)
    except Exception:
        raise RuntimeError(f"{cmd} may be partly sent, inspect the screen before trying again") from None
    return x, y


def applications():
    if allowed or readonly:
        return {}
    from gi.repository import Gio
    if policy.get("launch_installed"):
        return {entry.get_id(): entry for entry in Gio.AppInfo.get_all()
                if entry.should_show() and entry.get_id() and entry.get_id().endswith(".desktop")}
    entries = {}
    for app in policy.get("launch", []):
        if re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._-]*\.desktop", app):
            entry = Gio.DesktopAppInfo.new(app)
            if entry:
                entries[app] = entry
    return entries


def default_handler(scheme):
    from gi.repository import Gio
    entry = Gio.AppInfo.get_default_for_uri_scheme(scheme)
    return entry.get_id() if entry else None


def launch(app):
    entry = applications().get(app)
    if not entry:
        raise ValueError("not in apps, which lists what the startup policy permits"
                         + (", but one that is open can be clicked" if images else ""))
    wanted()
    if not entry.launch([], None):
        raise RuntimeError("desktop application unavailable")


def shown(info):
    """An observation the caller reads. A dialog in it need not end the next wait."""
    global dialog_told
    dialog_told = info.get("dialog", False)
    if managed and not allowed:
        info.pop("window", None)  # AT-SPI's own, which no command takes here.
    return done(info)


def done(facts):
    return dict(reason="done", facts=facts)


def reset():
    global frame, observed_focus, last_view
    observed_focus = None
    last_view = None
    frame = None
    seen.clear()
    windows.clear()


def window_manager():
    if managed and not allowed:
        return display()
    return accessibility()


def listed(manager):
    return {r["id"]: r for r in manager.windows() if not allowed or r["app"] in allowed}


def state():
    global observed_focus
    observed_focus = None
    windows.clear()
    manager = window_manager()
    rows = listed(manager)
    if readonly:
        for row in rows.values():
            row["closeable"] = False
    # Panels and the desktop take no commands. They are listed only when they have the focus.
    info = {"windows": [row for row in rows.values()
                        if row.get("active") or row.get("kind") not in ("dock", "desktop")]}
    if managed and not allowed:
        if direct:
            info["workspace"] = manager.workspace()
        current = manager.active()
        marked = [r["id"] for r in rows.values() if r.get("active")]
        row = rows.get(current["id"])
        # X11 and Sway report focus in their listings. Hyprland supplies
        # identity separately, so compare it even without an active flag.
        if ((marked and marked != [current["id"]]) or
                (current["id"] and (not row or not row.get("active", True)
                                    or not targets["same_window"](row, current)
                                    or row["title"] != current["title"]))):
            return {"settling": True}
        info["focused"] = current["id"] or None
        if current["id"] in rows:
            observed_focus = current
    else:
        focused = [r["id"] for r in rows.values() if r.get("active")]
        info["focused"] = focused[0] if len(focused) == 1 else None
    windows.update(rows)
    return info


def close_windows(requested):
    if not managed or allowed:
        raise ValueError("native close unavailable in this session")
    facts = targets["close_windows"](display(), windows, requested, over)
    reset()
    incomplete = bool(facts["pending"] or facts["skipped"])
    response = action_result(facts, incomplete)
    if not incomplete:
        return response
    detail = "Close unconfirmed or target changed. Check pending and skipped IDs before continuing."
    response.update(reason="bound", detail=detail)
    try:
        info = observe()
        if info.get("dialog"):
            facts.update(info)
            response["detail"] = "A dialog needs attention. No response was selected."
    except Exception:
        facts["controls_unavailable"] = True
    return response


def action_result(facts, capture):
    global observed_focus
    # Once a request has been delivered, an observation failure must never
    # suggest replaying it.
    try:
        current = state()
    except Exception:
        current = {"windows_unavailable": True}
    response = done(facts)
    if images and capture:
        try:
            try:
                shot = snapshot({})
            except ValueError:
                # A window opened or took focus during the capture.
                time.sleep(.15)
                current = state()
                shot = snapshot({})
            # Focus can move between listing windows and capturing the screen.
            # Keep the new frame but discard IDs belonging to the old view.
            if managed and "focused" in current and observed_focus != (
                    frame.foreground if frame.foreground["id"] else None):
                observed_focus = None
                windows.clear()
                current = {"settling": True}
            facts.update(shot["facts"])
            response["image"] = shot["image"]
        except Exception:
            facts["capture_failed"] = True
    facts.update(current)
    return response


def navigate(args):
    entries = applications()
    request = targets["navigate"](entries, args, default_handler, wanted, files)
    reset()
    facts = dict(request, sent="navigate", navigation="submitted")
    # Submission is irreversible. A slow browser or an unavailable accessibility
    # tree must never lead to a second launch or an automatic URL retry.
    observed = None
    if managed and images:
        try:
            observed = targets["watch_browser"](entries[request["app"]], request, active,
                                                lambda: accessibility().browser())
        except Exception:
            facts["observation_failed"] = True
    response = action_result(facts, managed)
    if not (managed and images):
        return response
    facts = response["facts"]
    facts["navigation"] = "pending"
    response.update(reason="bound", detail="URL sent once. Requested browser focus unconfirmed.")
    if not observed:
        return response
    window, url, dialog = observed
    if facts.get("focused") != window["id"] or not frame or frame.foreground != window:
        return response
    facts.update(navigation="browser_focused", window=window["id"], title=window["title"])
    if url:
        facts["observed_url"] = url
    if dialog:
        facts["dialog"] = True
    if targets["same_url"](request["requested"], url):
        facts["navigation"] = "url_matched"
        response.update(reason="done", detail="Requested URL observed in the focused browser.")
    else:
        response["detail"] = "Requested browser focused. URL unconfirmed."
    if dialog:
        response["detail"] += " An alert or dialog is present."
    return response


def after_action(cmd, point=None, before=None):
    reset()
    report = {"sent": cmd}
    # Delivery already succeeded. A failed observation must not prompt the
    # caller to replay the action, particularly when it included Return.
    if managed and images and cmd in ("click", "scroll", "page", "focus", "launch", "key"):
        try:
            if not targets["settle"](cmd, active, pixels, point, before):
                report["settling"] = True
        except Exception:
            report["settling"] = True
    else:
        # A dialog can stay on screen for a moment after its button is pressed.
        time.sleep(.3 if cmd == "activate" else .085)
    if cmd in ("activate", "type"):
        try:
            return shown(dict(observe(browser_view), **report))
        except Exception:
            report["controls"] = "unavailable; use look or screenshot"
    result = action_result(report, cmd in RAW_ACTIONS or managed and cmd in ("focus", "launch"))
    if cmd == "page" and managed and frame and not report.get("settling"):
        try:
            info = accessibility().browser(read_text=True)
            if info.get("document_text") and active() == frame.foreground:
                result["facts"]["document_text"] = info["document_text"]
        except Exception:
            pass  # The new frame is still useful outside accessible browsers.
    return result


def explain(e):
    """What an operator can act on. Text from an application never gets here."""
    if isinstance(e, ImportError):
        return f"missing Python module {e.name}" if e.name else str(e)
    if isinstance(e, FileNotFoundError):
        return f"missing program {e.filename}"
    return str(e) if isinstance(e, RuntimeError) else type(e).__name__


def handle(cmd, args):
    global frame
    if cmd == "status":
        info = dict(backend=backend, read_only=readonly, restricted=bool(allowed))
        if images:
            try:
                info.update(display().status())
            except (OSError, ImportError, RuntimeError) as e:
                info.update(capture=False, input=False, display_error=explain(e))
        else:
            info.update(capture=False, input=False)
        if readonly:
            info["input"] = False
        try:
            info["accessible_windows"] = len(accessibility().windows())
            info["accessibility_enabled"] = accessibility().enabled()
        except (ImportError, RuntimeError) as e:
            info.update(accessible_windows=0, accessibility_error=explain(e))
        return done(info)
    if cmd == "apps":
        apps = sorted(applications().items())
        return done({"apps": [{"id": key, "name": app.get_name()[:100],
                               **({"web": True} if "x-scheme-handler/https" in
                                  (app.get_supported_types() or []) else {})}
                              for key, app in apps[:256]], "truncated": len(apps) > 256})
    if cmd in ("look", "browser_state"):
        try:
            return shown(observe(cmd == "browser_state"))
        except RuntimeError as e:
            if allowed or not local_capture:
                if images and isinstance(e, accessibility().Transition):
                    raise RuntimeError(unreadable()) from None
                raise
            if cmd == "browser_state":
                if not images:
                    raise
                why = ("Accessibility is off in this session, so browsers show no controls"
                       if accessibility().enabled() is False else "Browser controls unavailable")
                return screen_result("bound", why + ". Use this screen.")
            if private and images:
                response = snapshot({})
                response["facts"].update(state(), controls="unavailable, inspect this screenshot")
                return response
            return done(dict(state(), controls="unavailable, use screenshot"))
    if cmd == "wait":
        return wait_for(args)
    if cmd == "screenshot":
        if not images:
            raise ValueError("capture disabled by policy")
        return snapshot(args)
    if cmd == "state":
        info = state()
        if managed and not allowed:
            try:
                if accessibility().look().get("dialog"):
                    info["dialog"] = True
            except (ImportError, RuntimeError, ValueError, AttributeError):
                pass
        return done(info)
    if readonly:
        raise ValueError("read-only session")
    if cmd == "close":
        return close_windows(args["windows"])
    if cmd == "navigate":
        return navigate(args)
    before = active() if managed and images and cmd == "launch" else None
    if cmd == "focus":
        manager = window_manager()
        rows = listed(manager)
        ident = args["window"]
        if ident not in rows or windows.get(ident) != rows[ident]:
            raise ValueError(("window IDs expired while the screen was idle" if lapsed else "stale window")
                             + ", check state" + ("" if managed else " or click it, as not every window is listed"))
        wanted()
        manager.focus(ident)
    elif cmd in ("activate", "type"):
        ident = args["element"]
        if ident not in seen:
            raise ValueError(("element IDs expired while the screen was idle" if lapsed else "stale element")
                             + ", look again")
        reader = accessibility()
        check_app(reader.active())
        if cmd == "activate":
            reader.activate(ident, wanted)
        else:
            reader.set_text(ident, args["text"], wanted)
    elif cmd == "launch":
        launch(args["app"])
    elif cmd in RAW_ACTIONS and images:
        # Include preflight and its nested compositor queries in the insert
        # budget. Leave room for a final observation before the 25 s bridge.
        deadline = time.monotonic() + 15
        observed_frame = frame
        notes = {}
        budget = display().budget if direct and cmd == "insert" else contextlib.nullcontext
        with budget(deadline + 5):
            try:
                with budget(deadline):
                    point = raw(cmd, args, deadline, notes)
            except TargetChanged as change:
                if not local_capture:
                    raise
                return screen_result("changed", "No input sent. " + str(change).split(",")[0]
                                     + ". Check the latest frame.", input_sent=False)
            except ValueError:
                # Refused before anything was sent, so the same frame serves a corrected request.
                frame = observed_frame
                raise
            response = after_action(cmd, point=point)
            response["facts"].update(notes)
            return response
    else:
        raise ValueError("action outside startup policy")
    return after_action(cmd, before=before)


try:
    for line in source:
        try:
            message = json.loads(line)
            lapsed = message["fresh"] and bool(frame or seen or windows)
            if message["fresh"]:
                reset()
            response = handle(message["cmd"], message["args"])
        except ValueError as e:
            response = dict(reason="refused", detail=str(e)[:300])
        except RuntimeError as e:
            reset()
            response = dict(reason="error", detail=str(e)[:300])
        except Exception as e:
            reset()
            response = dict(reason="error", detail="desktop backend failed: " + explain(e))
            if backend == "x11" and visual is not None:
                # The X server may have gone. The next request connects again.
                with contextlib.suppress(Exception):
                    visual.close()
                visual = None
        # Compositor JSON can contain unpaired surrogates in window titles.
        sink.write(json.dumps(response, ensure_ascii=False).encode("utf-8", "replace") + b"\n")
        sink.flush()
finally:
    if visual is not None:
        visual.close()
