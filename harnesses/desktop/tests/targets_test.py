"""Replay the private driver protocol with a synthetic changing compositor."""
import json
import os
from pathlib import Path
import runpy
import socket
import subprocess
import sys
import tempfile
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
    def layers(self): return []
    @staticmethod
    def same_layers(before, now, points): return before == now
    def above(self): return []
    def windows(self): return [self.active()]
    def focus(self, ident): pass
    def chord(self, keys, *, target, verify): verify()
    def move(self, x, y): pass
    def button(self, name, down): pass
    def insert(self, text, **kwargs): pass
    def close(self): pass
"""

# Something opens above the window between the picture and the input.
OPENS = DISPLAY.replace("def above(self): return []", """asked = 0
    def above(self):
        self.asked += 1
        return [self.asked > 1]""")

PORTAL = """
    def status(self): return dict(remember=self.remember)
    def notes(self): return dict(consent_error="unsaved") if self.remember else {}
def Wayland(private, read_only, remember):
    Hyprland.remember = remember
    return Hyprland()
"""


class Input(unittest.TestCase):
    def begin(self, *, field='("entry", "first")', display=DISPLAY,
              extra="", backend="hyprland", **policy):
        wire, its = socket.socketpair()
        gone, self.tell = os.pipe()
        proc = subprocess.Popen([sys.executable, "-I", str(LINUX / "driver.py")], stdin=its, stdout=gone)
        its.close()
        os.close(gone)
        self.wire = wire.makefile("rw")
        self.addCleanup(os.close, self.tell)
        self.addCleanup(self.wire.close)
        self.addCleanup(wire.close)
        self.addCleanup(proc.wait, timeout=5)
        self.addCleanup(wire.shutdown, socket.SHUT_WR)
        reader = """class Accessibility:
    class Transition(RuntimeError): pass
    control = missed = None
    def __init__(self, **kwargs): self.calls = 0
    def windows(self): return []
    def active(self): return None
    def look(self, terminal_text=False): raise RuntimeError("no tree")
    def enabled(self): return True
    def terminal_screen(self): return None
    def focused_input(self, pid=None, **window):
        self.calls += 1
        return """ + field + "\n" + extra
        self.send(dict(policy=dict(backend=backend, **policy),
                       targets=(LINUX / "targets.py").read_text(), wlroots=display,
                       wayland=display.replace("def insert(self, text, **kwargs): pass",
                                               "def insert(self, text, validate, **kwargs): validate()") + PORTAL,
                       x11=display.replace("class Hyprland:", "class X11:"),
                       accessibility=reader))

    def send(self, data):
        self.wire.write(json.dumps(data) + "\n")
        self.wire.flush()

    def call(self, cmd, expect="done", **args):
        self.send(dict(cmd=cmd, fresh=False, args=args))
        result = json.loads(self.wire.readline())
        self.assertEqual(result["reason"], expect, result.get("detail"))
        return result.get("facts")

    def shot(self):
        return self.call("screenshot")["frame"]

    def test_nothing_is_sent_and_no_wait_goes_on_once_nobody_waits_for_it(self):
        self.simulate_wait([None])
        shot = self.shot()
        os.write(self.tell, b"0")
        self.call("key", "refused", frame=shot, key="a")
        started = time.monotonic()
        self.call("wait", "bound", timeout=5000)
        self.assertLess(time.monotonic() - started, 1)

    def test_a_second_click_is_withheld_once_nobody_waits(self):
        folder = self.enterContext(tempfile.TemporaryDirectory())
        self.begin(display=DISPLAY.replace("def button(self, name, down): pass", f"""def button(self, name, down):
        import os, time
        os.mkdir("{folder}/" + ("down" if down else "up"))  # Fails the second time.
        if not down:
            time.sleep(.3)"""))
        self.send(dict(cmd="click", fresh=False, args=dict(frame=self.shot(), x=10, y=10, double=True)))
        deadline = time.monotonic() + 5
        while not os.path.exists(folder + "/up"):
            self.assertLess(time.monotonic(), deadline)
            time.sleep(.01)
        os.rmdir(folder + "/down")
        os.write(self.tell, b"0")
        reply = json.loads(self.wire.readline())
        self.assertIn("partly sent", reply["detail"])
        self.assertFalse(os.path.exists(folder + "/down"))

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
        self.simulate_wait([("one", "Shell", "old"), ("one", "Shell", "new")])
        self.assertEqual(self.call("look")["terminal_text"], "old")
        self.assertIn("frame", self.call("wait", timeout=100))

    def test_wait_matches_terminal_text(self):
        self.simulate_wait([("one", "Shell", "Build finished")])
        self.assertIn("frame", self.call("wait", text="finished"))

    def test_images_disabled_also_excludes_terminal_output(self):
        self.simulate_wait([("one", "Shell", "private")], no_images=True)
        self.assertNotIn("terminal_text", self.call("look"))

    def test_wait_detects_real_window_changes(self):
        self.simulate_wait([("one", "Loading"), ("two", "Ready")])
        self.call("wait", "changed", text="Ready", timeout=60)

    def test_wait_expires_without_stale_elements_after_losing_focus(self):
        self.simulate_wait([("one", "Loading"), None])
        self.assertNotIn("elements", self.call("wait", "bound", text="Ready", timeout=60))

    def test_new_dialog_before_wait_returns_frame_without_accessibility(self):
        display = DISPLAY.replace('return dict(id="0x1"', 'self.reads = getattr(self, "reads", 0) + 1\n'
                                  '        return dict(id="0x1" if self.reads <= 2 else "0x2"')
        self.simulate_wait([None], display=display, field="None")
        self.call("state")
        result = self.call("wait", "changed", text="Article", timeout=1500)
        self.assertEqual(result["focused"], "0x2")
        self.assertIn("frame", result)

    def test_native_title_does_not_require_accessible_focus(self):
        self.simulate_wait([None])
        result = self.call("wait", text="Example", timeout=500)
        self.assertIn("frame", result)

    def test_wait_cap_and_no_false_positive_for_spelling_difference(self):
        self.simulate_wait([("one", "OpenMedia")], wait_limit_ms=150)
        start = time.monotonic()
        result = self.call("wait", "bound", text="Open Media", timeout=5000)
        self.assertLess(time.monotonic() - start, 2)
        self.assertIn("frame", result)

    def test_no_images_wait_does_not_read_an_unrestricted_title(self):
        self.simulate_wait([None], no_images=True)
        self.assertIsNone(self.call("wait", "bound", text="Example", timeout=50))

    def test_terminal_wait_matches_labels_but_skips_polling_for_output(self):
        terminal = dict(role="terminal", name="Terminal", focused=True, id="e1")
        self.simulate_wait([("one", "Shell"), ("one", "Shell"), ("one", "Ready")],
                           elements=[terminal])
        self.assertEqual(self.call("wait", text="Terminal")["title"], "Shell")
        self.assertIn("frame", self.call("wait", "bound", text="Ready"))

    def test_mutter_terminal_wait_returns_a_frame_before_the_next_scan(self):
        terminal = dict(role="terminal", name="Terminal", focused=True, id="e1")
        self.simulate_wait([("one", "Shell"), ("one", "Ready")], elements=[terminal],
                           backend="mutter-test")
        self.assertIn("frame", self.call("wait", "bound", text="Ready", timeout=500))

    def test_a_dialog_already_told_of_does_not_end_the_next_wait(self):
        self.begin(extra="""
    class Transition(RuntimeError): pass
    observed_window = "one"
    def look(self, terminal_text=False):
        return dict(window="one", title="Saving", app="test", elements=[], dialog=True)
""")
        self.call("wait", "changed", text="Never", timeout=300)
        self.call("wait", "bound", text="Never", timeout=300)

    def test_unfocused_terminal_does_not_interrupt_a_label_wait(self):
        terminal = dict(role="terminal", name="Terminal", focused=False, id="e1")
        self.simulate_wait([("one", "Shell"), ("one", "Ready")], elements=[terminal])
        self.assertEqual(self.call("wait", text="Ready")["title"], "Ready")

    def test_missing_browser_tree_falls_back_to_screen(self):
        self.begin(extra="""
    class Transition(RuntimeError): pass
    def browser(self, **kwargs): raise RuntimeError("no document")
""")
        result = self.call("browser_state", "bound")
        self.assertIn("frame", result)
        self.assertNotIn("url", result)

    def test_new_lease_forgets_the_previous_frame(self):
        self.begin()
        token = self.shot()
        self.send(dict(cmd="page", fresh=True, args=dict(frame=token, direction="down")))
        result = json.loads(self.wire.readline())
        self.assertEqual(result["reason"], "changed")
        self.assertIs(result["facts"]["input_sent"], False)
        self.assertNotEqual(result["facts"]["frame"], token)

    def test_changed_reply_drops_window_ids_if_focus_moves_during_capture(self):
        display = DISPLAY.replace('return dict(id="0x1"', 'self.reads = getattr(self, "reads", 0) + 1\n'
                                  '        return dict(id="0x1" if self.reads <= 2 else "0x2"')
        self.begin(display=display)
        facts = self.call("page", "changed", frame="invented", direction="down")
        self.assertIs(facts["input_sent"], False)
        self.assertIn("frame", facts)
        self.assertNotIn("focused", facts)
        self.assertNotIn("windows", facts)
        self.assertTrue(facts["settling"])

    def test_focus_change_while_listing_drops_ids(self):
        self.begin(display=DISPLAY + """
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
            "target, verify): verify()", 'target, verify): assert keys == ["Page_Down"]')
        self.begin(display=display, field="None", extra="""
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

    def test_lone_surrogate_in_window_title_does_not_break_the_next_request(self):
        self.begin(display=DISPLAY.replace('title="Example"', r'title="ok試験\ud800"'))
        title = self.call("state")["windows"][0]["title"]
        self.assertEqual(title, "ok試験?")
        self.assertEqual(self.call("state")["focused"], "0x1")

    def test_focus_returns_a_new_usable_frame(self):
        self.begin()
        old = self.shot()
        self.call("state")
        frame = self.call("focus", window="0x1")["frame"]
        result = self.call("key", "changed", key="a", frame=old)
        self.assertIs(result["input_sent"], False)
        self.assertNotEqual(result["frame"], frame)
        self.call("key", key="a", frame=result["frame"])

    def test_a_key_or_return_in_the_same_field_checks_the_whole_screen(self):
        self.begin()
        for key in ("Return", "ctrl+w"):
            result = self.call("key", "changed", key=key, frame=self.shot())
            self.assertIs(result["input_sent"], False)
        self.call("insert", "changed", text="yes", submit=True, frame=self.shot())

    def test_a_click_checks_sixteen_pixels_around_it(self):
        # The change starts at 120, 90.
        self.begin()
        self.call("click", frame=self.shot(), x=103, y=100)
        self.begin()
        self.call("click", "changed", frame=self.shot(), x=104, y=100)

    def test_a_caret_beside_a_click_is_no_change_but_a_button_is(self):
        for shape, expect in [((120, 90, 122, 108), "done"), ((120, 90, 126, 124), "done"),
                              ((120, 90, 132, 108), "changed"), ((120, 0, 122, 240), "changed")]:
            self.begin(display=DISPLAY.replace("(120, 90, 285, 200)", str(shape)))
            self.call("click", expect, frame=self.shot(), x=110, y=100)
        # What makes a 6 of a 5, a + of a -, and 5.0 of 50, then a letter as narrow as a caret, and a tint.
        for paint in ['im.paste("white", (120, 96, 121, 99))',
                      'im.paste("white", (120, 92, 121, 96)); im.paste("white", (120, 97, 121, 101))',
                      'im.paste("white", (120, 100, 122, 102))',
                      'im.paste("white", (120, 90, 121, 100)); im.paste("white", (124, 90, 125, 100))',
                      'im.paste((1, 1, 1), (100, 90, 140, 110))']:
            self.begin(display=DISPLAY.replace('im.paste("white", (120, 90, 285, 200))', paint))
            self.call("click", "changed", frame=self.shot(), x=110, y=100)

    def test_a_moving_screen_takes_input_and_the_answer_says_so(self):
        self.begin(moving_screen=True)
        self.assertNotIn("target_changed", self.call("click", frame=self.shot(), x=10, y=10))
        for cmd, args in [("click", dict(x=155, y=124)), ("key", dict(key="Return")), ("key", dict(key="ctrl+l")),
                          ("insert", dict(text="hello", submit=True))]:
            # Nothing but pixels tells a terminal's next question.
            self.begin(moving_screen=True, field='("terminal", "term")')
            self.assertIs(self.call(cmd, frame=self.shot(), **args)["target_changed"], True, cmd)

    def test_a_moving_screen_may_rename_its_window(self):
        titled = DISPLAY.replace('title="Example"', 'title=str(self.calls > 1)')
        self.begin(display=titled)
        self.call("click", "changed", frame=self.shot(), x=10, y=10)
        self.begin(display=titled, moving_screen=True)
        self.call("click", frame=self.shot(), x=10, y=10)
        self.call("insert", frame=self.shot(), text="hello", submit=True)

    def test_a_moving_screen_still_needs_the_same_target(self):
        still = DISPLAY.replace("if self.calls % 2:", "if False:")
        for display in [DISPLAY.replace('id="0x1"', 'id=hex(1 + (self.calls > 1))'),
                        still.replace("def layers(self): return []", "def layers(self): return self.calls"),
                        DISPLAY.replace('(320, 240)', '(320 + self.calls, 240)'),
                        DISPLAY.replace('id="0x1"', 'id=""')]:
            self.begin(display=display, moving_screen=True)
            self.call("click", "changed", frame=self.shot(), x=155, y=124)
        # A launcher or a menu can have the keyboard while the window under it stays the one in front.
        for cmd, args in [("click", dict(x=155, y=124)), ("key", dict(key="Return")),
                          ("insert", dict(text="hello", submit=True))]:
            self.begin(display=OPENS, moving_screen=True)
            self.call(cmd, "changed", frame=self.shot(), **args)
        self.begin(field='("entry", self.calls > 2)', moving_screen=True)
        self.call("insert", "changed", frame=self.shot(), text="hello")

    def test_what_passes_on_a_still_screen_passes_on_a_moving_one(self):
        passed = []
        for backend in ("hyprland", "x11"):
            for display in [DISPLAY, OPENS, OPENS.replace("if self.calls % 2:", "if False:"),
                            DISPLAY.replace("(320, 240)", "(320 + self.calls, 240)"),
                            DISPLAY.replace('title="Example"', "title=str(self.calls > 1)"),
                            DISPLAY.replace("def layers(self): return []", "def layers(self): return self.calls")]:
                for cmd, args in [("click", dict(x=10, y=10)), ("click", dict(x=155, y=124)), ("key", dict(key="a")),
                                  ("key", dict(key="Return")), ("insert", dict(text="hello"))]:
                    reasons = []
                    for moving in (False, True):
                        self.begin(display=display, backend=backend, moving_screen=moving)
                        self.send(dict(cmd=cmd, fresh=False, args=dict(args, frame=self.shot())))
                        reasons.append(json.loads(self.wire.readline())["reason"])
                    if reasons[0] == "done":
                        passed.append(cmd)
                        self.assertEqual(reasons[1], "done", (backend, display, cmd, args))
        self.assertEqual(set(passed), {"click", "key", "insert"})

    def test_common_key_names_reach_every_backend_as_xkb_names(self):
        chords = {"Enter": ["Return"], "ArrowDown": ["Down"], "PageDown": ["Page_Down"], "F5": ["F5"],
                  "Control+A": ["Control_L", "a"], "A": ["Shift_L", "a"], "cmd+-": ["Super_L", "minus"]}
        for name, keys in chords.items():
            self.begin(display=DISPLAY.replace("if self.calls % 2:", "if False:").replace(
                "target, verify): verify()", f"target, verify): assert keys == {keys}"))
            self.call("key", key=name, frame=self.shot())

    def test_a_request_refused_before_input_keeps_its_frame(self):
        self.begin(display=DISPLAY.replace("if self.calls % 2:", "if False:"))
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
        self.call("key", "changed", key="primary+l", frame=token)

    def test_chord_checks_the_focused_field_on_an_unchanged_screen(self):
        self.begin(field='("entry", self.calls > 2)', display=DISPLAY.replace("if self.calls % 2:", "if False:"))
        self.call("key", "changed", key="ctrl+Return", frame=self.shot())

    def test_chord_checks_the_title_within_the_same_window(self):
        stable = DISPLAY.replace("if self.calls % 2:", "if False:")
        self.begin(display=stable.replace('title="Example"', 'title=str(self.calls >= 2)'))
        self.call("key", "changed", key="alt+Left", frame=self.shot())

    def test_chord_requires_a_focused_client(self):
        stable = DISPLAY.replace("if self.calls % 2:", "if False:")
        self.begin(display=stable.replace('id="0x1"', 'id=""'))
        self.call("key", "changed", key="super+Return", frame=self.shot())

    def test_input_identity_and_pointer_region(self):
        self.begin()
        self.call("insert", frame=self.shot(), text="hello")
        self.call("click", frame=self.shot(), x=38, y=38)
        self.call("click", "changed", frame=self.shot(), x=155, y=124)

    def test_focus_change_during_capture_rejects_the_frame(self):
        self.begin(field='("entry", self.calls)')
        self.call("screenshot", "refused")

    def test_changed_field_returns_a_replacement_before_delivery(self):
        self.begin(field='("entry", self.calls > 2)')
        result = self.call("insert", "changed", frame=self.shot(), text="hello")
        self.assertIs(result["input_sent"], False)
        self.assertIn("frame", result)

    def test_portal_insert_needs_the_window_and_field_of_the_picture(self):
        # The field is read before and after the picture, just before input, and during it.
        still = DISPLAY.replace("if self.calls % 2:", "if False:").replace(
            "def insert(self, text, **kwargs): pass",
            "def insert(self, text, validate, **kwargs): validate(); validate(continuing=True)")
        for field, window, expect in (('("entry", window["window"])', '"one"', "done"),
                                      ("None", '"one"', "refused"),
                                      ('("entry", "first")', "None", "refused"),
                                      ('("entry", self.calls > 2)', '"one"', "refused"),
                                      ('("entry", self.calls > 3)', '"one"', "refused"),
                                      ('("entry", "first")', '"one" if self.calls < 3 else "two"', "refused")):
            with self.subTest(field=field, window=window):
                self.begin(backend="wayland", display=still, field=field, extra=f"""
    def active(self): return ({window}) and dict(window={window}, title="Example", app="example")
""")
                self.call("insert", expect, frame=self.shot(), text="hello")

    def test_a_new_title_withholds_return_except_in_a_terminal(self):
        still = DISPLAY.replace("if self.calls % 2:", "if False:").replace(
            "def insert(self, text, **kwargs): pass",
            "def insert(self, text, submit, validate, **kwargs): validate(); validate(continuing=True, submit=submit)")
        # Focus is read twice for the picture, once before the line, and then before Return.
        title = """
    reads = 0
    def active(self):
        self.reads += 1
        return dict(window="one", title="Draft" if self.reads < 4 else "Draft*", app="example")
"""
        for role, submit, expect in (("entry", False, "done"), ("entry", True, "refused"), ("terminal", True, "done")):
            with self.subTest(role=role, submit=submit):
                self.begin(backend="wayland", display=still, field=repr((role, "first")), extra=title)
                self.call("insert", expect, frame=self.shot(), text="hello", submit=submit)

    def test_through_the_portal_only_a_key_that_moves_goes_while_something_else_on_the_screen_does(self):
        button, other = '"button"', '"button" if self.calls < 3 else "other"'
        entry, term = ("entry", "first"), ("terminal", "term")
        still = DISPLAY.replace("if self.calls % 2:", "if False:")
        # The control is asked for twice for the picture and once before input.
        for control, app, field, display, cmd, args, expect in (
                *((button, "example", None, DISPLAY, "key", dict(key=key), expect) for key, expect in (
                    ("Tab", "done"), ("PageDown", "done"), ("Return", "refused"), ("space", "refused"),
                    ("Delete", "refused"), ("BackSpace", "refused"), ("Down", "refused"), ("ctrl+w", "refused"),
                    ("shift+Tab", "refused"))),
                (button, "example", None, DISPLAY, "page", dict(direction="up"), "done"),
                (button, "example", None, still, "key", dict(key="Return"), "done"),
                (other, "example", None, still, "key", dict(key="Return"), "refused"),
                (other, "example", None, DISPLAY, "key", dict(key="Tab"), "refused"),
                ("None", "example", None, DISPLAY, "key", dict(key="Tab"), "refused"),
                (button, "gnome-shell", None, DISPLAY, "key", dict(key="Tab"), "refused"),
                ("None", "example", entry, DISPLAY, "key", dict(key="Tab"), "refused"),
                ("None", "example", entry, DISPLAY, "insert", dict(text="yes"), "refused"),
                ("None", "example", entry, still, "insert", dict(text="yes", submit=True), "done"),
                ("None", "example", term, DISPLAY, "insert", dict(text="yes", submit=True), "refused")):
            with self.subTest(control=control, app=app, field=field, still=display is still, cmd=cmd, **args):
                self.begin(backend="wayland", display=display, field=repr(field), extra=f"""
    control = property(lambda self: {control})
    def active(self): return dict(window="one", title="Example", app={app!r})
    def terminal_screen(self): return "$"
""")
                self.call(cmd, expect, frame=self.shot(), **args)

    def test_the_portal_sees_a_choice_that_moved_in_colour_only(self):
        # The text is the same, and so is the control.
        moved = DISPLAY.replace("if self.calls % 2:\n            im.paste(\"white\", (120, 90, 285, 200))",
                                "im.paste(\"blue\", (10, 20 * (1 + self.calls % 2), 200, 20 * (2 + self.calls % 2)))")
        self.assertNotEqual(moved, DISPLAY)
        for field in (("terminal", "term"), ("entry", "xterm"), None):
            with self.subTest(field=field):
                self.begin(backend="wayland", display=moved, field=repr(field), extra="""
    control = "menu"
    def active(self): return dict(window="one", title="Example", app="example")
    def terminal_screen(self): return "Erase sda?"
""")
                self.call("key", "refused", frame=self.shot(), key="Return")

    def test_a_line_that_finds_no_field_is_refused_with_the_reason(self):
        for missed, hint in ((None, "click a terminal"), ("a password field has the keyboard", "password")):
            self.begin(backend="wayland", field="None", extra=f"""
    def active(self): return dict(window="one", title="Example", app="example")
    def focused_input(self, **window): self.missed = {missed!r}
""")
            self.send(dict(cmd="insert", fresh=False, args=dict(text="yes", frame=self.shot())))
            self.assertIn(hint, json.loads(self.wire.readline())["detail"])

    def test_super_needs_no_readable_window_and_a_refusal_says_what_to_do(self):
        self.begin(backend="wayland", field="None", extra="    def enabled(self): return False\n")
        self.call("key", key="Super_L", frame=self.shot())
        for cmd, args, hint in (("key", dict(key="super+l"), "click"), ("key", dict(key="a"), "click"),
                                ("insert", dict(text="yes"), "accessibility is off"),
                                ("page", dict(direction="down"), "scroll")):
            self.send(dict(cmd=cmd, fresh=False, args=dict(args, frame=self.shot())))
            reply = json.loads(self.wire.readline())
            self.assertEqual(reply["reason"], "refused")
            self.assertIn(hint, reply["detail"])

    def test_a_portal_frame_names_the_window_with_the_keyboard_and_what_was_not_saved(self):
        self.begin(backend="wayland", remember_consent="/kept", extra="""
    def active(self): return dict(window="one", title="Notes", app="editor")
""")
        self.assertEqual(self.call("status")["remember"], "/kept")
        facts = self.call("screenshot")
        self.assertEqual((facts["focused_app"], facts["focused_title"], facts["consent_error"]),
                         ("editor", "Notes", "unsaved"))
        self.begin(backend="wayland")
        self.assertIsNone(self.call("screenshot")["focused_app"])

    def terminal(self, bounds, display=DISPLAY):
        self.begin(backend="x11", field='("terminal", "term")',
                   display=display + "    def client_bounds(self, foreground): return " + bounds)

    def test_terminal_ignores_motion_outside_the_client(self):
        self.terminal("(10, 10, 110, 210)")
        shot = self.call("screenshot")
        self.assertEqual(shot["input_role"], "terminal")
        self.call("insert", frame=shot["frame"], text="hello", submit=True)

    def test_blinking_terminal_caret_allows_typing(self):
        self.terminal("(10, 10, 310, 210)", DISPLAY.replace("285, 200", "130, 110"))
        self.call("insert", frame=self.shot(), text="hello")

    def test_short_prompt_under_the_global_motion_limit_blocks_typing(self):
        self.terminal("(10, 10, 310, 210)", DISPLAY.replace("285, 200", "150, 100"))
        self.call("insert", "changed", frame=self.shot(), text="hello")

    def test_a_letter_or_a_marker_the_size_of_a_caret_blocks_typing(self):
        # Two strokes of a glyph, with nothing between them.
        glyph = DISPLAY.replace('im.paste("white", (120, 90, 285, 200))',
                                'im.paste("white", (120, 90, 122, 100)); im.paste("white", (126, 90, 128, 100))')
        self.terminal("(10, 10, 310, 210)", glyph)
        self.call("key", "changed", frame=self.shot(), key="Return")

    def test_another_line_in_the_terminal_blocks_input_however_small_it_looks(self):
        self.begin(backend="x11", field='("terminal", "term")', display=DISPLAY.replace("if self.calls % 2:", "if False:")
                   + "    def client_bounds(self, foreground): return None\n", extra="""
    screens = iter(["Erase sda?", "Erase sdb?"])
    def terminal_screen(self): return next(self.screens, "Erase sdb?")
""")
        self.call("key", "changed", frame=self.shot(), key="Return")

    def test_another_window_under_the_pointer_blocks_a_click(self):
        self.begin(display=DISPLAY.replace("if self.calls % 2:", "if False:").replace(
            "def layers(self): return []", "def layers(self): return self.calls"))
        self.call("click", "changed", frame=self.shot(), x=5, y=5)

    def test_unknown_field_rejects_a_short_prompt_before_submit(self):
        self.begin(field="None", display=DISPLAY.replace("285, 200", "150, 100"))
        result = self.call("insert", "changed", frame=self.shot(), text="hello", submit=True)
        self.assertIs(result["input_sent"], False)

    def test_unknown_field_tolerates_a_blinking_caret(self):
        self.begin(field="None", display=DISPLAY.replace("285, 200", "130, 110"))
        self.call("key", frame=self.shot(), key="Return")

    def test_wayland_terminal_blocks_a_short_new_prompt_without_client_bounds(self):
        self.begin(field='("terminal", "term")',
                   display=DISPLAY.replace("285, 200", "150, 100"))
        result = self.call("insert", "changed", frame=self.shot(), text="hello", submit=True)
        self.assertFalse(result["input_sent"])

    def test_terminal_caret_allows_insert_with_observed_role_on_wlroots(self):
        display = DISPLAY.replace("285, 200", "130, 110").replace(
            "def insert(self, text, **kwargs): pass",
            'def insert(self, text, **kwargs): assert kwargs["role"] == "terminal"')
        self.begin(field='("terminal", "term")', display=display)
        self.call("insert", frame=self.shot(), text="hello")

    def test_moving_the_terminal_invalidates_the_frame(self):
        self.terminal("(10, self.calls // 2, 110, 200 + self.calls // 2)")
        self.call("key", "changed", frame=self.shot(), key="Return")

    def test_strict_visual_check_catches_one_blue_level(self):
        self.begin(field="None", display=DISPLAY.replace('"white"', '(0, 0, 1)'))
        self.call("key", "changed", frame=self.shot(), key="Return")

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
        self.window_set()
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

    def test_the_rest_of_a_batch_is_skipped_once_nobody_waits(self):
        result = TARGETS["close_windows"](self.manager, self.rows, ["1", "2"],
                                          lambda: self.manager.request_close.called)
        self.assertEqual(result["skipped"], ["2"])
        self.manager.request_close.assert_called_once_with("1")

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

    def test_a_file_goes_to_a_browser_where_the_policy_has_it(self):
        page = "file:///home/me/a%20page.html"
        entries, navigate = {"test.desktop": self.entry}, TARGETS["navigate"]
        navigate(entries, dict(url=page, app="default"), self.default, files=True)
        self.default.assert_called_once_with("https")
        self.entry.launch_uris.assert_called_once_with([page], None)
        for url in ["file://server/share", "file://me@/etc/hosts", "file:///a b", "file://", "file:etc", "/etc/hosts"]:
            with self.subTest(url=url), self.assertRaises(ValueError):
                navigate(entries, dict(url=url, app="default"), self.default, files=True)
        self.entry.get_supported_types.return_value = ["text/html", "application/x-shellscript"]
        with self.assertRaises(ValueError):
            navigate(entries, dict(url=page, app="test.desktop"), self.default, files=True)
        self.entry.launch_uris.assert_called_once()
        self.assertTrue(TARGETS["same_url"](page, page))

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
