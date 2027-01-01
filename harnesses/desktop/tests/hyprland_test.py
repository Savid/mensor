"""Input safeguards without access to a display."""
from importlib.util import module_from_spec, spec_from_file_location
from pathlib import Path
import json
import subprocess
import unittest
from unittest.mock import Mock, call, patch


spec = spec_from_file_location("wlroots", Path(__file__).parents[1] / "linux/wlroots.py")
hypr = module_from_spec(spec)
spec.loader.exec_module(hypr)


class CompositorTest(unittest.TestCase):
    def setUp(self):
        self.clock = self.enterContext(patch.object(hypr.time, "monotonic", return_value=14.75))
        self.proc = self.enterContext(patch.object(subprocess, "run"))
        self.proc.return_value = subprocess.CompletedProcess([], 0, stdout=b"{}")
        self.dev = hypr.Hyprland()
        self.window = dict(id="0x123", app="foot", title="terminal")
        self.dev.active = Mock(return_value=self.window)

    def test_damaged_title_bytes_are_distinct_until_reply_encoding(self):
        for query in (hypr.query, hypr.sway_query):
            for byte in (b"\x80", b"\xff"):
                self.proc.return_value.stdout = b'{"title":"doc' + byte + b'"}'
                title = query("fixture")["title"]
                self.assertEqual(title.encode("utf-8", "surrogateescape"), b"doc" + byte)
            self.proc.return_value.stdout = b'{"title":"broken",}'
            with self.assertRaisesRegex(RuntimeError, "invalid JSON"):
                query("fixture")
            self.proc.return_value.stdout = b'{"title":"ok"}'
            self.assertEqual(query("fixture")["title"], "ok")

    def test_hyprland_tells_the_panels_above_the_windows(self):
        panel = dict(address="0x1", x=0, y=0, w=640, h=360, namespace="rofi", pid=1)
        levels = {"0": [dict(panel, address="0x0")], "1": [], "2": [], "3": [panel]}
        self.proc.return_value.stdout = json.dumps({"DP-1": {"levels": levels}}).encode()
        self.assertEqual(self.dev.above(), [["0x1", 0, 0, 640, 360]])
        self.assertIn("layers", self.proc.call_args.args[0])

    def test_focus_checks_share_the_deadline_and_reset_after_failure(self):
        for dev, command in ((hypr.Hyprland(), "hyprctl"), (hypr.Sway(), "swaymsg")):
            self.proc.reset_mock()
            self.proc.side_effect = subprocess.TimeoutExpired(command, .25)
            with self.assertRaisesRegex(RuntimeError, command + " timed out"):
                dev.insert("text", foreground=self.window, deadline=15)
            self.proc.assert_called_once()
            self.assertEqual(self.proc.call_args.kwargs["timeout"], .25)
            self.proc.side_effect = None
            hypr.query("fixture")
            self.assertEqual(self.proc.call_args.kwargs["timeout"], 8)

    def test_a_chord_releases_its_modifiers_and_an_unknown_key_is_refused(self):
        self.dev.chord(["Control_L", "Shift_L", "v"], target=None, verify=Mock())
        args = self.proc.call_args.args[0]
        self.assertGreater(args.index("-m"), args.index("-k"))
        self.assertEqual([args[i + 1] for i, arg in enumerate(args) if arg == "-m"], ["ctrl", "shift"])
        # GTK 3 cannot find the last key of a keymap, which wtype makes of the keys it is given.
        self.assertGreater(args.index("-p"), args.index("-k"))
        # wtype cannot shift a letter it presses as a key.
        self.dev.chord(["Shift_L", "g"], target=None, verify=Mock())
        self.assertEqual(self.proc.call_args.args[0], ("wtype", "-s", "12", "G", "-s", "12"))
        self.proc.return_value = subprocess.CompletedProcess([], 1, stdout=b"", stderr=b"Unknown key 'Bogus'\n")
        with self.assertRaisesRegex(ValueError, "Bogus"):
            self.dev.chord(["Bogus"], target=None, verify=Mock())

    def test_a_chord_that_is_not_to_go_sends_nothing(self):
        with self.assertRaisesRegex(ValueError, "moved"):
            self.dev.chord(["a"], target=None, verify=Mock(side_effect=ValueError("moved")))
        self.proc.assert_not_called()

    def test_the_pointer_spans_the_image_grim_made(self):
        self.proc.return_value.stdout = b"P6\n2961 1350\n255\n" + bytes(60)
        self.dev.read_only = True
        self.dev.capture()
        self.dev.pointer, self.dev.connection = Mock(), Mock()
        self.dev.move(300, 200)
        self.assertEqual(self.dev.pointer.motion_absolute.call_args.args[1:], (300, 200, 2961, 1350))

    def test_expired_budget_cannot_start_a_process(self):
        with self.dev.budget(14.75), self.assertRaisesRegex(ValueError, "time budget"):
            self.dev.chord(["Return"], target=None, verify=Mock())
        self.proc.assert_not_called()

    def test_hung_batch_withholds_return(self):
        self.proc.side_effect = subprocess.TimeoutExpired("wtype", .25)
        with self.assertRaisesRegex(RuntimeError, "partially sent, Return withheld"):
            self.dev.insert("x" * 129, foreground=self.window, submit=True, deadline=15)
        self.proc.assert_called_once()
        self.assertEqual(self.proc.call_args.kwargs["timeout"], .25)

    def test_hung_return_is_unconfirmed(self):
        def send(args, **kwargs):
            if "Return" in args:
                raise subprocess.TimeoutExpired("wtype", kwargs["timeout"])
            self.clock.return_value = 14.875
            return subprocess.CompletedProcess(args, 0)

        self.proc.side_effect = send
        with self.assertRaisesRegex(RuntimeError, "Return unconfirmed"):
            self.dev.insert("text", foreground=self.window, submit=True, deadline=15)
        self.assertEqual([c.kwargs["timeout"] for c in self.proc.call_args_list], [.25, .125])

    def test_hung_paste_is_not_replayed(self):
        self.proc.side_effect = subprocess.TimeoutExpired("wtype", .25)
        with patch.object(hypr, "paste_if_empty", side_effect=lambda data, paste: paste() or True):
            with self.assertRaisesRegex(RuntimeError, "paste unconfirmed"):
                self.dev.insert("x" * 128, foreground=self.window, role="entry", validate=Mock(), deadline=15)
        self.proc.assert_called_once()
        self.assertEqual(self.proc.call_args.kwargs["timeout"], .25)


class InputTest(unittest.TestCase):
    def setUp(self):
        self.dev = hypr.Hyprland()
        self.window = dict(id="0x123", app="foot", title="terminal")
        self.dev.active = Mock(return_value=self.window)
        # Never fall through to real desktop commands.
        self.run = self.enterContext(patch.object(hypr, "run"))
        self.paste = self.enterContext(patch.object(hypr, "paste_if_empty"))

    def typed(self):
        return b"".join(c.kwargs["data"] for c in self.run.call_args_list if c.args == ("wtype", "-"))

    def test_hyprland_checks_focus_after_dispatch(self):
        self.dev.focus("0x123")
        with self.assertRaisesRegex(RuntimeError, "not confirmed"):
            self.dev.focus("0x234")
        with self.assertRaises(ValueError):
            self.dev.focus("0x123 invalid")
        self.assertEqual(self.run.call_count, 2)

    def test_submit_types_literal_text_before_return(self):
        self.dev.insert("--hello", foreground=self.window, submit=True)
        self.assertEqual(self.run.call_args_list[0], call("wtype", "-", data=b"--hello"))
        self.assertIn("Return", self.run.call_args_list[1].args)

    def test_a_line_stops_and_withholds_return_once_nobody_waits(self):
        with self.assertRaisesRegex(RuntimeError, "partially sent, Return withheld"):
            self.dev.insert("x" * 100, foreground=self.window, submit=True, over=lambda: self.run.call_count == 2)
        self.assertEqual(self.run.call_args_list, [call("wtype", "-", data=b"x" * 16)] * 2)

    def test_focus_change_cancels_return_after_typing(self):
        self.dev.active.side_effect = [self.window, dict(self.window, id="0x456")]
        with self.assertRaisesRegex(RuntimeError, "text sent, Return withheld"):
            self.dev.insert("text", foreground=self.window, submit=True)
        self.run.assert_called_once_with("wtype", "-", data=b"text")

    def test_field_change_after_typing_reports_partial_delivery(self):
        self.window["app"] = "editor"
        self.paste.side_effect = lambda data, paste: paste() or True
        validate = Mock(side_effect=[None, ValueError("changed field")])
        with self.assertRaisesRegex(RuntimeError, "text sent, Return withheld"):
            self.dev.insert("x" * 64, foreground=self.window, submit=True, validate=validate)
        self.assertEqual(self.typed(), b"x" * 64)
        self.assertNotIn("Return", self.run.call_args.args)

    def test_terminal_rejects_embedded_return_and_escape_before_input(self):
        for c in ("\n", "\r", "\x1b", "\t"):
            with self.assertRaises(ValueError):
                self.dev.insert("a" + c + "b", foreground=self.window)
        self.run.assert_not_called()
        self.paste.assert_not_called()

    def test_multiline_editor_input_uses_paste(self):
        def offer(data, paste):
            paste()
            return True

        self.paste.side_effect = offer
        self.dev._tap = Mock()
        self.window["app"] = "editor"
        self.dev.insert("α\nβ", foreground=self.window, role="text", validate=Mock())
        self.dev._tap.assert_called_once_with(["Control_L", "v"])

    def test_nonempty_clipboard_uses_direct_typing(self):
        self.window["app"] = "editor"
        self.paste.return_value = False
        self.dev.insert("a" * 64, foreground=self.window, role="entry", validate=Mock())
        self.paste.assert_called_once()
        self.assertEqual(self.typed(), b"a" * 64)

    def test_embedded_terminal_types_long_lines_without_pasting(self):
        self.window["app"] = "editor"
        self.dev.insert("x" * 64, foreground=self.window, role="terminal", submit=True)
        self.assertEqual(self.typed(), b"x" * 64)
        self.assertIn("Return", self.run.call_args.args)
        with self.assertRaises(ValueError):
            self.dev.insert("a\nb", foreground=self.window, role="terminal")
        self.paste.assert_not_called()

    def test_unconfirmed_paste_never_retries(self):
        self.window["app"] = "editor"
        self.paste.side_effect = RuntimeError("unconfirmed")
        with self.assertRaises(RuntimeError):
            self.dev.insert("x" * 757, foreground=self.window, role="text", validate=Mock())
        self.run.assert_not_called()

    def test_unknown_password_and_submitted_lines_never_offer_a_selection(self):
        self.window["app"] = "unknown"
        for role, submit in ((None, False), ("password-text", False), ("entry", True)):
            self.run.reset_mock()
            opts = dict(foreground=self.window, role=role, validate=Mock() if role else None, submit=submit)
            self.dev.insert("x" * 129, **opts)
            self.assertEqual(self.typed(), b"x" * 129)
            with self.assertRaises(ValueError):
                self.dev.insert("x\ny", **opts)
        self.paste.assert_not_called()

    def test_validate_before_offering_an_editor_selection(self):
        self.window["app"] = "editor"
        with self.assertRaises(ValueError):
            self.dev.insert("x" * 128, foreground=self.window, role="entry",
                            validate=Mock(side_effect=ValueError("changed")))
        self.paste.assert_not_called()
        self.run.assert_not_called()

    def test_known_field_can_retitle_during_a_line_only_after_preflight(self):
        renamed = dict(self.window, title="New title")
        self.dev.active.side_effect = [renamed, self.window, renamed, renamed]
        with self.assertRaises(ValueError):
            self.dev.insert("x", foreground=self.window, validate=Mock())
        self.run.assert_not_called()
        self.dev.insert("x" * 129, foreground=self.window, validate=Mock(), submit=True)
        self.assertEqual(self.typed(), b"x" * 129)
        self.assertIn("Return", self.run.call_args.args)

    def test_unknown_field_cannot_follow_a_title_change(self):
        self.dev.active.side_effect = [self.window, dict(self.window, title="New title")]
        with self.assertRaisesRegex(RuntimeError, "Return withheld"):
            self.dev.insert("x" * 129, foreground=self.window, submit=True)
        self.assertEqual(self.typed(), b"x" * 128)

    def test_batch_deadline_withholds_return(self):
        with patch.object(hypr.time, "monotonic", return_value=0) as clock:
            self.run.side_effect = lambda *a, **kw: setattr(clock, "return_value", 16)
            with self.assertRaisesRegex(RuntimeError, "partially sent, Return withheld"):
                self.dev.insert("x" * 4000, foreground=self.window, submit=True, deadline=15)
        self.run.assert_called_once_with("wtype", "-", data=b"x" * 16)

    def test_focus_change_during_a_long_terminal_line_stops_before_return(self):
        self.dev.active.side_effect = [self.window, dict(self.window, id="0x456")]
        with self.assertRaisesRegex(RuntimeError, "partially sent, Return withheld"):
            self.dev.insert("x" * 4096, foreground=self.window, submit=True)
        self.assertEqual(self.typed(), b"x" * 128)
        self.paste.assert_not_called()

    def test_close_only_dispatches_to_an_observed_native_client(self):
        row = dict(address="0x123", pid=7, mapped=True, hidden=False, xwayland=False,
                   workspace={"name": "1"}, at=[0, 0], size=[500, 500], fullscreen=0, floating=False)
        with patch.object(hypr, "query", return_value=[row]):
            self.dev.windows()
            row["pid"] = 8
            with self.assertRaises(ValueError):
                self.dev.request_close("0x123")
            self.dev.windows()
            self.dev.request_close("0x123")
            self.run.assert_called_once_with("hyprctl", "dispatch", 'hl.dsp.window.close({ window = "address:0x123" })')
            row["hidden"] = True
            self.assertTrue(self.dev.is_open("0x123"))
            self.assertEqual(self.dev.windows(), [])



class SwayTest(unittest.TestCase):
    def test_floating_xwayland_client_and_workspace(self):
        leaf = dict(id=42, type="floating_con", pid=7, name="Notes", focused=True,
                    window_properties={"class": "Editor"}, rect=dict(x=1, y=2, width=500, height=300))
        tree = dict(type="workspace", name="3", floating_nodes=[leaf])
        with patch.object(hypr, "sway_query", return_value=tree):
            dev = hypr.Sway()
            self.assertEqual(dev.active(), dict(id="42", pid=7, title="Notes", app="Editor"))
            row, = dev.windows()
            self.assertEqual(row["workspace"], "3")
            self.assertTrue(row["floating"])
            self.assertFalse(row["closeable"])

    def test_close_is_limited_to_a_visible_native_leaf(self):
        leaf = dict(id=42, type="con", pid=7, shell="xdg_shell", app_id="Editor", visible=True,
                    focused=True, rect=dict(x=1, y=2, width=500, height=300))
        dev = hypr.Sway()
        with patch.object(hypr, "run") as run, patch.object(hypr, "sway_query", return_value=leaf):
            dev.windows()
            with self.assertRaises(ValueError):
                dev.request_close("42] kill")
            leaf["shell"] = "xwayland"
            with self.assertRaises(ValueError):
                dev.request_close("42")
            leaf["shell"] = "xdg_shell"
            dev.windows()
            dev.request_close("42")
            run.assert_called_once_with("swaymsg", "-q", "[con_id=42] kill")
            leaf["visible"] = False
            self.assertTrue(dev.is_open("42"))
            self.assertFalse(dev.windows()[0]["closeable"])

    def test_focus_only_accepts_numeric_ids_and_checks_result(self):
        dev = hypr.Sway()
        with patch.object(hypr, "run") as run:
            with self.assertRaises(ValueError):
                dev.focus("42] focus")
            run.assert_not_called()
            dev.active = Mock(return_value={"id": "12"})
            with self.assertRaisesRegex(RuntimeError, "not confirmed"):
                dev.focus("42")
            run.assert_called_once_with("swaymsg", "-q", "[con_id=42] focus")


if __name__ == "__main__":
    unittest.main()
