"""Private adapter for the Rust daemon. Only load the embedded modules it sends at startup."""
import base64
import contextlib
import ctypes
import hashlib
import io
import itertools
import json
import os
import re
import secrets
import signal
import sys
import time
from typing import NamedTuple

# A daemon that crashes must not leave this process typing. The exit still releases held input.
signal.signal(signal.SIGTERM, lambda *_: sys.exit(1))
ctypes.CDLL(None).prctl(1, signal.SIGTERM)  # PR_SET_PDEATHSIG

# Never share the protocol socket with a desktop application or library diagnostics.
source = os.fdopen(os.dup(0), "rb")
sink = os.fdopen(os.dup(1), "wb")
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
direct = backend in ("hyprland", "sway")
managed = direct or backend == "x11"
local_capture = managed or private
target_checks = managed and policy.get("target_checks", False)
terminal_text = target_checks and images and policy.get("terminal_text", False)
last_view = None
observed_focus = None
observed_player = None
visual = None
tree = None
frame = None
# A counter prevents reuse within the worker. Random digits keep the next
# reference unpredictable and distinguish workers after a restart.
frame_ids = itertools.count(1)
seen = set()
windows = {}
lapsed = False
browser_view = False
auto = policy.get("auto_observe", False)
RAW_ACTIONS = {"move", "click", "drag", "scroll", "page", "key", "insert"}


def load(name):
    module = {"__name__": name}
    exec(compile(config[name], name + ".py", "exec"), module)
    return module


targets = load("targets")


def display():
    global visual
    if visual is None:
        if direct:
            visual = load("wlroots")[backend.title()]()
        elif backend == "x11":
            visual = load("x11")["X11"](read_only=readonly)
        else:
            visual = load("wayland")["Wayland"](private=private, read_only=readonly)
    return visual


def accessibility():
    global tree
    if tree is None:
        foreground = display().active if direct or target_checks else None
        headless = private and os.environ.get("WAYLAND_DISPLAY") == "wayland-test"
        tree = load("accessibility")["Accessibility"](headless=headless, foreground=foreground)
    return tree


def check_app(info):
    if allowed and info["app"] not in allowed:
        raise ValueError("active application outside startup policy")


def signature(info):
    return (info["window"], info["title"], info.get("terminal_text"),
            tuple((e["id"], e.get("focused")) for e in info["elements"]))


def observe(browser=False, *, retry=True, automatic=False):
    global browser_view, last_view, observed_focus, observed_player
    browser_view = browser
    observed_player = None
    seen.clear()
    reader = accessibility()
    try:
        if allowed:
            check_app(reader.active())
        before = active() if browser and target_checks and images else None
        info = reader.browser(read_text=images) if browser else reader.look(terminal_text=terminal_text)
        if before and before.get("id") and active() == before:
            observed_focus = before
            info["focused"] = before["id"]
            # Only browser_state establishes a player. A link activation
            # can automatically refresh an entirely different document.
            if not automatic and info.get("playback"):
                observed_player = (before, info.get("url"), info["playback"]["player"])
    except reader.Transition:
        if not retry:
            raise
        time.sleep(.06)
        return observe(browser, retry=False, automatic=automatic)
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
    reader = accessibility()  # Select the AT-SPI version before importing.
    from gi.repository import Atspi, GLib
    timeout = min(args.get("timeout", 3000), policy.get("wait_limit_ms", 15000))
    end = time.monotonic() + timeout / 1000
    visual_wait = auto and images and local_capture
    text = args.get("text")
    baseline = last_view
    # An app can open a new window between the last action and this call,
    # before it registers any accessible controls.
    previous = None
    if visual_wait:
        previous = frame.foreground if frame else observed_focus
    loop = GLib.MainLoop()
    listener = Atspi.EventListener.new(lambda *_: loop.quit(), None)
    events = ("object:children-changed", "object:property-change:accessible-name",
              "object:state-changed", "window")
    if terminal_text:
        events += ("object:text-changed",)
    registered = []
    try:
        for event in events:
            if listener.register(event):
                registered.append(event)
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
                if text and any(text in s for s in [info["title"], *(e["name"] for e in info["elements"])]):
                    return done(info)
                if info.get("dialog") and visual_wait:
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
            # A compositor change need not emit an AT-SPI event. Probe
            # occasionally even if a provider silently changes the title.
            delay = min(remaining, .1 if visual_wait or info is None else .5)
            timer = GLib.timeout_source_new(max(1, int(1000 * delay)))
            timer.set_callback(lambda *_: loop.quit())
            timer.attach(None)
            loop.run()
            timer.destroy()
    finally:
        for event in registered:
            listener.deregister(event)


def active():
    try:
        if managed:
            return display().active()
        return accessibility().active()
    except (RuntimeError, ValueError, ImportError):
        return None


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
    digest: object
    field: InputTarget | None


def input_target(foreground, *, continuing=False):
    if not foreground:
        return None
    try:
        if private:
            field = accessibility().focused_input(window=foreground["window"], continuing=continuing)
        elif target_checks and foreground.get("pid"):
            field = accessibility().focused_input(foreground["pid"])
        else:
            return None
        if field:
            role, identity = field
            bounds = (display().client_bounds(foreground)
                      if role == "terminal" and backend == "x11" else None)
            return InputTarget(role, identity, bounds)
    except (ImportError, RuntimeError, AttributeError, ValueError):
        pass
    return None


def snapshot(args):
    global frame, last_view
    frame = None
    before = active() if target_checks or private else None
    field = input_target(before)
    im = pixels()
    native = im.size
    digest = (im.copy() if target_checks or (local_capture and policy.get("allow_motion"))
              else hashlib.sha256(im.tobytes()).digest())
    foreground = active()
    if managed and foreground is None:
        raise RuntimeError("cannot verify active compositor window")
    if target_checks and foreground != before:
        raise ValueError("window changed during screenshot, take another")
    if private:
        # A loading app may still be changing focus. Preserve the screenshot,
        # but never authorize a line from an ambiguous observation.
        if field and (before != foreground or field != input_target(foreground)):
            field = None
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
    frame = Frame(token, im.size, native, foreground, digest, field)
    facts = dict(frame=token, width=im.width, height=im.height,
                 native_width=native[0], native_height=native[1])
    if field and field.role == "terminal":
        facts["input_role"] = "terminal"
        if terminal_text:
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


def chord(name):
    *prefix, key = name.split("+")
    mods = [MODIFIERS.get(s.lower()) for s in prefix]
    key = KEYS.get(key.lower(), key)
    if None in mods or len(set(mods)) != len(mods) or not re.fullmatch("[A-Za-z0-9_]+", key):
        raise ValueError(f"unknown key {name!r}, use names such as Return, Page_Down, F5, minus or ctrl+shift+s")
    if len(key) == 1 and key.isupper():
        # Ctrl+A means the A key. A letter alone means the capital.
        key = key.lower()
        mods = mods or ["Shift_L"]
    return mods + [key]


def unchanged(now, expected, points, field):
    if isinstance(expected, bytes):
        return hashlib.sha256(now.tobytes()).digest() == expected
    from PIL import ImageChops
    terminal = not points and field and field.role == "terminal"
    if terminal and field.bounds:
        now, expected = now.crop(field.bounds), expected.crop(field.bounds)
    delta = ImageChops.difference(now, expected)
    if not policy.get("allow_motion"):
        return delta.getbbox() is None
    if not points:
        # A short prompt can appear below the global motion limit. An
        # unidentified field could also be a terminal. Tolerate a caret only.
        box = delta.getbbox()
        return box is None or (box[2] - box[0] <= 16 and box[3] - box[1] <= 32)
    for x, y in points:
        if delta.crop((x-12, y-12, x+13, y+13)).getbbox():
            return False
    red, green, blue = delta.split()
    changed = ImageChops.lighter(red, ImageChops.lighter(green, blue))
    return sum(changed.histogram()[1:]) <= now.width * now.height // 200


class TargetChanged(ValueError):
    """Detected before sending input. No action should be replayed."""


def send_chord(keys, foreground):
    if backend == "x11":
        return display().chord(keys, target=foreground["id"])
    return display().chord(keys)


def raw(cmd, args, insert_deadline):
    global frame
    if frame is None or args.get("frame") != frame.token:
        raise TargetChanged(("frame expired while the screen was idle" if lapsed else
                             "frame already used or replaced") + ", take a screenshot")
    _, (w, h), (nw, nh), foreground, digest, field = frame

    def point(prefix=""):
        x, y = args[prefix + "x"], args[prefix + "y"]
        if not (0 <= x < w and 0 <= y < h):
            raise ValueError("point outside screenshot")
        return ((2*x + 1) * nw // (2*w), (2*y + 1) * nh // (2*h))

    points = []
    if cmd == "page":
        if field or not foreground or not (foreground.get("id") or foreground.get("window")):
            raise ValueError("page requires a focused view outside a text field or terminal")
        keys = ["Page_Down" if args["direction"] == "down" else "Page_Up"]
    elif cmd == "key":
        keys = chord(args["key"])
    elif cmd == "insert":
        if not local_capture:
            raise ValueError("insert unavailable on portal Wayland")
        if private and not field:
            raise ValueError("focus a terminal or editable field, then take a fresh screenshot")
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

    def check_field(error=ValueError, *, continuing=False):
        if input_target(foreground, continuing=continuing) != field:
            raise error("input focus changed, check the field before continuing")

    # Chords can act on the whole document even with an editable field
    # focused. Terminals keep the same widget across shell prompts.
    if private or points or not field or field.role == "terminal" or (cmd == "key" and len(keys) > 1):
        now = pixels()
        if target_checks and points:
            if not targets["same_region"](digest, now, points):
                raise TargetChanged("pointer target changed, take a new screenshot")
        elif now.size != (nw, nh) or not unchanged(now, digest, points, field):
            raise TargetChanged("screen changed, take a new screenshot")
    if (target_checks or private) and not points:
        check_field(TargetChanged)
    if active() != foreground:
        raise TargetChanged("active window changed, take a new screenshot")
    if cmd == "insert":
        options = {"role": field.role} if direct and field else {}
        return dev.insert(args["text"], submit=args.get("submit", False), foreground=foreground,
                          validate=check_field if field else None, deadline=insert_deadline, **options)
    if cmd in ("key", "page"):
        return send_chord(keys, foreground)
    dev.move(x, y)
    try:
        # The press can arrive even when its acknowledgement does not, so its release is
        # registered first.
        with contextlib.ExitStack() as up:
            if cmd == "drag":
                up.callback(dev.button, "left", False)
                dev.button("left", True)
                for i in range(1, 13):
                    dev.move(x + (tx-x)*i//12, y + (ty-y)*i//12)
            elif cmd == "scroll":
                dx, dy = {"left": (-1, 0), "right": (1, 0),
                          "up": (0, -1), "down": (0, 1)}[args["direction"]]
                n = args.get("ticks", 3)
                dev.scroll(dx*n, dy*n)
            elif cmd == "click":
                button = args.get("button", "left")
                for _ in range(2 if args.get("double") else 1):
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
        raise ValueError("application launch outside startup policy")
    if not entry.launch([], None):
        raise RuntimeError("desktop application unavailable")


def done(facts):
    return dict(reason="done", facts=facts)


def reset():
    global frame, observed_focus, last_view, observed_player
    observed_focus = None
    observed_player = None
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
    info = {"windows": list(rows.values())}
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
    facts = targets["close_windows"](display(), windows, requested)
    reset()
    incomplete = bool(facts["pending"] or facts["skipped"])
    response = action_result(facts, auto and incomplete)
    if not incomplete:
        return response
    detail = "Close unconfirmed or target changed. Check pending and skipped IDs before continuing."
    response.update(reason="bound", detail=detail)
    if auto:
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
            if target_checks and "focused" in current and observed_focus != (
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
    request = targets["navigate"](entries, args, default_handler)
    reset()
    facts = dict(request, sent="navigate", navigation="submitted")
    if not auto:
        return done(facts)
    # Submission is irreversible. A slow browser or an unavailable accessibility
    # tree must never lead to a second launch or an automatic URL retry.
    observed = None
    if target_checks and images:
        try:
            observed = targets["watch_browser"](entries[request["app"]], request, active,
                                                lambda: accessibility().browser())
        except Exception:
            facts["observation_failed"] = True
    response = action_result(facts, managed)
    if not (target_checks and images):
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


def media(args):
    global observed_player
    if not (target_checks and images):
        raise ValueError("media requires target checks and unrestricted images")
    if observed_player is None:
        raise ValueError("media requires a player observed by browser_state")
    before = active()
    if (not observed_focus or args["window"] != observed_focus["id"]
            or before != observed_focus):
        raise ValueError("focus changed, check state")
    reader = accessibility()
    try:
        view = reader.browser()
    except RuntimeError:
        view = {}
    control = view.get("playback")
    if not control:
        observed_player = None
        detail = "No single accessible player. No input sent."
        if auto:
            return screen_result("bound", detail)
        raise ValueError(detail)
    if observed_player != (before, view.get("url"), control["player"]):
        observed_player = None
        raise ValueError("browser document or player changed")
    action = args["action"]
    if active() != before:
        raise ValueError("focus changed, check state")
    if control["action"] != action:
        return done(dict(available_action=control["action"], input_sent=False,
                         detail="Opposite control already visible. Nothing pressed."))
    reader.activate(control["element"], playback=control)
    reset()
    facts = dict(sent="media", action=action)
    # Only read back the control. Retrying a toggle can undo the request.
    try:
        deadline = time.monotonic() + .65
        while time.monotonic() < deadline and targets["same_window"](before, active()):
            time.sleep(.06)
            current = reader.browser()
            next_control = current.get("playback")
            if (next_control and next_control["player"] == control["player"]
                    and current.get("url") == view.get("url") and next_control["action"] != action
                    and targets["same_window"](before, active())):
                facts["available_action"] = next_control["action"]
                observed_player = (before, current.get("url"), next_control["player"])
                return action_result(facts, False)
    except Exception:
        facts["controls_unavailable"] = True
    result = action_result(facts, auto)
    result.update(reason="bound", detail="Control pressed once. Playback change unconfirmed.")
    return result


def after_action(cmd, point=None, before=None):
    reset()
    report = {"sent": cmd}
    if not auto:
        return done(report)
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
            return done(dict(observe(browser_view, automatic=True), **report))
        except Exception:
            report["controls"] = "unavailable; use look or screenshot"
    result = action_result(report, cmd in RAW_ACTIONS or managed and cmd in ("focus", "launch"))
    if cmd == "page" and target_checks and frame and not report.get("settling"):
        try:
            info = accessibility().browser(read_text=True)
            if info.get("document_text") and active() == frame.foreground:
                result["facts"]["document_text"] = info["document_text"]
        except Exception:
            pass  # The new frame is still useful outside accessible browsers.
    return result


def handle(cmd, args):
    global frame
    if cmd == "status":
        info = dict(backend=backend, read_only=readonly, restricted=bool(allowed),
                    terminal_text=terminal_text)
        if images:
            try:
                info.update(display().status())
            except (ImportError, RuntimeError):
                info["capture"] = info["input"] = False
        else:
            info.update(capture=False, input=False)
        if readonly:
            info["input"] = False
        try:
            accessibility().windows()
            info["accessibility"] = True
        except (ImportError, RuntimeError):
            info["accessibility"] = False
        return done(info)
    if cmd == "apps":
        apps = sorted(applications().items())
        return done({"apps": [{"id": key, "name": app.get_name()[:100],
                               **({"web": True} if "x-scheme-handler/https" in
                                  (app.get_supported_types() or []) else {})}
                              for key, app in apps[:256]], "truncated": len(apps) > 256})
    if cmd in ("look", "browser_state"):
        try:
            return done(observe(cmd == "browser_state"))
        except RuntimeError:
            if not auto or allowed or not local_capture:
                raise
            if cmd == "browser_state":
                if not images:
                    raise
                return screen_result("bound", "Browser controls unavailable. Inspect the visible screen.")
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
    if cmd in ("windows", "state"):
        info = state()
        if cmd == "state" and target_checks and not allowed:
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
    if cmd == "media":
        return media(args)
    if cmd == "navigate":
        return navigate(args)
    before = active() if auto and managed and images and cmd == "launch" else None
    if cmd == "focus":
        manager = window_manager()
        rows = listed(manager)
        ident = args["window"]
        if ident not in rows or windows.get(ident) != rows[ident]:
            raise ValueError(("window IDs expired while the screen was idle" if lapsed else "stale window")
                             + ", check state")
        manager.focus(ident)
    elif cmd in ("activate", "type"):
        ident = args["element"]
        if ident not in seen:
            raise ValueError(("element IDs expired while the screen was idle" if lapsed else "stale element")
                             + ", look again")
        reader = accessibility()
        check_app(reader.active())
        if cmd == "activate":
            reader.activate(ident)
        else:
            reader.set_text(ident, args["text"])
    elif cmd == "launch":
        launch(args["app"])
    elif cmd in RAW_ACTIONS and images:
        # Include preflight and its nested compositor queries in the insert
        # budget. Leave room for a final observation before the 25 s bridge.
        deadline = time.monotonic() + 15
        observed_frame = frame
        budget = display().budget if direct and cmd == "insert" else contextlib.nullcontext
        with budget(deadline + 5):
            try:
                with budget(deadline):
                    point = raw(cmd, args, deadline)
            except TargetChanged as change:
                if not auto or not local_capture:
                    raise
                return screen_result("changed", "No input sent. " + str(change).split(",")[0]
                                     + ". Check the latest frame.", input_sent=False)
            except ValueError:
                # Refused before anything was sent, so the same frame serves a corrected request.
                frame = observed_frame
                raise
            return after_action(cmd, point=point)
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
            response = dict(reason="error", detail="desktop backend failed (" + type(e).__name__ + ")")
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
