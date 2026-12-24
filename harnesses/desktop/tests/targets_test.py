"""Replay the private driver protocol with a synthetic changing compositor."""
import json
from pathlib import Path
import runpy
import subprocess
import sys
import time
import unittest
from unittest.mock import Mock

LINUX = Path(__file__).resolve().parents[1] / "linux"
TARGETS = runpy.run_path(str(LINUX / "targets.py"))

# The first capture is black. After it a large region changes on every
# capture, while a corner stays unchanged. Session state never leaves this
# helper process and none of these methods can reach a real display.
DISPLAY = """
import contextlib
import io
from PIL import Image
class Hyprland:
    budget = contextlib.nullcontext
    calls = 0
    def __init__(self, **kwargs): pass
    def capture(self):
        im = Image.new("RGB", (320, 240))
        if self.calls % 2:
            im.paste("white", (120, 90, 285, 200))
        self.calls += 1
        data = io.BytesIO()
        im.save(data, "PNG")
        return data.getvalue()

    def active(self):
        return dict(id="0x1", pid=123, app="example", title="Example")
    def workspace(self): return "1"
    def windows(self): return [self.active()]
    def focus(self, ident): pass
    def chord(self, keys): pass
    def move(self, x, y): pass
    def button(self, name, down): pass
    def insert(self, text, **kwargs): pass
    def close(self): pass
"""


class Input(unittest.TestCase):
    def begin(self, *, field='("entry", "first")', display=DISPLAY, checks=True, auto=False,
              extra="", backend="hyprland", **policy):
        proc = subprocess.Popen([sys.executable, "-I", str(LINUX / "driver.py")],
                                stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
        self.proc = proc
        self.addCleanup(proc.stdout.close)
        self.addCleanup(proc.wait, timeout=5)
        self.addCleanup(proc.stdin.close)
        reader = """class Accessibility:
    def __init__(self, **kwargs): self.calls = 0
    def windows(self): return []
    def active(self): return None
    def focused_input(self, pid):
        self.calls += 1
        return """ + field + "\n" + extra
        self.send(dict(policy=dict(backend=backend, target_checks=checks, auto_observe=auto, **policy),
                       targets=(LINUX / "targets.py").read_text(), wlroots=display,
                       wayland=display + "\ndef Wayland(**kwargs): return Hyprland()",
                       x11=display.replace("class Hyprland:", "class X11:"),
                       accessibility=reader))

    def send(self, data):
        self.proc.stdin.write(json.dumps(data) + "\n")
        self.proc.stdin.flush()

    def call(self, cmd, expect="done", **args):
        self.send(dict(cmd=cmd, fresh=False, args=args))
        result = json.loads(self.proc.stdout.readline())
        self.assertEqual(result["reason"], expect, result.get("detail"))
        return result.get("facts")

    def shot(self):
        return self.call("screenshot")["frame"]

    def simulate_wait(self, transitions, elements=(), **options):
        # Keep the real AT-SPI event loop but control focus and title changes.
        self.begin(**options, extra="""
    class Transition(RuntimeError): pass
    def look(self, terminal_text=False):
        if len(self.steps) > 1:
            step = self.steps.pop(0)
        else:
            step = self.steps[0]
        if not step:
            raise self.Transition()
        self.observed_window, title, *tail = step
        info = dict(window=self.observed_window, title=title, app="test", elements=""" + repr(elements) + """)
        if terminal_text and tail:
            info['terminal_text'] = tail[0]
        return info
    steps = """ + repr(transitions) + """
import gi
gi.require_version("Atspi", "2.0")
from gi.repository import Atspi
Atspi.init()
""")

    def test_wait_tolerates_missing_focus_and_title_change(self):
        self.simulate_wait([None, ("one", "Loading"), ("one", "Ready")])
        self.assertEqual(self.call("wait", text="Ready", timeout=300)["title"], "Ready")

    def test_wait_for_change_uses_last_observation(self):
        self.simulate_wait([("one", "Shell", "old"), ("one", "Shell", "new")], terminal_text=True)
        self.assertEqual(self.call("look")["terminal_text"], "old")
        self.assertEqual(self.call("wait", timeout=100)["terminal_text"], "new")

    def test_wait_matches_enabled_terminal_text(self):
        self.simulate_wait([("one", "Shell", "Build finished")], terminal_text=True)
        self.assertEqual(self.call("wait", text="finished")["terminal_text"], "Build finished")

    def test_images_disabled_also_excludes_terminal_output(self):
        self.simulate_wait([("one", "Shell", "private")], terminal_text=True, no_images=True)
        self.assertNotIn("terminal_text", self.call("look"))

    def test_wait_detects_real_window_changes(self):
        self.simulate_wait([("one", "Loading"), ("two", "Ready")])
        self.call("wait", "changed", text="Ready", timeout=60)

    def test_wait_expires_without_stale_elements_after_losing_focus(self):
        self.simulate_wait([("one", "Loading"), None])
        self.assertIsNone(self.call("wait", "bound", text="Ready", timeout=60))

    def test_new_dialog_before_wait_returns_frame_without_accessibility(self):
        display = DISPLAY.replace('return dict(id="0x1"', 'self.reads = getattr(self, "reads", 0) + 1\n'
                                  '        return dict(id="0x1" if self.reads <= 2 else "0x2"')
        self.simulate_wait([None], display=display, auto=True, field="None")
        self.call("state")
        result = self.call("wait", "changed", text="Article", timeout=1500)
        self.assertEqual(result["focused"], "0x2")
        self.assertIn("frame", result)

    def test_native_title_does_not_require_accessible_focus(self):
        self.simulate_wait([None], auto=True)
        result = self.call("wait", text="Example", timeout=500)
        self.assertIn("frame", result)

    def test_wait_cap_and_no_false_positive_for_spelling_difference(self):
        self.simulate_wait([("one", "OpenMedia")], auto=True, wait_limit_ms=150)
        start = time.monotonic()
        result = self.call("wait", "bound", text="Open Media", timeout=5000)
        self.assertLess(time.monotonic() - start, 2)
        self.assertIn("frame", result)

    def test_no_images_wait_does_not_read_an_unrestricted_title(self):
        self.simulate_wait([None], auto=True, no_images=True)
        self.assertIsNone(self.call("wait", "bound", text="Example", timeout=50))

    def test_terminal_wait_matches_labels_but_skips_polling_for_output(self):
        terminal = dict(role="terminal", name="Terminal", focused=True, id="e1")
        self.simulate_wait([("one", "Shell"), ("one", "Shell"), ("one", "Ready")],
                           elements=[terminal], auto=True)
        self.assertEqual(self.call("wait", text="Terminal")["title"], "Shell")
        self.assertIn("frame", self.call("wait", "bound", text="Ready"))

    def test_mutter_terminal_wait_returns_a_frame_before_the_next_scan(self):
        terminal = dict(role="terminal", name="Terminal", focused=True, id="e1")
        self.simulate_wait([("one", "Shell"), ("one", "Ready")], elements=[terminal],
                           backend="mutter-test", auto=True)
        self.assertIn("frame", self.call("wait", "bound", text="Ready", timeout=500))

    def test_unfocused_terminal_does_not_interrupt_a_label_wait(self):
        terminal = dict(role="terminal", name="Terminal", focused=False, id="e1")
        self.simulate_wait([("one", "Shell"), ("one", "Ready")], elements=[terminal], auto=True)
        self.assertEqual(self.call("wait", text="Ready")["title"], "Ready")

    def test_missing_browser_tree_falls_back_to_screen(self):
        self.begin(auto=True, extra="""
    class Transition(RuntimeError): pass
    def browser(self, **kwargs): raise RuntimeError("no document")
""")
        result = self.call("browser_state", "bound")
        self.assertIn("frame", result)
        self.assertNotIn("url", result)

    def test_new_lease_forgets_the_previous_frame(self):
        self.begin(auto=True)
        token = self.shot()
        self.send(dict(cmd="page", fresh=True, args=dict(frame=token, direction="down")))
        result = json.loads(self.proc.stdout.readline())
        self.assertEqual(result["reason"], "changed")
        self.assertIs(result["facts"]["input_sent"], False)
        self.assertNotEqual(result["facts"]["frame"], token)

    def test_changed_reply_drops_window_ids_if_focus_moves_during_capture(self):
        display = DISPLAY.replace('return dict(id="0x1"', 'self.reads = getattr(self, "reads", 0) + 1\n'
                                  '        return dict(id="0x1" if self.reads <= 2 else "0x2"')
        self.begin(display=display, auto=True)
        facts = self.call("page", "changed", frame="invented", direction="down")
        self.assertIs(facts["input_sent"], False)
        self.assertIn("frame", facts)
        self.assertNotIn("focused", facts)
        self.assertNotIn("windows", facts)
        self.assertTrue(facts["settling"])

    def test_focus_change_while_listing_drops_ids(self):
        self.begin(auto=True, display=DISPLAY + """
    def windows(self):
        return [dict(self.active(), active=False), dict(self.active(), id="old", active=True)]
""")
        self.assertEqual(self.call("state"), {"settling": True})
        facts = self.call("key", "changed", frame="invented", key="ctrl+l")
        self.assertTrue(facts["settling"])
        self.assertNotIn("focused", facts)
        self.assertNotIn("windows", facts)

    def test_same_window_with_new_title_invalidates_listing(self):
        self.begin(display=DISPLAY + """
    def windows(self): return [dict(self.active(), title="Previous")]
""")
        self.assertEqual(self.call("state"), {"settling": True})

    def test_page_uses_one_frame_and_rejects_reuse(self):
        display = DISPLAY.replace("if self.calls % 2:", "if False:").replace(
            "def chord(self, keys): pass", 'def chord(self, keys): assert keys == ["Page_Down"]')
        self.begin(display=display, field="None", auto=True, extra="""
    def browser(self, read_text=False):
        assert read_text
        return dict(document_text="next paragraph")
""")
        token = self.shot()
        self.assertRegex(token, r"^f[0-9]{9}$")
        result = self.call("page", frame=token, direction="down")
        self.assertEqual(result["document_text"], "next paragraph")
        self.assertNotEqual(result["frame"], token)
        retry = self.call("page", "changed", frame=token, direction="down")
        self.assertIs(retry["input_sent"], False)

    def test_page_refuses_text_input_and_terminal(self):
        for role in ("entry", "terminal"):
            self.begin(field=repr((role, "id")))
            self.call("page", "refused", frame=self.shot(), direction="up")

    def test_media_observes_focus_and_does_not_toggle_twice(self):
        self.begin(extra="""
    action = "play"
    def browser(self, read_text=False):
        return dict(elements=[], playback=dict(action=self.action, element="button", player="player"))
    def activate(self, ident, playback=None):
        assert ident == "button" and playback["action"] == self.action == "play"
        self.action = "pause"
""")
        window = self.call("browser_state")["focused"]
        self.call("media", "refused", window="0x2", action="play")
        self.assertEqual(self.call("media", window=window, action="play")["available_action"], "pause")
        self.assertIs(self.call("media", window=window, action="play")["input_sent"], False)

    def test_media_refuses_replaced_player_between_observation_and_action(self):
        self.begin(extra="""
    player = "first"
    def browser(self, read_text=False):
        control = dict(player=self.player, action="play", element="button")
        self.player = "second"
        return dict(elements=[], playback=control)
    def activate(self, *args, **kwargs): raise AssertionError("pressed stale player")
""")
        window = self.call("browser_state")["focused"]
        self.call("state")
        self.call("media", "refused", window=window, action="play")

    def test_media_refuses_restricted_sessions(self):
        for policy in [dict(no_images=True), dict(read_only=True), dict(checks=False)]:
            self.begin(**policy)
            self.call("state")
            self.call("media", "refused", window="0x1", action="play")

    def test_media_requires_browser_observation_after_navigation(self):
        for auto in (False, True):
            self.begin(auto=auto, extra="""
    page = "first"
    def browser(self, read_text=False):
        control = dict(player=self.page, action="play", element="button")
        return dict(url="https://example.org/" + self.page, elements=[dict(id="link")], playback=control)
    def activate(self, ident, playback=None):
        assert ident == "link", "pressed an unobserved player"
        self.page = "second"
""")
            self.call("state")
            self.call("media", "refused", window="0x1", action="play")
            window = self.call("browser_state")["focused"]
            self.call("activate", element="link")
            self.call("state")
            self.call("media", "refused", window=window, action="play")

    def test_media_refuses_reused_player_after_url_change(self):
        self.begin(extra="""
    page = "first"
    def browser(self, read_text=False):
        url = "https://example.org/" + self.page
        self.page = "second"
        return dict(elements=[], url=url, playback=dict(player="same", action="play", element="button"))
    def activate(self, *args, **kwargs): raise AssertionError("pressed stale player")
""")
        window = self.call("browser_state")["focused"]
        self.call("state")
        self.call("media", "refused", window=window, action="play")

    def test_lone_surrogate_in_window_title_does_not_break_the_next_request(self):
        self.begin(display=DISPLAY.replace('title="Example"', r'title="ok試験\ud800"'))
        title = self.call("state")["windows"][0]["title"]
        self.assertEqual(title, "ok試験?")
        self.assertEqual(self.call("state")["focused"], "0x1")

    def test_focus_returns_a_new_usable_frame(self):
        self.begin(auto=True)
        old = self.shot()
        self.call("state")
        frame = self.call("focus", window="0x1")["frame"]
        result = self.call("key", "changed", key="Return", frame=old)
        self.assertIs(result["input_sent"], False)
        self.assertNotEqual(result["frame"], frame)
        self.call("key", key="Return", frame=result["frame"])

    def test_common_key_names_reach_every_backend_as_xkb_names(self):
        chords = {"Enter": ["Return"], "ArrowDown": ["Down"], "PageDown": ["Page_Down"], "F5": ["F5"],
                  "Control+A": ["Control_L", "a"], "A": ["Shift_L", "a"], "cmd+-": ["Super_L", "minus"]}
        for name, keys in chords.items():
            self.begin(display=DISPLAY.replace("if self.calls % 2:", "if False:").replace(
                "def chord(self, keys): pass", f"def chord(self, keys): assert keys == {keys}"))
            self.call("key", key=name, frame=self.shot())

    def test_a_request_refused_before_input_keeps_its_frame(self):
        self.begin(auto=True, display=DISPLAY.replace("if self.calls % 2:", "if False:"))
        token = self.shot()
        self.call("key", "refused", key="ctrl+?", frame=token)
        self.call("click", "refused", x=9999, y=1, frame=token)
        self.call("key", key="ctrl+s", frame=token)

    def test_a_refusal_after_the_press_is_an_error_that_says_so(self):
        # As when the screen shrinks under a drag.
        self.begin(display=DISPLAY.replace("def move(self, x, y): pass", """def move(self, x, y):
        if self.down: raise ValueError("pointer outside screen")""").replace(
            "def button(self, name, down): pass", "def button(self, name, down): self.down = down").replace(
            "    calls = 0", "    calls = 0\n    down = False"))
        self.call("drag", "error", x=5, y=5, to_x=9, to_y=9, frame=self.shot())
        self.call("click", x=5, y=5, frame=self.shot())

    def test_chord_consumes_the_frame(self):
        self.begin(display=DISPLAY.replace("if self.calls % 2:", "if False:"))
        token = self.shot()
        self.call("key", key="primary+l", frame=token)
        self.call("key", "refused", key="primary+l", frame=token)

    def test_chord_checks_pixels_even_in_the_same_field(self):
        self.begin(auto=True)
        result = self.call("key", "changed", key="ctrl+w", frame=self.shot())
        self.assertIs(result["input_sent"], False)

    def test_chord_checks_the_focused_field_on_an_unchanged_screen(self):
        self.begin(field='("entry", self.calls > 2)', display=DISPLAY.replace("if self.calls % 2:", "if False:"))
        self.call("key", "refused", key="ctrl+Return", frame=self.shot())

    def test_chord_checks_the_title_within_the_same_window(self):
        stable = DISPLAY.replace("if self.calls % 2:", "if False:")
        self.begin(display=stable.replace('title="Example"', 'title=str(self.calls >= 2)'))
        self.call("key", "refused", key="alt+Left", frame=self.shot())

    def test_chord_requires_a_focused_client(self):
        stable = DISPLAY.replace("if self.calls % 2:", "if False:")
        self.begin(display=stable.replace('id="0x1"', 'id=""'))
        self.call("key", "refused", key="super+Return", frame=self.shot())

    def test_input_identity_and_pointer_region(self):
        self.begin()
        self.call("insert", frame=self.shot(), text="hello")
        self.call("click", frame=self.shot(), x=38, y=38)
        self.call("click", "refused", frame=self.shot(), x=155, y=124)

    def test_focus_change_during_capture_rejects_the_frame(self):
        self.begin(field='("entry", self.calls)')
        self.call("screenshot", "refused")

    def test_changed_field_blocks_typing(self):
        self.begin(field='("entry", self.calls > 2)')
        self.call("insert", "refused", frame=self.shot(), text="hello")

    def test_changed_field_returns_a_replacement_before_delivery(self):
        self.begin(field='("entry", self.calls > 2)', auto=True)
        result = self.call("insert", "changed", frame=self.shot(), text="hello")
        self.assertIs(result["input_sent"], False)
        self.assertIn("frame", result)

    def terminal(self, bounds, display=DISPLAY):
        self.begin(backend="x11", field='("terminal", "term")', auto=True, allow_motion=True,
                   display=display + "    def client_bounds(self, foreground): return " + bounds)

    def test_terminal_ignores_motion_outside_the_client(self):
        self.terminal("(10, 10, 110, 210)")
        shot = self.call("screenshot")
        self.assertEqual(shot["input_role"], "terminal")
        self.call("insert", frame=shot["frame"], text="hello", submit=True)

    def test_new_terminal_output_still_blocks_input(self):
        self.terminal("(10, 10, 310, 210)")
        result = self.call("insert", "changed", frame=self.shot(), text="hello", submit=True)
        self.assertIs(result["input_sent"], False)

    def test_blinking_terminal_caret_allows_typing(self):
        self.terminal("(10, 10, 310, 210)", DISPLAY.replace("285, 200", "130, 110"))
        self.call("insert", frame=self.shot(), text="hello")

    def test_short_prompt_under_the_global_motion_limit_blocks_typing(self):
        self.terminal("(10, 10, 310, 210)", DISPLAY.replace("285, 200", "150, 100"))
        self.call("insert", "changed", frame=self.shot(), text="hello")

    def test_unknown_field_rejects_a_short_prompt_before_submit(self):
        self.begin(field="None", allow_motion=True, auto=True, display=DISPLAY.replace("285, 200", "150, 100"))
        result = self.call("insert", "changed", frame=self.shot(), text="hello", submit=True)
        self.assertIs(result["input_sent"], False)

    def test_unknown_field_tolerates_a_blinking_caret(self):
        self.begin(field="None", allow_motion=True, display=DISPLAY.replace("285, 200", "130, 110"))
        self.call("key", frame=self.shot(), key="Return")

    def test_terminal_with_unknown_bounds_keeps_whole_screen_check(self):
        self.terminal("None")
        self.call("key", "changed", frame=self.shot(), key="Return")

    def test_wayland_terminal_blocks_a_short_new_prompt_without_client_bounds(self):
        self.begin(field='("terminal", "term")', auto=True, allow_motion=True,
                   display=DISPLAY.replace("285, 200", "150, 100"))
        result = self.call("insert", "changed", frame=self.shot(), text="hello", submit=True)
        self.assertFalse(result["input_sent"])

    def test_terminal_caret_allows_insert_with_observed_role_on_wlroots(self):
        display = DISPLAY.replace("285, 200", "130, 110").replace(
            "def insert(self, text, **kwargs): pass",
            'def insert(self, text, **kwargs): assert kwargs["role"] == "terminal"')
        self.begin(field='("terminal", "term")', allow_motion=True, display=display)
        self.call("insert", frame=self.shot(), text="hello")

    def test_moving_the_terminal_invalidates_the_frame(self):
        self.terminal("(10, self.calls // 2, 110, 200 + self.calls // 2)")
        self.call("key", "changed", frame=self.shot(), key="Return")

    def test_strict_visual_check_catches_one_blue_level(self):
        self.begin(field="None", display=DISPLAY.replace('"white"', '(0, 0, 1)'))
        self.call("key", "refused", frame=self.shot(), key="Return")

    def test_no_field_uses_visual_check(self):
        self.begin(field="None")
        self.call("insert", "refused", frame=self.shot(), text="hello")

    def test_default_still_checks_every_pixel(self):
        self.begin(checks=False)
        self.call("key", "refused", frame=self.shot(), key="primary+l")

    def window_set(self, **options):
        self.begin(display=DISPLAY + """
    clients = ["one", "two"]
    def active(self):
        return dict(id=self.clients[0] if self.clients else "", pid=123, app="example", title="Example")
    def windows(self):
        return [dict(self.active(), id=w, closeable=True, kind="normal") for w in self.clients]
    def request_close(self, ident): self.clients.remove(ident)
    def is_open(self, ident): return ident in self.clients
""", **options)

    def test_close_requires_observed_ids_and_returns_verified_state_without_images(self):
        self.window_set(auto=True)
        self.call("close", "refused", windows=["one"])
        self.call("state")
        self.call("close", "refused", windows=["one", "missing"])
        self.call("close", "refused", windows=["one", "one"])
        self.assertIn("frame", self.call("screenshot"))
        facts = self.call("close", windows=["two", "one"])
        self.assertEqual(facts["closed"], ["two", "one"])
        self.assertEqual(facts["windows"], [])
        self.assertNotIn("frame", facts)

    def test_read_only_cannot_close_a_window(self):
        self.window_set(read_only=True)
        self.assertFalse(self.call("state")["windows"][0]["closeable"])
        self.call("close", "refused", windows=["one"])


class CloseBatch(unittest.TestCase):
    def setUp(self):
        self.rows = {key: dict(id=key, title=key, app="app", pid=10, closeable=True, kind="normal")
                     for key in ("1", "2")}
        self.manager = Mock()
        self.manager.windows.return_value = list(self.rows.values())
        self.manager.is_open.return_value = False

    def close(self):
        return TARGETS["close_windows"](self.manager, self.rows, ["1", "2"])

    def test_preflight_rejects_reused_id_before_first_delivery(self):
        self.manager.windows.return_value[1] = dict(self.rows["2"], pid=11)
        with self.assertRaises(ValueError):
            self.close()
        self.manager.request_close.assert_not_called()

    def test_changed_second_window_stops_a_batch(self):
        self.manager.windows.side_effect = [list(self.rows.values()), [dict(self.rows["2"], title="changed")]]
        result = self.close()
        self.assertEqual(result, dict(closed=["1"], pending=[], skipped=["2"]))
        self.manager.request_close.assert_called_once_with("1")

    def test_pending_confirmation_stops_before_next_window(self):
        from unittest.mock import patch
        self.manager.is_open.return_value = True
        with patch("time.monotonic", side_effect=[0, 0, 0, 1]):
            result = self.close()
        self.assertEqual(result, dict(closed=[], pending=["1"], skipped=["2"]))
        self.manager.request_close.assert_called_once_with("1")

    def test_unconfirmed_delivery_is_never_retried(self):
        self.manager.request_close.side_effect = RuntimeError()
        result = self.close()
        self.assertEqual(result, dict(closed=[], pending=["1"], skipped=["2"], verification_failed=True))
        self.manager.request_close.assert_called_once_with("1")


class Settling(unittest.TestCase):
    def setUp(self):
        self.now = 0
        self.active = Mock(return_value={"id": "one", "title": "Ready"})
        self.pixels = Mock()
        self.settle = TARGETS["settle"]
        clock = Mock(monotonic=lambda: self.now, sleep=self.advance)
        patch = unittest.mock.patch.dict(self.settle.__globals__, time=clock)
        patch.start()
        self.addCleanup(patch.stop)

    def advance(self, delay):
        self.now += delay

    @staticmethod
    def image(near, far):
        from PIL import Image
        image = Image.new("RGB", (320, 240))
        image.putpixel((80, 90), (near, 0, 0))
        image.putpixel((280, 90), (far, 0, 0))
        return image

    def test_fading_popup_delays_observation_but_background_motion_does_not(self):
        self.pixels.side_effect = [self.image(value, i) for i, value in enumerate((200, 110, 0, 0))]
        self.assertTrue(self.settle("click", self.active, self.pixels, (80, 90)))
        self.assertEqual(self.pixels.call_count, 4)

    def test_page_waits_for_content_even_when_title_is_stable(self):
        from PIL import Image
        self.pixels.side_effect = [Image.new("RGB", (320, 240), color) for color in
                                   ("black", "gray", "white", "white")]
        self.assertTrue(self.settle("page", self.active, self.pixels))
        self.assertEqual(self.pixels.call_count, 4)

    def test_continuous_motion_exhausts_the_polling_budget(self):
        self.pixels.side_effect = lambda: self.image(self.pixels.call_count, 0)
        self.assertFalse(self.settle("scroll", self.active, self.pixels, (80, 90)))
        self.assertLess(self.now, .4)

    def test_launch_skips_the_old_window_and_waits_through_title_changes(self):
        old = {"id": "old"}
        ready = {"id": "new", "title": "Ready"}
        self.active.side_effect = [old, old, {"id": "new", "title": "Loading"}, ready, ready, ready]
        self.assertTrue(self.settle("launch", self.active, self.pixels, before=old))
        self.assertEqual(self.active.call_count, 6)
        self.pixels.assert_not_called()

    def test_key_waits_for_focus_to_return(self):
        self.active.side_effect = [None, None, {"id": ""}, {"id": ""}, {"id": "new"}, {"id": "new"}]
        self.assertTrue(self.settle("key", self.active, self.pixels))
        self.assertEqual(self.active.call_count, 6)

    def test_launch_never_confirms_the_previous_unchanged_window(self):
        self.assertFalse(self.settle("launch", self.active, self.pixels, before=self.active.return_value))
        self.assertLessEqual(self.now, .45)


class Navigation(unittest.TestCase):
    def setUp(self):
        self.entry = Mock()
        self.entry.get_supported_types.return_value = ["x-scheme-handler/https"]
        self.default = Mock(return_value="test.desktop")

    def navigate(self, url, **args):
        return TARGETS["navigate"]({"test.desktop": self.entry}, dict(url=url, **args), self.default)

    def test_default_and_explicit_apps(self):
        self.navigate("example.org/path?q=a&n=42", app="default")
        self.default.assert_called_once_with("https")
        self.entry.launch_uris.assert_called_once_with(["https://example.org/path?q=a&n=42"], None)
        self.navigate("https://example.com", app="test.desktop")
        self.default.assert_called_once()

    def watch(self, active, browser):
        self.entry.get_startup_wm_class.return_value = "TestBrowser"
        clock = Mock()
        clock.monotonic.side_effect = (i / 10 for i in range(100))
        watch = TARGETS["watch_browser"]
        with unittest.mock.patch.dict(watch.__globals__, time=clock):
            request = self.navigate("example.org", app="test.desktop")
            result = watch(self.entry, request, active, browser)
        self.entry.launch_uris.assert_called_once()
        self.default.assert_not_called()
        return result

    def test_ignore_the_other_browser_even_with_an_identical_title_and_url(self):
        other = dict(app="Other", id="one", title="News")
        target = dict(app="testbrowser", id="two", title="News")
        active = Mock(side_effect=[other] * 6 + [target] * 3)
        browser = Mock(return_value=dict(url="https://example.org/"))
        self.assertEqual(self.watch(active, browser), (target, "https://example.org/", False))
        browser.assert_called_once()

    def test_delayed_url_in_the_same_browser(self):
        target = dict(app="test", id="one", title="News")
        browser = Mock(side_effect=[RuntimeError(), dict(url="https://example.org/old"),
                                    dict(url="https://example.org/")])
        self.assertEqual(self.watch(lambda: target, browser), (target, "https://example.org/", False))

    def test_focus_change_during_accessibility_read_discards_the_url(self):
        target = dict(app="test", id="one", title="News")
        active = Mock(side_effect=[target, target] + [None] * 30)
        self.assertIsNone(self.watch(active, lambda: dict(url="https://example.org/")))

    def test_never_confirm_redirects_or_truncated_urls(self):
        same = TARGETS["same_url"]
        self.assertTrue(same("https://EXAMPLE.org:443", "https://example.org/"))
        for path in ["http://example.org/", "https://example.org/?q=1", "https://example.org/#story",
                     "https://example.org:4430", "https://example.org.invalid"]:
            self.assertFalse(same("https://example.org", path))
        long = "https://example.org/" + "x" * 2048
        self.assertFalse(same(long, long[:2048]))

    def test_refuse_non_web_uris_and_unregistered_apps(self):
        for url in ["file:///etc/hosts", "javascript:void(0)", "--flag", "example.org\n",
                    "https://user:pass@example.org/", "https://a:99999", "http://example.org"]:
            with self.subTest(url=url), self.assertRaises(ValueError):
                self.navigate(url, app="default")
        with self.assertRaises(ValueError):
            self.navigate("example.org", app="other.desktop")
        self.entry.launch_uris.assert_not_called()


if __name__ == "__main__":
    unittest.main()
