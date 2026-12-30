"""Exercise the portal protocol inside the headless Mutter test container."""

import json
import os
import runpy
import socket
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path
from unittest.mock import Mock, patch

from gi.repository import Gio, GLib

if (not Path("/.dockerenv").exists() or os.getenv("WAYLAND_DISPLAY") != "wayland-test"
        or os.getenv("XDG_RUNTIME_DIR") != "/tmp/xdg"):
    raise RuntimeError("run inside the isolated desktop test container")

MODULE = runpy.run_path(str(Path(__file__).resolve().parents[1] / "linux/wayland.py"))
Wayland = MODULE["Wayland"]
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
        elif method.startswith("Notify"):
            reply.return_value(None)
            if scenario == "stop":  # As the button in the top bar does.
                bus.emit_signal(sender, SESSION, PORTAL + "Session", "Closed", None)
                loop.quit()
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

    def expose(interface, path, methods, prop=None):
        body = ""
        for name, (inputs, output) in methods.items():
            params = "".join(f'<arg type="{arg}" direction="in"/>' for arg in inputs.split())
            if output:
                params += f'<arg type="{output}" direction="out"/>'
            body += f'<method name="{name}">{params}</method>'
        if prop:
            body += f'<property name="{prop}" type="u" access="read"/>'
        xml = f'<node><interface name="{PORTAL + interface}">{body}</interface></node>'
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
    Gio.bus_own_name_on_connection(bus, PORTAL + "Desktop", Gio.BusNameOwnerFlags.NONE, None, None)
    loop.run()
    bus.flush_sync(None)
    compositor.close()
    print(json.dumps([node, events]))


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

    def test_session_requires_explicit_capture(self):
        with self.assertRaises(RuntimeError):
            Wayland().key("a", True)

    def test_unknown_chord_key_sends_no_modifier(self):
        dev = Wayland()
        dev._send = Mock()
        with self.assertRaisesRegex(ValueError, "unknown key"):
            dev.chord(["Super_L", "UnknownKey"])
        dev._send.assert_not_called()

    def test_chord_error_after_modifier_reports_uncertain_delivery_and_releases_it(self):
        dev = Wayland()
        dev._send = Mock(side_effect=[None, RuntimeError(), None, None])
        with self.assertRaisesRegex(RuntimeError, "partially sent"):
            dev.chord(["Control_L", "a"])
        first = dev._send.call_args_list[0].args
        dev._send.assert_called_with("KeyboardKeysym", first[1], False)

    def test_insert_sends_the_line_and_one_return(self):
        dev = Wayland(private=True)
        dev.key = Mock()
        dev.insert("Hi -!", foreground={"window": "w"}, validate=Mock(), submit=True)
        self.assertEqual([call.args for call in dev.key.call_args_list],
                         [(key, down) for key in [*"Hi -!", "Return"] for down in (True, False)])

    def test_insert_checks_before_batches_and_return(self):
        for text in ("ok", "a" * 33):
            dev = Wayland(private=True)
            dev.key = Mock()
            verify = Mock(side_effect=[None, ValueError("focus changed")])
            with self.assertRaisesRegex(RuntimeError, "Return withheld"):
                dev.insert(text, foreground={"window": "w"}, validate=verify, submit=True)
            self.assertEqual([c.args[0] for c in dev.key.call_args_list if c.args[1]], list(text[:32]))

    def test_insert_allows_retitle_after_first_validated_field_only(self):
        dev = Wayland(private=True)
        dev.key = Mock()
        verify = Mock()
        dev.insert("x" * 4000, foreground={"window": "w"}, validate=verify, submit=True)
        self.assertEqual(dev.key.call_count, 8002)
        self.assertEqual(verify.call_args_list[0].kwargs, {})
        self.assertEqual(verify.call_count, 126)
        for call in verify.call_args_list[1:]:
            self.assertEqual(call.kwargs, {"continuing": True})

    def test_insert_deadline_stops_between_pairs_before_return(self):
        dev = Wayland(private=True)
        with patch.object(time, "monotonic", return_value=0) as clock:
            dev.key = Mock(side_effect=lambda *a: setattr(clock, "return_value", 16))
            with self.assertRaisesRegex(RuntimeError, "partially sent, Return withheld"):
                dev.insert("x" * 4000, foreground={"window": "w"}, validate=Mock(),
                           submit=True, deadline=15)
        self.assertEqual([c.args for c in dev.key.call_args_list], [("x", True), ("x", False)])

    def test_insert_rejects_unsafe_input_before_typing(self):
        for dev, text, validate in (
                (Wayland(read_only=True), "ok", Mock()), (Wayland(), "ok", None),
                (Wayland(private=True, read_only=True), "ok", Mock()),
                (Wayland(private=True), "ok", None), (Wayland(private=True), "ok\n", Mock()),
                (Wayland(private=True), "ok\t", Mock()), (Wayland(private=True), "oké", Mock())):
            dev.key = Mock()
            with self.assertRaises(ValueError):
                dev.insert(text, foreground={"window": "w"}, validate=validate)
            dev.key.assert_not_called()

    def keyboard(self, *layouts, caps=b"0"):
        # Each layout has the shift level of its characters, by key. Key 65 is the space bar.
        rows = [Mock(keycode=code, group=group, level=level, char=char)
                for group, layout in enumerate(layouts) for char, (code, level) in layout.items()]
        rows.append(Mock(keycode=65, group=0, level=0, char=" "))
        display = Mock()
        display.map_keycode.side_effect = lambda code: (True, [r for r in rows if r.keycode == code], [])
        display.map_keyval.side_effect = lambda value: (True, [r for r in rows if r.char == chr(value)])
        gdk = Mock(unicode_to_keyval=lambda value: value)
        gdk.Display.open.return_value = display
        return (patch.dict(MODULE["_need_keys"].__globals__, Gdk=gdk),
                patch.object(Path, "glob", return_value=[Mock(read_bytes=Mock(return_value=caps + b"\n"))]))

    def test_portal_insert_refuses_what_the_keyboard_cannot_type(self):
        us, ru, far = {"a": (38, 0), "<": (59, 1)}, {"ф": (38, 0)}, {"a": (38, 0), "<": (52, 3)}
        for layouts, caps, refusal in (((us,), b"0", None), ((us, us), b"0", None), ((us, ru), b"0", "layout"),
                                       ((far,), b"0", "layout"), ((us,), b"1", "Caps Lock")):
            dev = Wayland()
            dev.key = Mock()
            gdk, leds = self.keyboard(*layouts, caps=caps)
            with self.subTest(layouts=layouts, caps=caps), gdk, leds:
                if refusal is None:
                    dev.insert("a <", foreground={"window": "w"}, validate=Mock())
                    self.assertEqual(dev.key.call_count, 6)
                    continue
                with self.assertRaisesRegex(ValueError, refusal):
                    dev.insert("a <", foreground={"window": "w"}, validate=Mock())
                dev.key.assert_not_called()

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
                backend.key("a", True)
        _, events = self.session(Wayland(read_only=True), check)
        self.assertEqual([e[0] for e in events],
                         ["CreateSession", "SelectSources", "Start", "OpenPipeWireRemote", "Close"])

    def test_portal_insert_types_the_line_and_withholds_return_when_the_field_changes(self):
        def check(backend):
            backend.capture()
            _, leds = self.keyboard()
            with leds:
                backend.insert("a", foreground={"window": "w"}, validate=Mock(), submit=True)
                with self.assertRaisesRegex(RuntimeError, "Return withheld"):
                    backend.insert("b", foreground={"window": "w"}, submit=True,
                                   validate=Mock(side_effect=[None, ValueError("focus changed")]))
        _, events = self.session(Wayland(), check)
        self.assertEqual(events[5:-1], [["NotifyKeyboardKeysym", key, down]
                                        for key in (ord("a"), 0xff0d, ord("b")) for down in (1, 0)])

    def test_consent_is_kept_only_on_request_and_until_the_person_stops_the_sharing(self):
        def look(backend):
            backend.capture()

        def stopped(backend):
            backend.capture()
            self.assertFalse(file.exists())
            backend.key("a", True)

        with tempfile.TemporaryDirectory() as folder:
            file = Path(folder, "consent")
            _, events = self.session(Wayland(), look)
            self.assertEqual(events[1], ["SelectDevices"])
            for asked in (None, "next"):
                _, events = self.session(Wayland(remember=str(file)), look)
                self.assertEqual(events[1:3], [["SelectDevices", 2, asked], ["SelectSources"]])
                self.assertEqual((file.read_text(), file.stat().st_mode & 0o777), ("next", 0o600))
            _, events = self.session(Wayland(read_only=True, remember=str(file)), look)
            self.assertEqual(events[1], ["SelectSources", 2, "next"])
            self.session(Wayland(remember=str(file)), stopped, "stop")
            self.assertFalse(file.exists())
        with self.assertRaisesRegex(ValueError, "absolute"):
            Wayland(remember="consent")

    def test_portal_input_maps_to_selected_monitor(self):
        def check(backend):
            self.assertTrue(backend.capture().startswith(b"\x89PNG"))
            backend.session.mutter = False
            backend.move(480, 640)
            with self.assertRaises(ValueError):
                backend.move(1280, 0)
            backend.button("left", True)
            backend.button("left", False)
            backend.key("a", True)
            backend.key("a", False)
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
    else:
        unittest.main()
