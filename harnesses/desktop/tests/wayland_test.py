"""Exercise the portal protocol inside the headless Mutter test container."""

import json
import os
import runpy
import socket
import subprocess
import sys
import time
import unittest
from pathlib import Path
from unittest.mock import Mock, patch

from gi.repository import Gio, GLib

if (not Path("/.dockerenv").exists() or os.getenv("WAYLAND_DISPLAY") != "wayland-test"
        or os.getenv("XDG_RUNTIME_DIR") != "/tmp/xdg"):
    raise RuntimeError("run inside the isolated desktop test container")

Wayland = runpy.run_path(str(Path(__file__).resolve().parents[1] / "linux/wayland.py"))["Wayland"]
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
        else:
            result = {}
            if method == "CreateSession":
                result["session_handle"] = V("s", SESSION)
            elif method == "Start":
                result["devices"] = V("u", 3)
                result["streams"] = V("a(ua{sv})", [(node, {"size": V("(ii)", (640, 360))})])
            token = args.unpack()[-1]["handle_token"]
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
                (Wayland(), "ok", Mock()), (Wayland(private=True, read_only=True), "ok", Mock()),
                (Wayland(private=True), "ok", None), (Wayland(private=True), "ok\n", Mock()),
                (Wayland(private=True), "ok\t", Mock()), (Wayland(private=True), "oké", Mock())):
            dev.key = Mock()
            with self.assertRaises(ValueError):
                dev.insert(text, foreground={"window": "w"}, validate=validate)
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
