"""Run inside the Docker fixture, with a private bus and an empty Mutter desktop."""

import json
import os
from pathlib import Path
import runpy
import subprocess
import sys
import time
import unittest
from unittest.mock import Mock, patch


def fixture():
    import gi
    gi.require_version("Gtk", "4.0")
    from gi.repository import Gtk, GLib

    Gtk.init()
    window = Gtk.Window(title="Accessibility fixture")
    box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
    entry = Gtk.Entry()
    state = Gtk.Label(label="Ready")
    entry.connect("changed", lambda field: state.set_label(
        "Updated" if field.get_text() == "試験" else "Changed"))
    button = Gtk.Button(label="First")
    button.connect("clicked", lambda b: b.set_label("Second"))
    disabled = Gtk.Button(label="Disabled", sensitive=False)
    slow = Gtk.Expander(label="Slow")
    slow.connect("notify::expanded", lambda e, _: (time.sleep(1), e.set_label("Pressed")))
    expand = Gtk.Button(label="Expand")

    def add_rows(_):
        for index in range(180):
            box.append(Gtk.Label(label=str(index)))

    expand.connect("clicked", add_rows)
    for widget in (entry, button, state, disabled, expand, slow, Gtk.PasswordEntry(text="secret-one"),
                   Gtk.Entry(text="secret-two", visibility=False)):
        box.append(widget)
    window.set_child(box)
    window.present()
    button.grab_focus()
    GLib.MainLoop().run()


class AccessibilityTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        app = subprocess.Popen([sys.executable, __file__, "fixture"])
        cls.addClassCleanup(app.wait, timeout=3)
        cls.addClassCleanup(app.terminate)
        path = Path(__file__).resolve().parents[1] / "linux/accessibility.py"
        cls.backend = runpy.run_path(str(path))["Accessibility"](headless=True)
        cls.wait_for("button", "First")

    @classmethod
    def wait_for(cls, role, name):
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline:
            try:
                for e in cls.backend.look()["elements"]:
                    if e["role"] == role and e["name"] == name:
                        return e["id"]
            except RuntimeError:
                pass
            time.sleep(.05)
        raise AssertionError(f"Missing {role} {name!r}")

    def test_activation_rejects_a_renamed_object_without_another_look(self):
        button = self.wait_for("button", "First")
        self.backend.activate(button)
        # Observe the change through a different client. The original client
        # must reject a stale reference even if no one asks it to refresh.
        client = type(self.backend)(headless=True)
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline:
            if any(e["name"] == "Second" for e in client.look()["elements"]):
                break
            time.sleep(.05)
        else:
            self.fail("activation was not delivered")
        with self.assertRaises(ValueError):
            self.backend.activate(button)

    def test_disabled_control_is_refused(self):
        with self.assertRaises(ValueError):
            self.backend.activate(self.wait_for("button", "Disabled"))

    def test_edit_targets_the_field_without_focus(self):
        self.backend.set_text(self.wait_for("text", ""), "試験")
        self.wait_for("label", "Updated")

    def test_password_and_hidden_entry_values_are_never_returned(self):
        view = self.backend.look(terminal_text=True)
        self.assertNotIn("secret-", json.dumps(view))
        password = next(e for e in view["elements"] if e["role"] == "password-text")
        with self.assertRaises(ValueError):
            self.backend.set_text(password["id"], "no")

    def test_a_late_answer_says_the_action_may_have_run(self):
        button = self.wait_for("button", "Slow")
        with self.assertRaisesRegex(RuntimeError, "may have been activated"):
            self.backend.activate(button)
        self.wait_for("button", "Pressed")

    def test_label_actions_are_not_implicit_clicks(self):
        label = next(e for e in self.backend.look()["elements"] if e["role"] == "label")
        with self.assertRaises(ValueError):
            self.backend.activate(label["id"])

    def test_full_reply_preserves_actions_after_a_complete_scan(self):
        self.backend.activate(self.wait_for("button", "Expand"))
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline:
            view = self.backend.look()
            if view.get("controls_clipped"):
                self.assertFalse(view["truncated"])
                self.assertEqual(len(view["elements"]), 128)
                self.assertTrue(any(e["activate"] for e in view["elements"]))
                return
            time.sleep(.05)
        self.fail("oversized tree did not report clipped controls")


class BrowserTest(unittest.TestCase):
    def setUp(self):
        path = Path(__file__).resolve().parents[1] / "linux/accessibility.py"
        module = runpy.run_path(str(path))
        self.state = module["_STATE"]
        self.atspi = module["Atspi"]
        self.reader = module["Accessibility"]()
        self.reader._do_action = lambda node, index: node.do_action(index)
        self.window = dict(app="Google Chrome", window="win", title="Documentation", _identity="stable")
        self.reader._current = lambda: (self.window.copy(), self.tree)

    def node(self, role, name="", *children, states=()):
        node = Mock()
        node.path = str(id(node))
        node.app.bus_name = ":1.10"
        node.get_name.return_value = name
        node.get_role.return_value.value_nick = role
        node.get_state_set.return_value.get_states.return_value = [
            self.state.SHOWING, self.state.SENSITIVE, *states]
        node.is_document.return_value = False
        node.is_editable_text.return_value = True
        node.is_action.return_value = role in ("page-tab", "link")
        node.get_n_actions.return_value = 1
        node.get_action_name.return_value = "click"
        node.get_child_count.return_value = len(children)
        node.get_child_at_index.side_effect = children.__getitem__
        return node

    def visible(self, role, name="", *children):
        node = self.node(role, name, *children)
        node.get_extents.return_value = Mock(x=0, y=0, width=400, height=200)
        node.is_action.return_value = role == "button"
        return node

    def test_browser_text_is_bounded_and_skips_fields_and_clipped_prose(self):
        para = self.visible("paragraph")
        para.get_character_count.return_value = 5000
        clipped = self.visible("paragraph")
        clipped.get_extents.return_value.y = 1
        editor = self.node("section", "", self.visible("paragraph"), states=[self.state.EDITABLE])
        doc = self.visible("document-web", "", clipped, editor, self.visible("password-text"),
                           self.visible("entry", "", self.visible("paragraph")), para)
        self.tree = self.visible("frame", "", doc)
        with patch.object(self.atspi.Text, "get_text", return_value="a" * 5000) as read:
            self.assertNotIn("document_text", self.reader.browser())
            read.assert_not_called()
            view = self.reader.browser(read_text=True)
            self.assertEqual((view["document_text"], view["text_clipped"]), ("a" * 4096, True))
            read.assert_called_once_with(para, 0, 4096)

    def test_a_paragraph_is_read_with_its_links_but_not_with_an_editor_in_it(self):
        para = self.visible("paragraph")
        para.get_character_count.return_value = 9
        inline = [self.node("link", "docs"), self.node("static", "", states=[self.state.EDITABLE])]
        para.get_link.side_effect = lambda i: Mock(get_object=lambda _: inline[i])
        for child in inline:
            child.get_character_count.return_value = 4
        texts = {id(para): "See \ufffc or \ufffc", id(inline[0]): "docs", id(inline[1]): "mine"}
        self.tree = self.visible("frame", "", self.visible("document-web", "", para))
        with patch.object(self.atspi.Text, "get_text", side_effect=lambda node, *_: texts[id(node)]):
            self.assertEqual(self.reader.browser(read_text=True)["document_text"], "See docs or …")

    def test_a_firefox_prompt_blocks_the_page_and_a_sidebar_does_not(self):
        ok = self.node("button", "OK")
        prompt = self.node("panel", "The page says:", ok)
        frame = self.node("internal-frame", "", self.node("document-web", "", self.node("link", "Buy")), prompt)
        prompt.get_parent.return_value = frame
        self.tree = self.node("frame", "", frame)
        for above, blocked in (("section", False), ("scroll-pane", True)):
            frame.get_parent.return_value = self.node(above)
            view = self.reader.browser()
            self.assertEqual((view.get("dialog", False), bool(view["elements"])), (blocked, not blocked))
        self.assertEqual([e["name"] for e in self.reader.look()["elements"]], ["The page says:", "OK"])

    def test_gtk3_check_boxes_and_selected_tabs_show_their_state(self):
        # GTK 3 reports CHECKED without ever reporting CHECKABLE.
        self.tree = self.node("frame", "", self.node("check-box", "On", states=[self.state.CHECKED]),
                              self.node("check-box", "Off"), self.node("page-tab", "Two", states=[self.state.SELECTED]))
        on, off, tab = self.reader.look()["elements"]
        self.assertEqual((on["checked"], off["checked"], tab["selected"]), (True, False, True))

    def test_a_session_without_images_gets_a_pages_controls_but_not_its_text(self):
        self.reader.page_text = False
        doc = self.node("document-web", "", self.node("heading", "Secret"), self.node("link", "Next"))
        self.tree = self.node("frame", "", self.node("label", "Toolbar"), doc)
        self.assertEqual([e["name"] for e in self.reader.look()["elements"]], ["Toolbar", "Next"])

    def test_what_an_editor_holds_is_not_read_as_controls(self):
        editor = self.node("section", "", self.node("heading", "secret"), states=[self.state.EDITABLE])
        self.tree = self.node("frame", "", editor)
        self.assertNotIn("secret", json.dumps(self.reader.look()))

    def test_a_child_that_does_not_answer_makes_the_scan_incomplete(self):
        lost = self.node("dialog", "Really delete?")
        lost.get_state_set.return_value.get_states.return_value = [self.state.DEFUNCT]
        self.tree = self.node("frame", "", self.node("link", "Delete"), lost)
        view = self.reader.look()
        self.assertTrue(view["truncated"])
        self.assertFalse(view["elements"][0]["activate"])

    def test_embedded_dialog_supersedes_the_page_but_look_can_act_on_the_dialog(self):
        send = self.visible("button", "Send")
        links = [self.node("link", str(i)) for i in range(128)]
        doc = self.visible("document-web", "", send, *links)
        self.tree = self.visible("frame", "", doc)
        ident = self.reader.browser()["elements"][0]["id"]
        cancel = self.visible("button", "Cancel")
        dialog = self.node("dialog", "Confirm", cancel, states=[self.state.MODAL])
        self.tree = self.visible("frame", "", doc, dialog)
        with self.assertRaisesRegex(ValueError, "stale"):
            self.reader.activate(ident)
        send.do_action.assert_not_called()
        self.assertEqual(self.reader.browser()["elements"], [])
        controls = self.reader.look()["elements"]
        self.assertNotIn("Send", [e["name"] for e in controls])
        self.reader.activate(next(e["id"] for e in controls if e["name"] == "Cancel"))
        cancel.do_action.assert_called_once_with(0)

    def test_navigation_invalidates_reused_document_controls(self):
        link = self.node("link", "Next")
        field = self.node("entry", "", states=[self.state.EDITABLE])
        doc = self.node("document-web", "", link, field)
        doc.is_document.return_value = True
        self.tree = self.node("frame", "", doc)
        for observe in (self.reader.browser, self.reader.look):
            doc.get_document_attribute_value.return_value = "https://example.org/one"
            controls = {e["role"]: e["id"] for e in observe()["elements"]}
            doc.get_document_attribute_value.return_value = "https://example.org/two"
            with self.assertRaisesRegex(ValueError, "stale"):
                self.reader.activate(controls["link"])
            with self.assertRaisesRegex(ValueError, "stale"):
                self.reader.set_text(controls["entry"], "text")
        link.do_action.assert_not_called()
        field.set_text_contents.assert_not_called()

    def test_large_complete_page_only_authorizes_returned_ids(self):
        first = self.node("link", "First")
        last = self.node("link", "Last")
        tab = self.node("page-tab", "Store")
        doc = self.node("document-web", "", last)
        self.tree = self.node("frame", "", tab, doc)
        old_id = self.reader.browser()["elements"][0]["id"]
        hidden = self.node("label")
        hidden.get_state_set.return_value.get_states.return_value = []
        links = [self.node("link", str(i)) for i in range(128)]
        children = [hidden] * 520 + [first, *links, last]
        doc.get_child_count.return_value = len(children)
        doc.get_child_at_index.side_effect = children.__getitem__
        with self.assertRaisesRegex(ValueError, "stale"):
            self.reader.activate(old_id)
        view = self.reader.browser()
        self.assertTrue(view["controls_clipped"])
        self.assertFalse(view["truncated"])
        self.assertEqual(len(view["elements"]) + len(view["tabs"]), 128)
        self.assertNotIn(old_id, [e["id"] for e in view["elements"]])
        with self.assertRaisesRegex(ValueError, "unknown"):
            self.reader.activate(old_id)
        self.reader.activate(view["elements"][0]["id"])
        first.do_action.assert_called_once_with(0)
        last.do_action.assert_not_called()

    def test_truncated_page_cannot_authorize_controls_before_an_unseen_modal(self):
        button = self.visible("button", "Buy now")
        field = self.node("entry", "", states=[self.state.EDITABLE])
        tab = self.node("page-tab", "Store")
        doc = self.node("document-web", "", button, field)
        self.tree = self.node("frame", "", tab, doc)
        hidden = self.node("label")
        hidden.get_state_set.return_value.get_states.return_value = []
        children = [button, field] + [hidden] * 2048
        children.append(self.node("dialog", "Confirm", states=[self.state.MODAL]))

        def show(count):
            doc.get_child_count.return_value = count
            doc.get_child_at_index.side_effect = children.__getitem__

        for observe in (self.reader.browser, self.reader.look):
            for target in (button, field):
                show(2)
                view = observe()
                action = "editable" if target is field else "activate"
                ident = next(e["id"] for e in view["elements"] if e[action] and e["role"] != "page-tab")
                show(len(children))
                with self.assertRaisesRegex(ValueError, "incomplete"):
                    if target is field:
                        self.reader.set_text(ident, "changed")
                    else:
                        self.reader.activate(ident)
            partial = observe()
            self.assertTrue(partial["truncated"])
            self.assertTrue(partial["elements"])
            self.assertFalse(any(e["activate"] or e["editable"] for e in partial["elements"]))
            self.assertFalse(any(t["activate"] for t in partial.get("tabs", [])))
            show(2)
            with self.assertRaises(ValueError):
                self.reader.activate(next(e["id"] for e in partial["elements"] if e["name"] == "Buy now"))
        button.do_action.assert_not_called()
        field.set_text_contents.assert_not_called()

    def test_navigation_in_an_embedded_document_invalidates_its_controls(self):
        play = self.visible("button", "Play")
        inner = self.visible("document-frame", "", play)
        inner.is_document.return_value = True
        inner.get_document_attribute_value.return_value = "https://example.org/one"
        self.tree = self.visible("frame", "", self.visible("document-web", "", inner))
        ident = self.reader.browser()["elements"][0]["id"]
        inner.get_document_attribute_value.return_value = "https://example.org/two"
        with self.assertRaisesRegex(ValueError, "stale"):
            self.reader.activate(ident)
        play.do_action.assert_not_called()

    def test_nested_document_and_window_clip_text(self):
        para = self.visible("paragraph")
        para.get_character_count.return_value = 10
        inner = self.visible("document-frame", "", para)
        outer = self.visible("document-web", "", inner)
        self.tree = self.visible("frame", "", outer)
        for node in (inner, self.tree):
            for height in (0, 35):
                node.get_extents.return_value.height = height
                with patch.object(self.atspi.Text, "get_text") as read:
                    view = self.reader.browser(read_text=True)
                    read.assert_not_called()
                    self.assertNotIn("document_text", view)
            node.get_extents.return_value.height = 200
        with patch.object(self.atspi.Text, "get_text", return_value="paragraph"):
            self.assertEqual(self.reader.browser(read_text=True)["document_text"], "paragraph")

    def foreground(self, *rows):
        del self.reader._current
        self.owner = dict(id="0x42", pid=42, title="Docs")
        self.reader.foreground = lambda: self.owner
        windows = []
        for pid, title, active in rows:
            node = self.node("frame", title, self.node("link", "Read"))
            node.get_process_id.return_value = pid
            windows.append((dict(id=node.path, app="Chrome", title=title, active=active), node))
        self.reader._windows = lambda: windows
        return windows

    def test_focused_terminal_has_keyboard_identity_without_editable_text(self):
        terminal = self.node("terminal", "Terminal", states=[self.state.FOCUSED])
        self.tree = self.node("frame", "", terminal)
        self.tree.get_process_id.return_value = 42
        self.assertIsNone(self.reader.focused_input(41))
        role, identity = self.reader.focused_input(42)
        self.assertEqual(role, "terminal")
        self.assertTrue(identity)
        field = self.reader.look()["elements"][0]
        self.assertFalse(field["editable"])
        with self.assertRaisesRegex(ValueError, "insert"):
            self.reader.set_text(field["id"], "echo ok")
        terminal.set_text_contents.assert_not_called()

    def test_mutter_line_requires_the_active_observed_window_and_nonpassword_focus(self):
        terminal = self.node("terminal", states=[self.state.FOCUSED])
        self.tree = self.node("frame", "", terminal, states=[self.state.ACTIVE])
        self.assertEqual(self.reader.focused_input(window="win")[0], "terminal")
        self.assertIsNone(self.reader.focused_input(window="other"))
        self.tree = self.node("frame", "", terminal)
        self.assertIsNone(self.reader.focused_input(window="win"))
        password = self.node("password-text", states=[self.state.FOCUSED, self.state.EDITABLE])
        self.tree = self.node("frame", "", password, states=[self.state.ACTIVE])
        self.assertIsNone(self.reader.focused_input(window="win"))
        self.assertIsNone(self.reader.control)

    def test_the_control_with_the_keyboard_is_told_only_from_a_whole_tree(self):
        def tree(*nodes):
            self.tree = self.node("frame", "", *nodes, states=[self.state.ACTIVE])
            self.assertIsNone(self.reader.focused_input(window="win"))
            return self.reader.control
        yes, no = (self.node("button", name, states=[self.state.FOCUSED]) for name in ("Yes", "No"))
        told = tree(yes)
        self.assertTrue(told)
        self.assertEqual(told, tree(self.node("label"), yes))
        self.assertNotEqual(told, tree(no))
        self.assertIsNone(tree(self.node("label")))
        self.assertIsNone(self.reader.missed)
        wide = [self.node("label") for _ in range(2100)]
        self.assertEqual(told, tree(yes, *wide[:400]))
        silent = self.node("panel")
        silent.get_state_set.return_value.get_states.return_value = [self.state.DEFUNCT]
        for others in (wide, [silent], [None]):
            for nodes in ([yes, *others], [*others, yes]):
                self.assertIsNone(tree(*nodes))
                self.assertIn("too much", self.reader.missed)

    def test_a_search_that_fails_forgets_the_control_it_had_found(self):
        failing = self.node("panel")
        failing.get_child_count.side_effect = TypeError
        self.tree = self.node("frame", "", self.node("button", "Yes", states=[self.state.FOCUSED]), failing,
                              states=[self.state.ACTIVE])
        with self.assertRaises(RuntimeError):
            self.reader.focused_input(window="win")
        self.assertIsNone(self.reader.control)
        self.assertIn("in time", self.reader.missed)

    def test_mutter_retitle_preserves_only_the_same_window_and_field_during_insert(self):
        field = self.node("text", states=[self.state.FOCUSED, self.state.EDITABLE])
        self.tree = self.node("frame", "", field, states=[self.state.ACTIVE])
        original = self.reader.focused_input(window="win")
        self.assertIsNotNone(original)
        self.window.update(title="new", window="renamed")
        self.assertIsNone(self.reader.focused_input(window="win"))
        self.assertEqual(original, self.reader.focused_input(window="win", continuing=True))
        self.window["_identity"] = "different"
        self.assertNotEqual(original, self.reader.focused_input(window="win", continuing=True))

    def test_a_line_goes_on_in_a_page_too_big_to_walk_again_until_its_field_loses_the_focus(self):
        field = self.node("text", states=[self.state.FOCUSED, self.state.EDITABLE])
        self.tree = self.node("frame", "", field, states=[self.state.ACTIVE])
        original = self.reader.focused_input(window="win")
        rest = [self.node("label") for _ in range(400)]
        self.tree = self.node("frame", "", *rest, field, states=[self.state.ACTIVE])
        self.assertEqual(original, self.reader.focused_input(window="win", continuing=True))
        field.get_state_set.return_value.get_states.return_value.remove(self.state.FOCUSED)
        self.assertIsNone(self.reader.focused_input(window="win", continuing=True))

    def terminal(self, offsets):
        terminal = self.node("terminal", "Terminal", states=[self.state.FOCUSED, self.state.VISIBLE])
        terminal.get_extents.return_value = Mock(x=5, y=10, width=800, height=400)
        terminal.get_offset_at_point.side_effect = offsets
        return terminal

    def test_terminal_text_is_opt_in_and_starts_at_the_visible_offset(self):
        term = self.terminal([5000, 5012] * 2)
        self.tree = self.node("frame", "", term)
        with patch.object(self.atspi.Text, "get_text", return_value="one\ntwo\n🦄\n\n") as read:
            self.assertNotIn("terminal_text", self.reader.look())
            read.assert_not_called()
            self.assertEqual(self.reader.look(terminal_text=True)["terminal_text"], "one\ntwo\n🦄")
            read.assert_called_once_with(term, 5000, 5013)

    def test_terminal_text_has_character_and_line_bounds(self):
        term = self.terminal([0, 9999] * 2)
        self.tree = self.node("frame", "", term)
        lines = [str(i) for i in range(80)]
        with patch.object(self.atspi.Text, "get_text", return_value="\n".join(lines)) as read:
            text = self.reader.look(terminal_text=True)["terminal_text"]
            self.assertEqual(text.splitlines(), lines[-24:])
            read.assert_called_once_with(term, 5904, 10000)

    def test_terminal_text_skips_missing_bounds_unfocused_terminals_and_other_fields(self):
        unfocused = self.node("terminal", "Background", states=[self.state.VISIBLE])
        entry = self.node("text", "", states=[self.state.FOCUSED, self.state.VISIBLE])
        self.tree = self.node("frame", "", unfocused, entry, self.terminal([-1, -1]))
        with patch.object(self.atspi.Text, "get_text") as read:
            self.assertNotIn("terminal_text", self.reader.look(terminal_text=True))
            read.assert_not_called()

    def test_terminal_scrolled_during_read_is_omitted(self):
        self.tree = self.node("frame", "", self.terminal([0, 20, 10, 30]))
        with patch.object(self.atspi.Text, "get_text", return_value="old text"):
            self.assertNotIn("terminal_text", self.reader.look(terminal_text=True))

    def test_window_and_embedded_dialogs_are_reported_without_reading_the_terminal(self):
        self.window["app"] = "Editor"
        for root in (self.node("dialog", "Confirm"),
                     self.node("frame", "", self.terminal([]), self.node("alert", "Save Changes?"))):
            self.tree = root
            self.assertIs(self.reader.look(terminal_text=True)["dialog"], True)

    def test_gnome_stage_retains_focus_while_browser_is_active(self):
        shell = self.node("window", "Main stage", states=[self.state.FOCUSED])
        browser = self.node("frame", "Docs", states=[self.state.ACTIVE])
        desktop = self.node("desktop", "", self.node("application", "gnome-shell", shell),
                            self.node("application", "Firefox", browser))
        with patch.dict(os.environ, XDG_CURRENT_DESKTOP="GNOME"), \
                patch.object(self.atspi, "get_desktop", return_value=desktop):
            reader = type(self.reader)()
            self.assertEqual(reader.active()["app"], "Firefox")
            # An X11 application says that it is active even behind a dialog of the shell's.
            shell.get_state_set.return_value.get_states.return_value.append(self.state.ACTIVE)
            with self.assertRaises(reader.Transition):
                reader.active()
            browser.get_state_set.return_value.get_states.return_value.clear()
            window = reader.active()
            self.assertEqual(window["app"], "gnome-shell")
            prompt = self.node("text", states=[self.state.FOCUSED, self.state.EDITABLE])
            shell.get_child_count.return_value = 1
            shell.get_child_at_index.side_effect = [prompt]
            self.assertIsNone(reader.focused_input(window=window["window"]))

    def test_compositor_resolves_two_active_providers(self):
        rows = self.foreground((13, "Docs", True), (42, "Docs", True))
        self.assertIs(self.reader._current()[1], rows[1][1])
        self.owner["pid"] = None
        with self.assertRaises(self.reader.Transition):
            self.reader.active()

    def test_the_title_and_then_the_active_state_choose_a_window_of_one_process(self):
        rows = self.foreground((42, "Other", True), (42, "Docs", False))
        with self.assertRaises(self.reader.Transition):
            self.reader.active()
        rows[1][0]["active"] = True
        self.assertIs(self.reader._current()[1], rows[1][1])
        rows[0][0]["title"] = "Docs"
        with self.assertRaises(self.reader.Transition):
            self.reader.active()
        rows[0][0]["active"] = False
        self.assertIs(self.reader._current()[1], rows[1][1])

    def test_an_untitled_dialog_is_read_under_the_name_its_toolkit_gives_it(self):
        rows = self.foreground((42, "Docs", False), (42, "Question", True))
        self.owner["title"] = ""
        self.assertIs(self.reader._current()[1], rows[1][1])

    def test_changed_address_invalidates_an_observed_action(self):
        self.foreground((42, "Docs", True))
        ident = self.reader.look()["elements"][0]["id"]
        self.owner["id"] = "0x43"
        with self.assertRaisesRegex(ValueError, "stale"):
            self.reader.activate(ident)

    def test_title_change_preserves_wait_identity_only(self):
        rows = self.foreground((42, "Docs", True))
        ident = self.reader.look()["elements"][0]["id"]
        initial = self.reader.observed_window
        rows[0][0].update(title="Ready", id="renamed")
        self.assertNotEqual(ident, self.reader.look()["elements"][0]["id"])
        self.assertEqual(initial, self.reader.observed_window)

    def test_browser_scopes_controls_to_the_document_and_rechecks_actions(self):
        tab = self.node("page-tab", "Docs", states=[self.state.SELECTED])
        field = self.node("entry", "Search", states=[self.state.EDITABLE])
        password = self.node("password-text", "secret")
        link = self.node("link", "Guide")
        doc = self.node("document-web", "", link, field, password)
        doc.is_document.return_value = True
        doc.get_document_attribute_value.return_value = "https://user:secret@site.test:8080/guide"
        self.tree = self.node("frame", "", self.node("button", "Toolbar"), tab, doc)
        view = self.reader.browser()
        self.assertEqual(view["url"], "https://site.test:8080/guide")
        self.assertTrue(view["tabs"][0]["selected"])
        self.assertEqual([(e["role"], e["name"]) for e in view["elements"]],
                         [("link", "Guide"), ("entry", "Search"), ("password-text", "[password]")])
        password.get_name.assert_not_called()
        self.reader.activate(view["tabs"][0]["id"])
        tab.do_action.assert_called_once_with(0)
        link.get_name.return_value = "Other page"
        with self.assertRaises(ValueError):
            self.reader.activate(view["elements"][0]["id"])

    def test_chromium_document_uri_and_default_tab_action(self):
        tab = self.node("page-tab", "Example")
        tab.get_action_name.return_value = "doDefault"
        doc = self.node("document-web")
        doc.is_document.return_value = True
        doc.get_document_attribute_value.return_value = ""
        doc.get_document_attributes.return_value = {"URI": "https://example.com/"}
        self.tree = self.node("frame", "", tab, doc)
        view = self.reader.browser()
        self.assertEqual(view["url"], "https://example.com/")
        self.reader.activate(view["tabs"][0]["id"])
        tab.do_action.assert_called_once_with(0)

    def test_browser_requires_a_supported_application_and_unambiguous_page(self):
        self.tree = self.node("frame", "", self.node("document-frame"), self.node("document-web"))
        self.window["app"] = "Firefox"
        with self.assertRaisesRegex(RuntimeError, "ambiguous"):
            self.reader.browser()
        self.window["app"] = "File manager"
        with self.assertRaisesRegex(ValueError, "supported browser"):
            self.reader.browser()


if __name__ == "__main__":
    if not Path("/.dockerenv").exists() or os.environ.get("GDK_BACKEND") != "wayland":
        sys.exit("Run inside the isolated Wayland container")
    if sys.argv[1:] == ["fixture"]:
        fixture()
    else:
        unittest.main()
