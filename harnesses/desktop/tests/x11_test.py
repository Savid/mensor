"""Integration checks for the disposable Xvfb display only."""

import io
import os
import runpy
import unittest
from pathlib import Path
from unittest.mock import Mock, patch

from PIL import Image
from Xlib import X, XK, Xatom, display


class X11Test(unittest.TestCase):
    def setUp(self):
        if not Path("/.dockerenv").exists() or not os.environ.get("XAUTHORITY", "").startswith("/tmp/xvfb-run."):
            self.fail("run inside the desktop test container using xvfb-run")
        self.d = display.Display()
        self.addCleanup(self.d.close)
        self.root = self.d.screen().root
        self.window = self.new_window("Demo", 0)
        self.window.set_input_focus(X.RevertToParent, X.CurrentTime)
        self.d.sync()
        module = runpy.run_path(str(Path(__file__).resolve().parents[1] / "linux/x11.py"))
        self.backend = module["X11"]()
        self.addCleanup(self.backend.close)

    def new_window(self, title, x):
        win = self.root.create_window(
            x, 0, 200, 130, 0, X.CopyFromParent,
            background_pixel=0x33AAFF,
            event_mask=X.ButtonPressMask | X.ButtonReleaseMask | X.KeyPressMask | X.KeyReleaseMask)
        win.set_wm_class("demo", "Test")
        win.set_wm_name(title)
        win.map()
        self.d.sync()
        return win

    def events(self):
        self.d.sync()
        return [self.d.next_event() for _ in range(self.d.pending_events())]

    def manage(self):
        atom = self.d.intern_atom
        self.root.change_attributes(event_mask=X.SubstructureRedirectMask)
        for name, kind, value in (("_NET_CLIENT_LIST", Xatom.WINDOW, self.window.id),
                                  ("_NET_SUPPORTED", Xatom.ATOM, atom("_NET_CLOSE_WINDOW"))):
            self.root.change_property(atom(name), kind, 32, [value])
            self.addCleanup(self.root.delete_property, atom(name))
        self.window.change_property(atom("_NET_WM_PID"), Xatom.CARDINAL, 32, [123])
        self.window.change_property(atom("WM_PROTOCOLS"), Xatom.ATOM, 32, [atom("WM_DELETE_WINDOW")])
        self.window.change_property(atom("_NET_WM_WINDOW_TYPE"), Xatom.ATOM, 32,
                                    [atom("_NET_WM_WINDOW_TYPE_NORMAL")])
        self.d.sync()
        return f"x{self.window.id:08x}"

    def test_close_requests_the_wm_once_and_does_not_destroy_the_client(self):
        ident = self.manage()
        with self.assertRaises(ValueError):
            self.backend.request_close(ident)
        row, = self.backend.windows()
        self.assertEqual((row["pid"], row["kind"], row["closeable"]), (123, "normal", True))
        self.backend.request_close(ident)
        with self.assertRaises(ValueError):
            self.backend.request_close(ident)
        self.backend.d.sync()
        event, = self.events()
        self.assertEqual(event.client_type, self.d.intern_atom("_NET_CLOSE_WINDOW"))
        self.assertEqual(event.window.id, self.window.id)
        self.assertEqual(list(event.data[1]), [X.CurrentTime, 2, 0, 0, 0])
        self.window.unmap()
        self.d.sync()
        self.assertTrue(self.backend.is_open(ident))
        self.root.change_property(self.d.intern_atom("_NET_CLIENT_LIST"), Xatom.WINDOW, 32, [])
        self.d.sync()
        self.assertFalse(self.backend.is_open(ident))

    def test_close_rechecks_client_identity_and_graceful_protocol(self):
        ident = self.manage()
        atom = self.d.intern_atom
        self.backend.windows()
        self.window.change_property(atom("_NET_WM_PID"), Xatom.CARDINAL, 32, [456])
        self.d.sync()
        with self.assertRaisesRegex(ValueError, "stale"):
            self.backend.request_close(ident)
        self.backend.windows()
        self.window.delete_property(atom("WM_PROTOCOLS"))
        self.d.sync()
        with self.assertRaises(ValueError):
            self.backend.request_close(ident)
        self.assertFalse(self.events())

    def test_shell_surfaces_and_dialogs_are_not_close_targets(self):
        ident = self.manage()
        atom = self.d.intern_atom
        for kind in ("desktop", "dock", "dialog"):
            self.window.change_property(atom("_NET_WM_WINDOW_TYPE"), Xatom.ATOM, 32,
                                        [atom("_NET_WM_WINDOW_TYPE_" + kind.upper())])
            self.d.sync()
            row, = self.backend.windows()
            self.assertEqual((row["kind"], row["closeable"]), (kind, False))
            with self.assertRaises(ValueError):
                self.backend.request_close(ident)
        self.assertFalse(self.events())

    def test_click_matches_capture(self):
        frame = Image.open(io.BytesIO(self.backend.capture()))
        self.assertEqual(frame.getpixel((32, 67)), (0x33, 0xAA, 0xFF))
        self.backend.move(32, 67)
        self.backend.button("left", True)
        self.backend.button("left", False)
        self.assertEqual([(e.type, e.detail, e.event_x, e.event_y) for e in self.events()],
                         [(X.ButtonPress, 1, 32, 67), (X.ButtonRelease, 1, 32, 67)])

    def test_rejects_offscreen_input(self):
        status = self.backend.status()
        with self.assertRaises(ValueError):
            self.backend.move(status["width"], 12)

    def test_client_bounds_follow_root_coordinates_and_reject_clipping(self):
        self.window.configure(x=65, y=40)
        self.d.sync()
        active = self.backend.active()
        self.assertEqual(self.backend.client_bounds(active), (65, 40, 265, 170))
        self.window.configure(x=-25)
        self.d.sync()
        self.assertIsNone(self.backend.client_bounds(active))

    def test_foreign_modifier_blocks_input(self):
        from Xlib.ext import xtest

        code = self.d.keysym_to_keycode(XK.XK_Control_L)
        xtest.fake_input(self.d, X.KeyPress, code)
        self.d.sync()
        try:
            with self.assertRaises(RuntimeError):
                self.backend.key("a", True)
            self.assertEqual([e.detail for e in self.events() if e.type == X.KeyPress], [code])
        finally:
            xtest.fake_input(self.d, X.KeyRelease, code)
            self.d.sync()

    def test_scroll_both_axes(self):
        self.backend.capture()
        self.backend.move(50, 50)
        self.backend.scroll(-1, 2)
        self.assertEqual([e.detail for e in self.events() if e.type == X.ButtonPress], [5, 5, 6])

    def test_chord_checks_actual_input_focus(self):
        target = self.backend.active()["id"]
        self.backend.chord(["Control_L", "a"], target=target, verify=Mock())
        self.assertEqual(len([e for e in self.events() if e.type == X.KeyPress]), 2)
        self.backend._focused = lambda: self.window.id + 1
        with self.assertRaisesRegex(ValueError, "focused X11 client"):
            self.backend.chord(["Control_L", "a"], target=target, verify=Mock())
        self.assertFalse(self.events())

    def test_chord_rejects_a_different_active_client(self):
        target = self.backend.active()["id"]
        other = self.new_window("Other", 260)
        other.set_input_focus(X.RevertToParent, X.CurrentTime)
        self.d.sync()
        with self.assertRaisesRegex(ValueError, "focus changed"):
            self.backend.chord(["Return"], target=target, verify=Mock())
        self.assertFalse(self.events())

    def test_a_session_releases_what_a_dead_one_was_pressing(self):
        dead = type(self.backend)()
        dead.capture()
        dead.button("left", True)
        dead._press("Control_L", dead._resolve_keys(["Control_L"])["Control_L"])
        dead.d.close()
        self.assertTrue(self.root.query_pointer().mask & X.Button1Mask)
        self.backend._check_input()
        self.assertFalse(self.root.query_pointer().mask & (X.ControlMask | X.Button1Mask))

    def test_a_window_raised_under_the_pointer_changes_the_layers(self):
        other = self.new_window("Other", 100)
        before = self.backend.layers()
        self.window.raise_window()
        self.d.sync()
        now = self.backend.layers()
        self.assertTrue(self.backend.same_layers(before, now, [(20, 20), (250, 20)]))
        self.assertFalse(self.backend.same_layers(before, now, [(20, 20), (150, 20)]))
        other.destroy()

    def test_a_menu_that_takes_the_keyboard_shows_above_the_window(self):
        active, before = self.backend.active(), self.backend.above()
        menu = self.root.create_window(20, 20, 80, 60, 0, X.CopyFromParent, override_redirect=True)
        self.addCleanup(menu.destroy)
        menu.map()
        menu.grab_keyboard(False, X.GrabModeAsync, X.GrabModeAsync, X.CurrentTime)
        self.d.sync()
        self.assertEqual(self.backend.active(), active)
        self.assertNotEqual(self.backend.above(), before)

    def test_keys_wait_for_the_layout_they_were_looked_up_in(self):
        with patch.object(type(self.backend.root), "query_pointer", return_value=Mock(mask=1 << 13)):
            with self.assertRaisesRegex(ValueError, "keyboard layout"):
                self.backend.chord(["a"], target=self.backend.active()["id"], verify=Mock())
        self.assertFalse(self.events())

    def test_unavailable_chord_key_sends_no_modifier(self):
        target = self.backend.active()["id"]
        with self.assertRaisesRegex(ValueError, "not on this keyboard"):
            self.backend.chord(["Super_L", "UnknownKey"], target=target, verify=Mock())
        self.assertFalse(self.events())

    def test_a_shifted_symbol_is_sent_with_shift_named_or_not(self):
        target = self.backend.active()["id"]
        for keys in (["Shift_L", "exclam"], ["exclam"]):
            self.backend.chord(keys, target=target, verify=Mock())
            pressed = [event for event in self.events() if event.type == X.KeyPress]
            self.assertEqual(len(pressed), 2)
            self.assertTrue(pressed[1].state & X.ShiftMask)
            self.assertEqual(self.d.keycode_to_keysym(pressed[1].detail, 1), XK.XK_exclam)

    def test_focus_change_during_chord_releases_the_modifier_and_reports_partial_delivery(self):
        target = self.backend.active()["id"]
        self.backend._keyboard_target = iter([target, "different"]).__next__
        with self.assertRaisesRegex(RuntimeError, "partially sent"):
            self.backend.chord(["Control_L", "a"], target=target, verify=Mock())
        self.assertEqual([e.type for e in self.events() if e.type != X.MappingNotify],
                         [X.KeyPress, X.KeyRelease])
        self.assertFalse(self.backend.held)

    def test_insert_checks_target_again_at_return(self):
        active = self.backend.active()
        self.backend._keyboard_target = iter([active["id"], active["id"], "different"]).__next__
        with self.assertRaisesRegex(RuntimeError, "Return unconfirmed"):
            self.backend.insert("a", foreground=active, submit=True)
        self.assertEqual([e.detail for e in self.events() if e.type == X.KeyPress],
                         [self.d.keysym_to_keycode(XK.XK_a)])

    def test_insert_types_a_line_and_submits_once(self):
        text = "printf '%s' https://example.org/one_2?a=B&n=3 | cat"
        self.backend.insert(text, foreground=self.backend.active(), submit=True)
        symbols = [self.d.keycode_to_keysym(e.detail, int(bool(e.state & X.ShiftMask)))
                   for e in self.events() if e.type == X.KeyPress]
        self.assertEqual([s for s in symbols if s != XK.XK_Shift_L], [*map(ord, text), XK.XK_Return])

    def test_insert_rejects_control_bytes_before_typing(self):
        for text in ("abc\n", "bad\t", "bad\x1b", "abc試"):
            with self.assertRaises(ValueError):
                self.backend.insert(text, foreground=self.backend.active(), submit=True)
        self.assertFalse(self.events())

    def test_insert_retitle_after_first_batch_with_a_verified_field(self):
        checks = []

        def verify():
            if checks:
                self.window.set_wm_name("Retitled")
                self.d.sync()
            checks.append(True)

        self.backend.insert("x" * 33, foreground=self.backend.active(), validate=verify, submit=True)
        self.assertEqual(len(checks), 3)
        self.assertEqual(len([e for e in self.events() if e.type == X.KeyPress]), 34)

    def test_insert_rejects_expired_budget_before_typing(self):
        with self.assertRaisesRegex(ValueError, "time budget"):
            self.backend.insert("x", foreground=self.backend.active(), deadline=0)
        self.assertFalse(self.events())

    def test_insert_rechecks_before_return(self):
        def verify():
            if checks:
                raise ValueError("field changed")
            checks.append(True)
        checks = []
        with self.assertRaisesRegex(RuntimeError, "Return withheld"):
            self.backend.insert("a", foreground=self.backend.active(), submit=True, validate=verify)
        self.assertEqual([e.detail for e in self.events() if e.type == X.KeyPress],
                         [self.d.keysym_to_keycode(XK.XK_a)])

    def test_close_releases_incomplete_chord_and_drag(self):
        self.backend.capture()
        self.backend.move(50, 50)
        self.backend.key("Shift_L", True)
        self.backend.button("left", True)
        self.backend.close()
        self.assertFalse(self.root.query_pointer().mask & (X.ShiftMask | X.Button1Mask))

    def test_focus_requires_current_identity(self):
        target = self.new_window("Target", 250)
        windows = self.backend.windows()
        ref = next(w["id"] for w in windows if w["title"] == "Target")
        target.set_wm_name("Changed")
        self.d.sync()
        with self.assertRaises(ValueError):
            self.backend.focus(ref)
        self.assertEqual(self.backend.active()["title"], "Demo")
        self.backend.windows()
        self.backend.focus(ref)
        self.assertEqual(self.backend.active(), dict(app="Test", title="Changed", id=ref, pid=None))


if __name__ == "__main__":
    unittest.main()
