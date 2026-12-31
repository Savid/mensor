"""The actual client/daemon and GTK fixture on a private display."""
import base64
import io
import fcntl
import json
import os
import re
import subprocess
import sys
import time

from PIL import Image

assert os.path.isfile("/.dockerenv") and os.environ["XDG_RUNTIME_DIR"] == "/tmp/xdg"
backend = sys.argv[1]
ROW = re.compile(r'^([^"|\[\s]\S*) (?:(\S+) )?("(?:[^"\\]|\\.)*") ?(.*)$')


def rows(reply):
    """The windows, applications or controls a reply lists."""
    found = (ROW.match(line) for line in reply["view"].splitlines())
    return [dict(id=m[1], name=json.loads(m[3]), state=m[4].split()) for m in found if m]


def run(cmd, code=0, session="main", policy=None, **values):
    args = ["./desktop-harness", "--dir", "/tmp/" + session, "--json"]
    if cmd == "stop":
        args.append("stop")
    else:
        args += ["--policy", json.dumps({"backend": backend, **(policy or {})}),
                 "request", json.dumps({"cmd": cmd, **values})]
    result = subprocess.run(args, capture_output=True, text=True, timeout=20)
    assert result.returncode == code, (cmd, result.returncode, result.stderr, result.stdout[:500])
    if cmd != "stop":
        return json.loads(result.stdout)


def frame():
    reply = run("screenshot", size=640)
    image = Image.open(io.BytesIO(base64.b64decode(reply["media"][0]["data"])))
    assert image.size == (640, 360)
    return reply["facts"]["frame"]


def accessibility_enabled():
    return subprocess.run(["gdbus", "call", "--session", "--dest", "org.a11y.Bus", "--object-path", "/org/a11y/bus",
                           "--method", "org.freedesktop.DBus.Properties.Get", "org.a11y.Status", "IsEnabled"],
                          capture_output=True, text=True, timeout=5).stdout


def check_wait_leaves_accessibility_on():
    # It goes off for the whole session when the last client listening for events leaves.
    subprocess.run(["gdbus", "call", "--session", "--dest", "org.a11y.Bus", "--object-path", "/org/a11y/bus",
                    "--method", "org.freedesktop.DBus.Properties.Set", "org.a11y.Status", "IsEnabled", "<true>"],
                   check=True, capture_output=True, timeout=5)
    run("wait", 2, text="not present", timeout=100)
    run("release")
    time.sleep(.5)
    assert "true" in accessibility_enabled()


def check_accessible_actions():
    deadline = time.monotonic() + 5
    while not rows(run("state")):
        assert time.monotonic() < deadline
        time.sleep(.05)
    assert run("status")["facts"]["input"]
    assert "locked" in run("look", 64, session="second")["stopped"]["detail"]
    button = find("Before")
    run("activate", element=button["id"])
    run("wait", text="Clicked")
    run("activate", 64, element=button["id"])
    run("wait", 2, text="not present", timeout=100)


def check_frame_lifetime_and_handoff():
    # Wait for the compositor to finish animating the GTK state transition.
    deadline = time.monotonic() + 5
    while True:
        current = frame()
        try:
            run("key", key="a", frame=current)
            break
        except AssertionError as error:
            if "screen changed" not in str(error) or time.monotonic() > deadline:
                raise
    run("wait", text="Typed")
    assert run("key", 2, key="a", frame=current)["facts"]["input_sent"] is False
    current = frame()
    run("click", 64, x=640, y=80, frame=current)
    run("click", x=320, y=180, frame=current)
    run("wait", text="Clicked")
    run("release")
    run("look", session="second")
    run("release", session="second")
    assert run("click", 2, x=320, y=180, frame=current)["facts"]["input_sent"] is False
    run("release")


def find(name):
    deadline = time.monotonic() + 5
    while True:
        try:
            return next(e for e in rows(run("look")) if e["name"] == name)
        except (AssertionError, StopIteration):
            assert time.monotonic() < deadline, name
            time.sleep(.05)


def check_blocking_dialog():
    # gtk_dialog_run holds up the connection that asked for the action. Opened
    # through that connection, the dialog would freeze at its first key.
    fixture = """
import gi
gi.require_version("Gtk", "3.0")
from gi.repository import Gtk
window = Gtk.Window(title="Three")
def ask(button):
    dialog = Gtk.MessageDialog(transient_for=window, modal=True, buttons=Gtk.ButtonsType.OK, text="Sure?")
    dialog.run()
    dialog.destroy()
    button.set_label("Answered")
button = Gtk.Button(label="Ask")
button.connect("clicked", ask)
window.add(button)
window.show_all()
window.present()
Gtk.main()
"""
    app = subprocess.Popen([sys.executable, "-I", "-c", fixture])
    try:
        run("activate", element=find("Ask")["id"])
        find("Sure?")
        # Whoever answers it may do so without this session.
        run("release")
        run("key", key="Return", frame=frame())
        find("Answered")
    finally:
        app.kill()
        app.wait()
        run("release")


def check_input_stops_once_its_caller_has_gone():
    fixture = """
import gi
gi.require_version("Gtk", "4.0")
from gi.repository import Gtk, GLib
Gtk.init()
def tell(*said):
    print(*said, flush=True)
window = Gtk.Window(title="Line")
line = Gtk.Entry()
line.connect("changed", lambda line: tell("text", line.get_text()))
line.connect("activate", lambda line: tell("submitted"))
area = Gtk.Box(vexpand=True)
drag = Gtk.GestureDrag()
drag.connect("drag-update", lambda drag, x, y: tell("dragged"))
drag.connect("drag-end", lambda drag, x, y: tell("dropped", round(abs(x) + abs(y))))
area.add_controller(drag)
box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
box.append(line)
box.append(area)
window.set_child(box)
window.fullscreen()
window.present()
GLib.MainLoop().run()
"""
    log = "/tmp/line.log"

    def told(start, since=0):
        with open(log) as file:
            return [line.rstrip("\n") for line in file.readlines()[since:] if line.startswith(start)]

    def leave_during(start, cmd, meanwhile=lambda: None, **values):
        """Ends the client of a command as soon as the application has seen some of it, and waits for the rest."""
        since = len(told(""))
        request = {"cmd": cmd, "frame": frame(), **values}
        client = subprocess.Popen(["./desktop-harness", "--dir", "/tmp/main", "--json", "request", json.dumps(request)],
                                  stdout=subprocess.DEVNULL)
        deadline = time.monotonic() + 10
        while not told(start, since):
            assert client.poll() is None and time.monotonic() < deadline, cmd
            time.sleep(.002)
        meanwhile()
        client.kill()
        client.wait()
        run("status")  # Its turn comes once the command has ended.
        time.sleep(.2)
        return since

    with open(log, "w") as output:
        app = subprocess.Popen([sys.executable, "-I", "-c", fixture], stdout=output)
    try:
        deadline = time.monotonic() + 5
        while not any(w["name"] == "Line" and "active" in w["state"] for w in rows(run("state"))):
            assert time.monotonic() < deadline
            time.sleep(.05)
        time.sleep(.3)
        since = leave_during("text", "insert", text="x" * 4000, submit=True)
        typed = told("text", since)[-1]
        assert 5 < len(typed) < 4000 and not told("submitted"), len(typed)
        # Nothing is still held down, and the session is the same.
        run("insert", text="Yz", submit=True, frame=frame())
        time.sleep(.2)
        assert told("text")[-1] == typed + "Yz" and len(told("submitted")) == 1
        since = leave_during("dragged", "drag", x=100, y=100, to_x=500, to_y=300)
        assert told("dropped", since) == ["dropped 0"], told("", since)
        if backend == "x11":
            # Someone who takes over holds a key and has moved the mouse by then.
            from Xlib import X, display
            from Xlib.ext import xtest
            person = display.Display()
            shift = person.keysym_to_keycode(0xffe1)

            def take_over():
                xtest.fake_input(person, X.KeyPress, shift)
                xtest.fake_input(person, X.MotionNotify, detail=True, x=200, y=70)
                person.sync()
            since = leave_during("dragged", "drag", take_over, x=100, y=100, to_x=500, to_y=300)
            xtest.fake_input(person, X.KeyRelease, shift)
            person.sync()  # Closing at once can lose the release, and the key stays down.
            person.close()
            assert told("dropped", since) == ["dropped 0"], told("", since)
    finally:
        app.kill()
        app.wait()
        run("release")


def check_restrictions():
    restricted = {"allow": ["unrelated"]}
    run("look", 64, session="restricted", policy=restricted)
    run("screenshot", 64, session="restricted", policy=restricted)
    run("release", session="restricted", policy=restricted)
    denied = run("key", 64, session="readonly", policy={"read_only": True}, frame="f123", key="a")
    assert "read-only" in denied["stopped"]["detail"]
    run("release", session="readonly", policy={"read_only": True})


def check_idle_expiry():
    # A quiet session must yield without receiving another request.
    short = {"screen_idle_ms": 300}
    saved = rows(run("look", session="brief", policy=short))[0]["id"]
    with open("/tmp/xdg/desktop.lock", "rb") as lock:
        deadline = time.monotonic() + 2
        while True:
            try:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                break
            except BlockingIOError:
                assert time.monotonic() < deadline, "lease did not expire"
                time.sleep(.02)
        run("look", 64, session="brief", policy=short)
    run("activate", 64, session="brief", policy=short, element=saved)


def check_launch_policy():
    restricted = {"allow": ["unrelated"]}
    run("launch", 64, app="org.gtk.Demo4.desktop")
    assert not rows(run("apps"))
    run("release")
    installed = {"launch_installed": True}
    apps = rows(run("apps", session="guest", policy=installed))
    assert any(entry["id"] == "org.gnome.TextEditor.desktop" for entry in apps)
    run("launch", 64, session="guest", policy=installed, app="../tmp/editor.desktop")
    run("release", session="guest", policy=installed)
    for name, lock in [("blocked", restricted), ("observer", {"read_only": True})]:
        policy = {**installed, **lock}
        assert not rows(run("apps", session=name, policy=policy))
        run("launch", 64, session=name, policy=policy, app="org.gnome.TextEditor.desktop")
        run("release", session=name, policy=policy)


def check_automatic_observations():
    auto = {"image_size": 640}
    def act(cmd, code=0, **values):
        return run(cmd, code, session="auto", policy=auto, **values)
    listing = act("state")
    assert rows(listing) and "focused" in listing["facts"]
    act("browser_state", 64)
    observed = act("screenshot")["facts"]
    assert observed["width"] == 640
    refreshed = act("move", frame=observed["frame"], x=20, y=20)
    assert refreshed["facts"]["sent"] == "move"
    assert refreshed["facts"]["frame"] != observed["frame"]
    assert refreshed["media"][0]["width"] == 640
    refreshed = act("move", 2, frame=observed["frame"], x=20, y=20)
    assert refreshed["facts"]["input_sent"] is False
    assert refreshed["stopped"]["reason"] == "changed"
    assert refreshed["media"][0]["width"] == 640
    act("move", frame=refreshed["facts"]["frame"], x=25, y=20)
    if backend == "x11":
        window = next(w for w in rows(act("state")) if w["name"] == "Isolated desktop")
        assert "closeable" in window["state"]
        closed = act("close", windows=[window["id"]])
        assert closed["facts"]["closed"] == [window["id"]]
        assert not closed.get("media")
    act("release")


try:
    check_accessible_actions()
    check_frame_lifetime_and_handoff()
    check_wait_leaves_accessibility_on()
    if backend == "x11":
        check_blocking_dialog()
    check_input_stops_once_its_caller_has_gone()
    check_restrictions()
    check_idle_expiry()
    check_launch_policy()
    check_automatic_observations()
    print("PASS", backend, "desktop-harness GTK, capture, input, access controls and lock")
finally:
    for name in ("main", "second", "restricted", "readonly", "brief", "guest", "observer", "blocked", "auto"):
        run("stop", session=name)
