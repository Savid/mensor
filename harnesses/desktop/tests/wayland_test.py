"""Exercise the portal protocol inside the headless Mutter test container."""

import io
import json
import os
import runpy
import socket
import subprocess
import sys
import tempfile
import time
import unittest
from collections import namedtuple
from pathlib import Path
from unittest.mock import Mock, patch

import gi

gi.require_version("Gdk", "4.0")
from gi.repository import Gdk, Gio, GLib
from PIL import Image

if (not Path("/.dockerenv").exists() or os.getenv("WAYLAND_DISPLAY") != "wayland-test"
        or os.getenv("XDG_RUNTIME_DIR") != "/tmp/xdg"):
    raise RuntimeError("run inside the isolated desktop test container")

LINUX = Path(__file__).resolve().parents[1] / "linux"
MODULE = runpy.run_path(str(LINUX / "wayland.py"))
Wayland = MODULE["Wayland"]
Video = runpy.run_path(str(LINUX / "video.py"))["Video"]
START = b"\0\0\0\1\x67"  # What H.264 begins with: its settings.
PORTAL = "org.freedesktop.portal."
DESKTOP = "/org/freedesktop/portal/desktop"
SESSION = DESKTOP + "/session/test"
V = GLib.Variant


def serve(scenario):
    # Use a real stream, with a simulated portal reporting a 2x display.
    compositor = Wayland(private=True, read_only=True)
    compositor.capture()
    node = compositor.session.node
    bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
    events = []
    loop = GLib.MainLoop()

    def dispatch(bus, sender, path, interface, method, args, reply):
        events.append([method, *args.unpack()[2:]])
        if method == "OpenPipeWireRemote":
            with socket.socket(socket.AF_UNIX) as sock:
                sock.connect("/tmp/xdg/pipewire-0")
                fds = Gio.UnixFDList.new()
                fd = fds.append(sock.fileno())
                reply.return_value_with_unix_fd_list(V("(h)", (fd,)), fds)
        elif method == "Close":
            reply.return_value(None)
            loop.quit()
        elif method == "Delete":  # The person stopped it, so this is the last to come.
            events[-1] = [method, *args.unpack()]
            reply.return_value(None)
            loop.quit()
        elif method.startswith("Notify"):
            reply.return_value(None)
            if scenario in ("stop", "lock", "watched"):  # As the button in the top bar does, and a locked screen.
                bus.emit_signal(sender, SESSION, PORTAL + "Session", "Closed", None)
            if scenario in ("lock", "watched"):  # The stream itself goes on for so long.
                GLib.timeout_add(300 if scenario == "lock" else 2500, loop.quit)
        else:
            options = args.unpack()[-1]
            if "persist_mode" in options:
                events[-1] += [options["persist_mode"], options.get("restore_token")]
            result = {}
            if method == "CreateSession":
                result["session_handle"] = V("s", SESSION)
            elif method == "Start":
                result["devices"] = V("u", 3)
                result["restore_token"] = V("s", "next")
                result["streams"] = V("a(ua{sv})", [(node, {"size": V("(ii)", (640, 360))})])
            token = options["handle_token"]
            request = DESKTOP + "/request/test/" + token
            reply.return_value(V("(o)", (request,)))
            code = 1 if method == "Start" and scenario == "cancel" else 0
            bus.emit_signal(sender, request, PORTAL + "Request", "Response",
                            V("(ua{sv})", (code, result)))

    def expose(interface, path, methods, prop=None, prefix=PORTAL):
        body = ""
        for name, (inputs, output) in methods.items():
            params = "".join(f'<arg type="{arg}" direction="in"/>' for arg in inputs.split())
            if output:
                params += f'<arg type="{output}" direction="out"/>'
            body += f'<method name="{name}">{params}</method>'
        if prop:
            body += f'<property name="{prop}" type="u" access="read"/>'
        xml = f'<node><interface name="{prefix + interface}">{body}</interface></node>'
        info = Gio.DBusNodeInfo.new_for_xml(xml).interfaces[0]
        bus.register_object(path, info, dispatch, lambda *unused: V("u", 3))

    expose("RemoteDesktop", DESKTOP, {
        "CreateSession": ("a{sv}", "o"),
        "Start": ("o s a{sv}", "o"),
        "SelectDevices": ("o a{sv}", "o"),
        "NotifyKeyboardKeysym": ("o a{sv} i u", ""),
        "NotifyPointerMotionAbsolute": ("o a{sv} u d d", ""),
        "NotifyPointerMotion": ("o a{sv} d d", ""),
        "NotifyPointerButton": ("o a{sv} i u", ""),
        "NotifyPointerAxisDiscrete": ("o a{sv} u i", ""),
    }, "AvailableDeviceTypes")
    expose("ScreenCast", DESKTOP, {
        "CreateSession": ("a{sv}", "o"),
        "Start": ("o s a{sv}", "o"),
        "SelectSources": ("o a{sv}", "o"),
        "OpenPipeWireRemote": ("o a{sv}", "h"),
    }, "AvailableSourceTypes")
    expose("Session", SESSION, {"Close": ("", "")})
    store = "org.freedesktop.impl.portal."
    expose("PermissionStore", "/org/freedesktop/impl/portal/PermissionStore", {"Delete": ("s s", "")}, prefix=store)
    for name in (store + "PermissionStore", PORTAL + "Desktop"):
        Gio.bus_own_name_on_connection(bus, name, Gio.BusNameOwnerFlags.NONE, None, None)
    loop.run()
    bus.flush_sync(None)
    compositor.close()
    print(json.dumps([node, events]))


def paint(what):
    """Fills the screen: with noise all the time, or with another shade for each line read, told once it shows."""
    gi.require_version("Gtk", "4.0")
    from gi.repository import Gtk
    Gtk.init()
    picture = Gtk.Picture(content_fit=Gtk.ContentFit.FILL)
    window = Gtk.Window(child=picture, fullscreened=True)
    shade = 0

    def show(data, width, height):
        picture.set_paintable(Gdk.MemoryTexture.new(width, height, Gdk.MemoryFormat.R8G8B8,
                                                     GLib.Bytes(data), width * 3))

    def told(clock):
        timings = clock.get_timings(told.frame) if told.frame else None
        if timings and timings.get_complete():
            told.frame = 0
            print(shade, flush=True)
        return True
    told.frame = 0

    def next_shade(*unused):
        nonlocal shade
        if not sys.stdin.readline():
            return False
        shade = (shade + 90) % 255
        show(bytes([shade] * 3), 1, 1)
        window.queue_draw()
        clock = window.get_frame_clock()
        told.frame = clock.get_frame_counter() + 1
        clock.request_phase(Gdk.FrameClockPhase.PAINT)
        return True

    window.present()
    if what == "noise":
        window.add_tick_callback(lambda *unused: show(os.urandom(1280 * 720 * 3), 1280, 720) or True)
        GLib.timeout_add(500, lambda: print("shown", flush=True))
    else:
        show(b"\0\0\0", 1, 1)
        window.add_tick_callback(lambda widget, clock: told(clock))
        GLib.io_add_watch(0, GLib.PRIORITY_DEFAULT, GLib.IOCondition.IN | GLib.IOCondition.HUP, next_shade)
        GLib.timeout_add(500, lambda: print("shown", flush=True))
    GLib.MainLoop().run()


def watch(path):
    """Connects to the video, tells how it begins, and leaves the connection to another process."""
    sys.stdin.readline()
    viewer = socket.socket(socket.AF_UNIX)
    viewer.connect(path)
    print(viewer.recv(5).hex(), flush=True)
    subprocess.Popen(["sleep", "20"], pass_fds=[viewer.fileno()], stdout=subprocess.DEVNULL)
    sys.stdin.readline()


class WaylandTest(unittest.TestCase):
    def test_only_an_explicitly_marked_gnome_guest_accepts_private_capture(self):
        env = dict(XDG_SESSION_TYPE="wayland", XDG_CURRENT_DESKTOP="GNOME",
                   WAYLAND_DISPLAY="wayland-0", XDG_RUNTIME_DIR=f"/run/user/{os.getuid()}")
        with patch.dict(os.environ, env), patch.object(Path, "read_bytes", return_value=b"Standard PC") as dmi:
            with self.assertRaises(RuntimeError):
                Wayland(private=True)
            dmi.return_value = b"Mensor-GNOME-Lab\n"
            self.assertTrue(Wayland(private=True).private)
            self.assertFalse(Wayland().private)
            os.environ["XDG_SESSION_TYPE"] = "x11"
            with self.assertRaises(RuntimeError):
                Wayland(private=True)

    def video(self):
        """A video whose viewer is this process, and a function that connects to it."""
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        path = folder.name + "/video"
        video = Video(path, os.getpid())

        def watch():
            viewer = socket.socket(socket.AF_UNIX)
            self.addCleanup(viewer.close)
            viewer.settimeout(10)
            viewer.connect(path)
            return viewer
        return video, watch

    def ends(self, viewer):
        viewer.settimeout(4)
        while viewer.recv(65536):
            pass

    def paint(self, what):
        painter = subprocess.Popen([sys.executable, __file__, "paint", what], text=True, bufsize=1,
                                   stdin=subprocess.PIPE, stdout=subprocess.PIPE)
        self.addCleanup(painter.communicate)
        self.addCleanup(painter.kill)
        painter.stdout.readline()
        return painter

    def test_a_viewer_gets_video_while_the_monitor_is_shared_and_screenshots_go_on(self):
        video, watch = self.video()
        self.assertEqual(os.stat(video.path).st_mode & 0o777, 0o600)
        dev = Wayland(private=True, video=video)
        viewer = watch()
        time.sleep(.3)
        self.assertIsNone(video.pipeline)  # Nothing is shared before the first screenshot.
        dev.capture()
        self.assertEqual(viewer.recv(5), START)  # The settings come first.
        for _ in range(2):  # The screen stands still.
            asked = time.monotonic()
            self.assertTrue(dev.capture().startswith(b"\x89PNG"))
            self.assertLess(time.monotonic() - asked, 1)
        self.assertIsNotNone(video.pipeline)
        viewer.close()
        deadline = time.monotonic() + 3
        while video.pipeline and time.monotonic() < deadline:
            time.sleep(.02)
        self.assertIsNone(video.pipeline)
        dev.capture()
        viewer = watch()
        self.assertEqual(viewer.recv(5), START)
        dev.close()
        self.ends(viewer)

    def test_a_screenshot_beside_video_shows_what_was_painted_before_it(self):
        video, watch = self.video()
        dev = Wayland(private=True, video=video)
        self.addCleanup(dev.close)
        painter = self.paint("colours")
        viewer = watch()
        dev.capture()
        self.assertEqual(viewer.recv(5), START)
        for _ in range(12):
            painter.stdin.write("next\n")
            shade = int(painter.stdout.readline())
            with Image.open(io.BytesIO(dev.capture())) as image:
                self.assertAlmostEqual(image.convert("RGB").getpixel((640, 360))[0], shade, delta=2)
        self.assertIsNotNone(video.pipeline)

    def test_a_viewer_that_does_not_read_holds_up_nothing_and_the_rate_is_limited(self):
        video, watch = self.video()
        dev = Wayland(private=True, video=video)
        self.paint("noise")
        watch()
        dev.capture()
        deadline = time.monotonic() + 5
        while not video.pipeline or not video._sample():
            self.assertLess(time.monotonic(), deadline)
            time.sleep(.01)

        def shown():
            return video.pipeline.get_by_name("still").get_property("stats").get_value("rendered")
        before, since = shown(), time.monotonic()
        time.sleep(2)
        rate = (shown() - before) / (time.monotonic() - since)
        self.assertTrue(8 < rate < 18, rate)
        asked = time.monotonic()
        dev.capture()
        dev.close()
        while video.pipeline and time.monotonic() < asked + 5:
            time.sleep(.02)
        self.assertLess(time.monotonic() - asked, 2)

    def test_the_video_ends_with_the_sharing_and_never_repeats_an_old_picture(self):
        def stop(backend):
            backend.capture()
            self.assertEqual(viewer.recv(5), START)
            backend.button("left", True)  # The scenario's person stops the sharing.
            asked = time.monotonic()
            self.ends(viewer)
            self.assertLess(time.monotonic() - asked, 1)
            with self.assertRaisesRegex(RuntimeError, "no longer shared"):
                backend.capture()
        video, watch = self.video()
        viewer = watch()
        self.session(Wayland(video=video), stop, "watched")

        # A stream that ends under a session that goes on, as when the monitor's mode changes, and one that
        # just stops coming.
        for end in (lambda: dev.session.remote.Stop(), lambda: video.pipeline.set_state(video.gst.State.PAUSED)):
            video, watch = self.video()
            dev = Wayland(private=True, video=video)
            dev.capture()
            viewer = watch()
            self.assertEqual(viewer.recv(5), START)
            end()
            self.ends(viewer)
            dev.close()

    def test_a_screenshot_waits_only_so_long_for_the_video_and_keeps_the_sharing(self):
        video, _ = self.video()
        dev = Wayland(private=True, video=video)
        self.addCleanup(dev.close)
        dev.capture()
        asked = time.monotonic()
        with video.lock, patch.dict(Video.still.__globals__, BEGIN=-.9):
            with self.assertRaisesRegex(RuntimeError, "in time"):
                dev.capture()
        self.assertLess(time.monotonic() - asked, 1)
        self.assertIsNotNone(dev.session)
        dev.capture()

    def test_a_socket_in_use_and_a_file_that_is_none_are_left_alone(self):
        with tempfile.TemporaryDirectory() as folder:
            path = folder + "/video"
            Path(path).touch()
            with self.assertRaisesRegex(RuntimeError, "no socket"):
                Video(path, os.getpid())
            os.unlink(path)
            with socket.socket(socket.AF_UNIX) as killed:
                killed.bind(path)
            Video(path, os.getpid())
            with self.assertRaisesRegex(RuntimeError, "in use"):
                Video(path, os.getpid())
            with self.assertRaisesRegex(RuntimeError, "its socket"):
                Video(folder + "/none/video", os.getpid())

    def test_only_the_process_that_was_named_may_watch_and_the_video_ends_with_it(self):
        with tempfile.TemporaryDirectory() as folder:
            path = folder + "/video"
            with subprocess.Popen([sys.executable, __file__, "watch", path], text=True,
                                  stdin=subprocess.PIPE, stdout=subprocess.PIPE) as named:
                video = Video(path, named.pid)
                dev = Wayland(private=True, video=video)
                self.addCleanup(dev.close)
                dev.capture()
                with socket.socket(socket.AF_UNIX) as other:
                    other.settimeout(10)
                    other.connect(path)
                    self.assertEqual(other.recv(5), b"")
                named.stdin.write("\n")
                named.stdin.flush()
                self.assertEqual(named.stdout.readline().strip(), START.hex())
                self.assertIsNotNone(video.pipeline)
            # What it started has the connection still.
            deadline = time.monotonic() + 3
            while video.pipeline and time.monotonic() < deadline:
                time.sleep(.02)
            self.assertIsNone(video.pipeline)
            with socket.socket(socket.AF_UNIX) as late, self.assertRaises(ConnectionRefusedError):
                late.connect(path)

    def test_session_requires_explicit_capture(self):
        with self.assertRaises(RuntimeError):
            Wayland().button("left", True)

    def device(self, **options):
        """A backend, and the names of the keys it sends."""
        dev = Wayland(**{"private": True, **options})
        sent = []
        dev._send = lambda event, symbol, down: sent.append((Gdk.keyval_name(symbol), down))
        return dev, sent

    def test_unknown_chord_key_sends_no_modifier(self):
        dev, sent = self.device()
        with self.assertRaisesRegex(ValueError, "unknown key"):
            dev.chord(["Super_L", "UnknownKey"], Mock())
        self.assertEqual(sent, [])

    def test_chord_error_after_modifier_reports_uncertain_delivery_and_releases_it(self):
        dev = Wayland(private=True)
        dev._send = Mock(side_effect=[None, RuntimeError(), None, None])
        with self.assertRaisesRegex(RuntimeError, "partially sent"):
            dev.chord(["Control_L", "a"], Mock())
        first = dev._send.call_args_list[0].args
        dev._send.assert_called_with("KeyboardKeysym", first[1], False)

    def test_shift_is_a_key_of_its_own_which_the_compositor_releases_when_the_session_ends(self):
        dev, sent = self.device()
        dev.insert("aB!", foreground={"window": "w"}, validate=Mock(), submit=True)
        tap = lambda *keys: [(key, True) for key in keys] + [(key, False) for key in reversed(keys)]
        self.assertEqual(sent, tap("a") + tap("Shift_L", "b") + tap("Shift_L", "1") + tap("Return"))
        sent.clear()
        dev.chord(["Control_L", "plus"], Mock())
        self.assertEqual(sent, tap("Control_L", "Shift_L", "equal"))

    def test_insert_checks_after_every_batch_and_the_last_character(self):
        for text, submit, message in (("ok", True, "Return withheld"), ("ok", False, "partially sent"),
                                      ("a" * 33, True, "Return withheld")):
            dev, sent = self.device()
            verify = Mock(side_effect=[None, ValueError("focus changed")])
            with self.subTest(text=text, submit=submit), self.assertRaisesRegex(RuntimeError, message):
                dev.insert(text, foreground={"window": "w"}, validate=verify, submit=submit)
            self.assertEqual([key for key, down in sent if down], list(text[:32]))

    def test_only_the_last_check_of_a_line_is_for_return(self):
        dev, sent = self.device()
        verify = Mock()
        dev.insert("x" * 4000, foreground={"window": "w"}, validate=verify, submit=True)
        self.assertEqual(len(sent), 8002)
        self.assertEqual([call.kwargs for call in verify.call_args_list],
                         [{}, *[{"continuing": True, "submit": False}] * 124, {"continuing": True, "submit": True}])

    def test_insert_deadline_stops_between_pairs_before_return(self):
        dev, sent = self.device()
        with patch.object(time, "monotonic", return_value=0) as clock:
            dev._send = lambda event, symbol, down: (sent.append(down), setattr(clock, "return_value", 16))
            with self.assertRaisesRegex(RuntimeError, "partially sent, Return withheld"):
                dev.insert("x" * 4000, foreground={"window": "w"}, validate=Mock(),
                           submit=True, deadline=15)
        self.assertEqual(sent, [True, False])

    def test_insert_rejects_unsafe_input_before_typing(self):
        for options, text, validate in (
                (dict(private=False, read_only=True), "ok", Mock()), (dict(private=False), "ok", None),
                (dict(read_only=True), "ok", Mock()), ({}, "ok", None),
                ({}, "ok\n", Mock()), ({}, "ok\t", Mock()), ({}, "oké", Mock())):
            dev, sent = self.device(**options)
            with self.assertRaises(ValueError):
                dev.insert(text, foreground={"window": "w"}, validate=validate)
            self.assertEqual(sent, [])

    def keyboard(self, *layouts, sources=(None, False), caps=(b"0",)):
        # Each layout has the key and level of its characters. Key 65 is the space bar.
        Key = namedtuple("Key", "keycode group level value")
        rows = [Key(code, group, level, ord(char))
                for group, layout in enumerate(layouts) for char, (code, level) in layout.items()]
        rows.append(Key(65, 0, 0, ord(" ")))
        display = Mock()
        display.map_keycode.side_effect = lambda code: (
            True, [row for row in rows if row.keycode == code], [row.value for row in rows if row.keycode == code])
        display.map_keyval.side_effect = lambda value: (True, [row for row in rows if row.value == value])
        lights = Mock(side_effect=[light + b"\n" for light in caps] + [caps[-1]] * 9)
        return (patch.object(Gdk.Display, "open", return_value=display),
                patch.dict(MODULE["_strokes"].__globals__, _sources=lambda: sources),
                patch.object(Path, "glob", return_value=[Mock(read_bytes=lights)]))

    def test_portal_insert_refuses_what_the_keyboard_cannot_type(self):
        us = {"a": (38, 0), ",": (59, 0), "<": (59, 1)}
        ru, moved = {"ф": (38, 0)}, {**us, "<": (94, 0)}
        bare, deep = {"a": (38, 0), "<": (59, 1)}, {**us, "<": (52, 3)}
        for layouts, options, refusal in (
                ((us,), {}, None), ((us, us), {}, None), ((us, ru), {}, "layout"), ((us, moved), {}, "layout"),
                ((bare,), {}, "layout"), ((deep,), {}, "layout"),
                # GNOME puts the language's layout after the person's own.
                ((us, ru), {"sources": (1, False)}, None), ((us, ru), {"sources": (2, False)}, "layout"),
                ((us,), {"sources": (1, True)}, "input method"), ((us,), {"caps": (b"1",)}, "Caps Lock")):
            dev, sent = self.device(private=False)
            display, sources, lights = self.keyboard(*layouts, **options)
            with self.subTest(layouts=layouts, **options), display, sources, lights:
                if refusal is None:
                    dev.insert("a <", foreground={"window": "w"}, validate=Mock())
                    self.assertEqual([key for key, down in sent if down], ["a", "space", "Shift_L", "comma"])
                    continue
                with self.assertRaisesRegex(ValueError, refusal):
                    dev.insert("a <", foreground={"window": "w"}, validate=Mock())
                self.assertEqual(sent, [])

    def test_a_shortcut_that_a_layout_lacks_is_refused_and_not_called_sent(self):
        us, de = ({"a": (38, 0), "w": (25, 0), "z": (code, 0)} for code in (52, 29))
        ru = {"ф": (38, 0), "ц": (25, 0)}
        for layouts, key, sends in (((us,), "w", True), ((us, de), "z", True), ((us, ru), "w", False)):
            dev, sent = self.device(private=False)
            display, sources, _ = self.keyboard(*layouts)
            verify = Mock()
            with self.subTest(layouts=layouts), display, sources:
                if sends:
                    dev.chord([key], verify)
                    self.assertEqual(sent, [(key, True), (key, False)])
                else:
                    with self.assertRaisesRegex(ValueError, "layouts"):
                        dev.chord([key], verify)
                    self.assertEqual(sent, [])

    def test_the_last_look_comes_after_the_keys_are_known_and_right_before_they_go(self):
        order = []
        look = lambda **typing: order.append("look") if not typing else None
        strokes = MODULE["_strokes"]

        def known(symbols):
            order.append("strokes")
            return strokes(symbols)

        for act in (lambda dev: dev.chord(["Control_L", "a"], look),
                    lambda dev: dev.insert("a", foreground={"window": "w"}, validate=look)):
            order.clear()
            dev, _ = self.device()
            dev._send = lambda *key: order.append("key")
            with patch.dict(strokes.__globals__, _strokes=known):
                act(dev)
            self.assertEqual(order[:3], ["strokes", "look", "key"])
        dev, sent = self.device()
        with self.assertRaisesRegex(ValueError, "moved"):
            dev.chord(["a"], Mock(side_effect=ValueError("moved")))
        self.assertEqual(sent, [])

    def test_caps_lock_in_the_middle_of_a_line_stops_it(self):
        dev, sent = self.device(private=False)
        display, sources, lights = self.keyboard({"a": (38, 0)}, caps=(b"0", b"1"))
        with display, sources, lights, self.assertRaisesRegex(RuntimeError, "Return withheld"):
            dev.insert("a" * 40, foreground={"window": "w"}, validate=Mock(), submit=True)
        self.assertEqual(len(sent), 64)

    def test_the_layouts_in_use_and_an_input_method_are_read_from_the_session(self):
        sources = MODULE["_sources"]

        def bus(method, *args):
            Gio.bus_get_sync(Gio.BusType.SESSION, None).call_sync(
                "org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus", method,
                V("(su)" if len(args) == 2 else "(s)", args), None, Gio.DBusCallFlags.NONE, 3000, None)

        settings = Gio.Settings.new("org.gnome.desktop.input-sources")
        self.assertEqual(sources(), (None, False))
        for name, kinds, options, expect in (
                ("org.gnome.Shell", ["xkb"], [], (1, False)),
                ("org.gnome.Shell", ["xkb"], ["grp:alt_shift_toggle"], (None, False)),
                ("org.gnome.Shell", ["xkb", "ibus"], [], (2, True)),
                ("org.fcitx.Fcitx5", ["xkb"], [], (None, True))):
            settings.set_value("sources", V("a(ss)", [(kind, "us") for kind in kinds]))
            settings.set_strv("xkb-options", options)
            bus("RequestName", name, 0)
            with self.subTest(name=name, kinds=kinds, options=options):
                self.assertEqual(sources(), expect)
            bus("ReleaseName", name)

    def session(self, backend, check, scenario="grant"):
        command = [sys.executable, __file__, "serve", scenario]
        with subprocess.Popen(command, stdout=subprocess.PIPE) as fixture:
            try:
                deadline = time.monotonic() + 10
                while not backend.status()["capture"]:
                    if time.monotonic() >= deadline or fixture.poll() is not None:
                        self.fail("mock portal failed to start")
                    time.sleep(.05)
                try:
                    check(backend)
                finally:
                    backend.close()
                return json.loads(fixture.communicate(timeout=5)[0])
            finally:
                if fixture.poll() is None:
                    fixture.kill()

    def test_cancel_stops_before_opening_pipewire(self):
        def check(backend):
            with self.assertRaisesRegex(RuntimeError, "cancelled"):
                backend.capture()
        _, events = self.session(Wayland(), check, "cancel")
        self.assertEqual([e[0] for e in events[-2:]], ["Start", "Close"])

    def test_read_only_never_requests_remote_control(self):
        def check(backend):
            self.assertTrue(backend.capture().startswith(b"\x89PNG"))
            self.assertFalse(backend.status()["input"])
            with self.assertRaises(RuntimeError):
                backend.button("left", True)
        _, events = self.session(Wayland(read_only=True), check)
        self.assertEqual([e[0] for e in events],
                         ["CreateSession", "SelectSources", "Start", "OpenPipeWireRemote", "Close"])

    def test_portal_insert_types_the_line_and_withholds_return_when_the_field_changes(self):
        def check(backend):
            backend.capture()
            with patch.object(Path, "glob", return_value=[]):
                backend.insert("a", foreground={"window": "w"}, validate=Mock(), submit=True)
                with self.assertRaisesRegex(RuntimeError, "Return withheld"):
                    backend.insert("b", foreground={"window": "w"}, submit=True,
                                   validate=Mock(side_effect=[None, ValueError("focus changed")]))
        _, events = self.session(Wayland(), check)
        self.assertEqual(events[5:-1], [["NotifyKeyboardKeysym", key, down]
                                        for key in (ord("a"), 0xff0d, ord("b")) for down in (1, 0)])

    def test_consent_is_kept_on_request_until_the_person_stops_the_sharing(self):
        portal = MODULE["_Portal"]

        def look(backend):
            backend.capture()

        def ended(backend):
            backend.capture()
            self.assertTrue(file.exists())
            backend.button("left", True)
            deadline = time.monotonic() + 5
            while backend.status()["authorization"] != "closed":
                self.assertLess(time.monotonic(), deadline)
                time.sleep(.02)

        with tempfile.TemporaryDirectory() as folder:
            file = Path(folder, "consent")
            _, events = self.session(Wayland(), look)
            self.assertEqual(events[1], ["SelectDevices"])
            for asked in (None, "next"):
                _, events = self.session(Wayland(remember=str(file)), look)
                self.assertEqual(events[1:3], [["SelectDevices", 2, asked], ["SelectSources"]])
                self.assertEqual((file.read_text(), file.stat().st_mode & 0o777), ("portal-token next\n", 0o600))
            _, events = self.session(Wayland(read_only=True, remember=str(file)), look)
            self.assertEqual(events[1], ["SelectSources", 2, "next"])
            with patch.object(portal, "_locked", side_effect=[False, True]):
                self.session(Wayland(remember=str(file)), ended, "lock")
            self.assertTrue(file.exists())
            with patch.object(portal, "_locked", return_value=True), self.assertRaisesRegex(RuntimeError, "locked"):
                Wayland(remember=str(file)).capture()
            _, events = self.session(Wayland(remember=str(file)), ended, "stop")
            self.assertEqual(events[-1], ["Delete", "remote-desktop", "next"])
            self.assertEqual(list(Path(folder).iterdir()), [])

    def test_a_consent_file_that_is_not_ours_is_left_alone_and_a_failed_save_is_told(self):
        with tempfile.TemporaryDirectory() as folder:
            note, pipe, link = (Path(folder, name) for name in ("note", "pipe", "link"))
            note.write_text("mine")
            os.mkfifo(pipe)
            link.symlink_to(note)
            for path in (note, pipe, link, folder, "consent", Path(folder, "none", "consent")):
                with self.subTest(path=path), self.assertRaisesRegex(RuntimeError, "remember_consent"):
                    Wayland(remember=str(path))
            backend = Wayland(private=True, remember=str(Path(folder, "consent")))
            self.assertNotIn("consent_error", backend.status())
            backend.consent.path = str(note)
            backend.consent.keep("next")
            self.assertIn("could not be saved", backend.status()["consent_error"])
            self.assertEqual(note.read_text(), "mine")
            backend.consent.path = str(Path(folder, "new"))
            before = set(os.listdir(folder))
            with patch.object(os, "replace", side_effect=OSError):
                backend.consent.keep("next")
            self.assertEqual(set(os.listdir(folder)), before)

    def test_only_a_plain_answer_of_mutters_that_it_shares_forgets_the_permission(self):
        denied = "GDBus.Error:org.freedesktop.DBus.Error.AccessDenied: Session creation inhibited"
        for answers, locked in ((["/session", None], False), ([GLib.Error(denied)], True),
                                ([GLib.Error("Timeout was reached")], None)):
            portal = object.__new__(MODULE["_Portal"])
            portal.token, portal.mutter, portal.consent, portal.table = "next", True, Mock(), "remote-desktop"
            running = V("(b)", (True,))

            def call(name, path, interface, method, *unused, answers=answers):
                if method == "NameHasOwner":
                    return running
                if method == "Delete" or not answers:
                    return Mock()
                answer = answers.pop(0)
                if isinstance(answer, GLib.Error):
                    raise answer
                return Mock(unpack=lambda: (answer,))

            portal.bus = Mock(call_sync=call)
            with self.subTest(locked=locked):
                with patch.object(portal, "_locked", wraps=portal._locked) as asked:
                    portal._closed()
                asked.assert_called_once_with()
                self.assertEqual(portal.consent.keep.called, locked is False)

    def test_portal_input_maps_to_selected_monitor(self):
        def check(backend):
            self.assertTrue(backend.capture().startswith(b"\x89PNG"))
            backend.session.mutter = False
            backend.move(480, 640)
            with self.assertRaises(ValueError):
                backend.move(1280, 0)
            backend.button("left", True)
            backend.button("left", False)
            backend.chord(["a"], Mock())
            backend.scroll(0, -1)
        node, events = self.session(Wayland(), check)
        self.assertEqual([e[0] for e in events[:5]],
                         ["CreateSession", "SelectDevices", "SelectSources", "Start", "OpenPipeWireRemote"])
        self.assertEqual(events[5:], [
            ["NotifyPointerMotionAbsolute", node, 240., 320.],
            ["NotifyPointerButton", 272, 1], ["NotifyPointerButton", 272, 0],
            ["NotifyKeyboardKeysym", 97, 1], ["NotifyKeyboardKeysym", 97, 0],
            ["NotifyPointerAxisDiscrete", 0, -1], ["Close"],
        ])

    def test_a_scaled_gnome_monitor_gets_the_rest_of_the_way_as_a_relative_step(self):
        # Mutter lands an absolute 639, 320 at 319.5, 160 on this 2x monitor.
        def check(backend):
            backend.capture()
            backend.move(1000, 320)
            # A detour under a held button would draw a line of its own.
            backend.button("left", True)
            backend.move(1040, 300)
            backend.button("left", False)
        node, events = self.session(Wayland(), check)
        self.assertEqual(events[5:-1], [
            ["NotifyPointerMotionAbsolute", node, 639., 320.], ["NotifyPointerMotion", 180.5, 0.],
            ["NotifyPointerButton", 272, 1], ["NotifyPointerMotion", 20., -10.], ["NotifyPointerButton", 272, 0]])

    def test_only_a_stream_that_has_worked_is_ended_by_a_failed_frame(self):
        # Ending it asks a person for permission again.
        def check(backend):
            frame = type(backend).capture.__globals__
            with patch.dict(frame, _frame=Mock(side_effect=RuntimeError)):
                with self.assertRaisesRegex(RuntimeError, "check PipeWire"):
                    backend.capture()
                self.assertIsNotNone(backend.session)
            backend.capture()
            with patch.dict(frame, _frame=Mock(side_effect=RuntimeError)):
                with self.assertRaisesRegex(RuntimeError, "another screenshot"):
                    backend.capture()
            self.assertIsNone(backend.session)
        self.session(Wayland(), check)


if __name__ == "__main__":
    if sys.argv[1:2] == ["serve"]:
        serve(sys.argv[2])
    elif sys.argv[1:2] in (["paint"], ["watch"]):
        globals()[sys.argv[1]](sys.argv[2])
    else:
        unittest.main()
