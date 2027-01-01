"""Bounded AT-SPI observations. IDs only resolve in the current visible tree."""

from collections import deque
from functools import wraps
from hashlib import blake2s
from itertools import islice
import os
import threading
import time
from urllib.parse import urlsplit

import gi

gi.require_version("Atspi", "2.0")
from gi.repository import Atspi, Gio, GLib

_STATE = Atspi.StateType
_DEAD = {_STATE.DEFUNCT, _STATE.STALE, _STATE.ICONIFIED}
_DIALOGS = {"dialog", "alert", "file-chooser", "color-chooser"}
_WINDOWS = {"frame", "window"} | _DIALOGS
_ACTIVATE = {"click", "press", "activate", "toggle", "invoke", "jump", "open",
             "check", "uncheck", "select", "switch"}
_BROWSERS = {"google chrome", "google-chrome", "chrome", "chromium", "chromium-browser",
             "brave", "brave browser", "brave-browser", "firefox", "firefox-esr", "mozilla firefox"}
_DOCUMENTS = {"document-web", "document-frame"}
_CONTROLS = {"link", "button", "push-button-menu", "toggle-button", "check-box",
             "radio-button", "combo-box", "entry", "text", "spin-button", "password-text"}
_PROSE = {"heading", "paragraph", "block-quote", "list-item", "table-cell", "column-header", "row-header",
          "description-term", "description-value", "caption", "section"}
_INLINE = {"static", "link", "label"}
_CHECKS = {"check-box", "radio-button", "check-menu-item", "radio-menu-item"}
_CONTROL_LIMIT = 128
_UNANSWERED = "the application did not answer in time, take a new screenshot"


def _rect(node):
    try:
        r = node.get_extents(Atspi.CoordType.WINDOW)
        if r.width > 0 and r.height > 0:
            return (r.x, r.y, r.x + r.width, r.y + r.height)
    except (AttributeError, GLib.Error, TypeError):
        pass
    return None


def _clip(outer, inner):
    if outer and inner:
        return (max(outer[0], inner[0]), max(outer[1], inner[1]),
                min(outer[2], inner[2]), min(outer[3], inner[3]))
    return None


def _inside(node, viewport):
    rect = _rect(node)
    return bool(rect and viewport and viewport[0] <= rect[0] and viewport[1] <= rect[1]
                and rect[2] <= viewport[2] and rect[3] <= viewport[3])


def _inline(node, index):
    # The text of a link, code or emphasis inside a paragraph, which holds only a mark for it.
    try:
        child = node.get_link(index).get_object(0) if index < 16 else None
        if (child and child.get_role().value_nick in _INLINE and child.is_text()
                and _STATE.EDITABLE not in _states(child)):
            text = Atspi.Text.get_text(child, 0, min(256, child.get_character_count()))
            return text.replace("\ufffc", "…")
    except (AttributeError, GLib.Error, TypeError):
        pass
    return "…"


def _prose(node, viewport, limit):
    # Only static prose roles in the showing document. Never query Text on
    # entries, controls, an editable ancestor or the whole document.
    try:
        if not _inside(node, viewport) or not node.is_text():
            return ""
        n = min(limit, node.get_character_count())
        if n <= 0:
            return ""
        raw = Atspi.Text.get_text(node, 0, n)
        if not raw or not raw.replace("\ufffc", "").strip() and node.get_role().value_nick == "section":
            return ""  # A container. What it holds is read on its own.
        states = _states(node)
        if (not raw or _STATE.EDITABLE in states or _STATE.SHOWING not in states
                or _DEAD & states or node.get_role().value_nick not in _PROSE
                or not _inside(node, viewport)):
            return ""
        head, *rest = raw.split("\ufffc")
        return _clean(head + "".join(_inline(node, i) + part for i, part in enumerate(rest)), limit=limit)
    except (AttributeError, GLib.Error, TypeError, UnicodeError):
        return ""


def _document_url(node, files):
    # Only the document interface supplies a URL. Never read the address bar.
    try:
        if node.is_document():
            raw = node.get_document_attribute_value("DocURL")
            if not raw:
                raw = node.get_document_attributes().get("URI", "")
            url = urlsplit(raw)
            if url.scheme in ("http", "https") and url.hostname:
                authority = url.netloc.rsplit("@", 1)[-1]
                return url._replace(netloc=authority).geturl()
            if files and url.scheme == "file":
                return raw
    except (GLib.Error, ValueError, AttributeError, UnicodeError):
        pass
    return None


def _safe(method):
    @wraps(method)
    def call(*args, **kwargs):
        try:
            return method(*args, **kwargs)
        except (GLib.Error, AttributeError, TypeError, UnicodeError):
            # Errors from a remote application may contain UI text.
            raise RuntimeError("AT-SPI request failed") from None

    return call


def _call(connection, name, path, interface, method, args=None):
    return connection.call_sync(name, path, interface, method, args, None,
                                Gio.DBusCallFlags.NONE, 500, None).unpack()[0]


def _session():
    # Without an address, a library may start an empty bus of its own.
    if not (os.environ.get("DBUS_SESSION_BUS_ADDRESS")
            or os.path.exists(os.path.join(os.environ.get("XDG_RUNTIME_DIR", "/"), "bus"))):
        raise RuntimeError("no session bus, pass DBUS_SESSION_BUS_ADDRESS from the desktop session")
    return Gio.bus_get_sync(Gio.BusType.SESSION, None)


def _bus_address():
    # libatspi aborts the whole process when it cannot find this bus. Ask first.
    try:
        return os.environ.get("AT_SPI_BUS_ADDRESS") or _call(
            _session(), "org.a11y.Bus", "/org/a11y/bus", "org.a11y.Bus", "GetAddress")
    except GLib.Error as e:
        raise RuntimeError("no accessibility bus in this session, check DBUS_SESSION_BUS_ADDRESS "
                           f"and at-spi2-core ({e.message[:120]})") from None


def _clean(s, limit=256):
    return " ".join("".join(c if c.isprintable() else " " for c in (s or "")[:limit]).split())


def _states(node):
    # A daemon can go idle between calls. Never act on its cached name or state.
    node.clear_cache_single()
    return set(node.get_state_set().get_states())


def _terminal_viewport(node):
    states = _states(node)
    if (_DEAD & states or not {_STATE.SHOWING, _STATE.FOCUSED, _STATE.VISIBLE} <= states
            or node.get_role().value_nick != "terminal"):
        return None
    # Providers may include scrollback in the Text interface. Never use
    # the full character count as a substitute for visible offsets.
    space = Atspi.CoordType.WINDOW
    rect = node.get_extents(space)
    if rect.width <= 0 or rect.height <= 0:
        return None
    first = node.get_offset_at_point(rect.x, rect.y, space)
    last = node.get_offset_at_point(rect.x + rect.width - 1, rect.y + rect.height - 1, space)
    if 0 <= first <= last < 2**31 - 1:
        return max(first, last + 1 - 4096), last + 1
    return None


def _terminal_text(node):
    try:
        if not node.is_text() or not node.is_component():
            return None
        bounds = _terminal_viewport(node)
        if bounds is None:
            return None
        text = Atspi.Text.get_text(node, *bounds)
        if text is None or len(text) > bounds[1] - bounds[0] or bounds != _terminal_viewport(node):
            return None
        text = "".join(c for c in text if c.isprintable() or c in "\n\t")
        return "\n".join(text.rstrip("\n").split("\n")[-24:])
    except (GLib.Error, AttributeError, TypeError, ValueError, OverflowError):
        return None


def _action(node):
    # GTK exposes clipboard and window management actions too. The first
    # action of a frame, for example, can close the entire window.
    if not node.is_action():
        return None
    try:
        for index in range(min(12, node.get_n_actions())):
            name = node.get_action_name(index)
            if name == "doDefault" and node.get_role().value_nick == "page-tab":
                return index, name
            if name and name.lower() in _ACTIVATE:
                return index, name
    except GLib.Error:
        # Some providers expose action counts without supporting name lookup.
        # Never guess the default action.
        return None
    return None


def _firefox_prompt(parent, role):
    # A page's alert, confirm or prompt has no dialog role. It is a panel beside the
    # page, where a sidebar's panel is elsewhere.
    if role != "panel" or parent.get_role().value_nick != "internal-frame":
        return False
    above = parent.get_parent()
    return bool(above) and above.get_role().value_nick == "scroll-pane"


class Accessibility:
    class Transition(RuntimeError):
        """Focus is missing, ambiguous or changed during a read."""

    @_safe
    def __init__(self, headless=False, foreground=None, page_text=True, files=False):
        self.files = files
        self.address = _bus_address()
        Atspi.init()
        Atspi.set_timeout(300, 500)
        self.headless = headless
        # GNOME Shell's stage keeps FOCUSED while an app owns the seat.
        # Only ACTIVE identifies the foreground top-level on this desktop.
        # An X11 app stays ACTIVE behind the shell's dialogs, and then there are two.
        self.require_active = "GNOME" in os.environ.get("XDG_CURRENT_DESKTOP", "").split(":")
        self.foreground = foreground
        self.page_text = page_text
        self.observed_window = None
        self._key = os.urandom(16)
        self._seen = set()
        self._browser = False
        self._woken = None
        self._terminal = None
        self._field = None
        self.control = None  # What focused_input found with the focus instead of a field.
        self.missed = None  # Why it found neither, if something kept it from looking.
        self._bus = None
        self._acted = deque(maxlen=256)

    def _do_action(self, node, index):
        # at-spi2-core before 1049c27b (December 2026) runs the action inside the
        # handler of the connection that asked. A GTK 3 dialog opened there keeps
        # that connection from answering until it closes, and any further message
        # on it, even a disconnect, can deadlock the application. So each action
        # gets a connection to the application of its own, left open and unused.
        flags = Gio.DBusConnectionFlags.AUTHENTICATION_CLIENT

        def connect(address, extra=Gio.DBusConnectionFlags.NONE):
            # An application that has stopped answering never finishes the handshake.
            cancel = Gio.Cancellable()
            timer = threading.Timer(.5, cancel.cancel)
            timer.start()
            try:
                return Gio.DBusConnection.new_for_address_sync(address, flags | extra, None, cancel)
            finally:
                timer.cancel()

        try:
            if self._bus is None or self._bus.is_closed():
                self._bus = connect(self.address, Gio.DBusConnectionFlags.MESSAGE_BUS_CONNECTION)
            address = _call(self._bus, node.app.bus_name, "/org/a11y/atspi/accessible/root",
                           "org.a11y.atspi.Application", "GetApplicationBusAddress")
            peer = connect(address) if address else None
        except GLib.Error:
            peer = None
        if peer is None:
            return node.do_action(index)
        self._acted.append(peer)
        return _call(peer, None, node.path, "org.a11y.atspi.Action", "DoAction", GLib.Variant("(i)", (index,)))

    def _ref(self, prefix, node, *parts):
        # The bus name distinguishes applications with identical object paths.
        # A new worker invalidates every reference from the previous one.
        data = repr((node.app.bus_name, node.path, parts)).encode()
        return prefix + blake2s(data, key=self._key, digest_size=5).hexdigest()

    @staticmethod
    def enabled():
        """Whether the session tells browsers and Electron to expose their content."""
        try:
            return _call(_session(), "org.a11y.Bus", "/org/a11y/bus", "org.freedesktop.DBus.Properties", "Get",
                         GLib.Variant("(ss)", ("org.a11y.Status", "IsEnabled")))
        except (GLib.Error, RuntimeError):
            return None

    def _windows(self):
        context = GLib.MainContext.default()
        for _ in range(64):
            if not context.iteration(False):
                break
        desktop = Atspi.get_desktop(0)
        if not desktop:
            raise RuntimeError("AT-SPI desktop unavailable")
        deadline = time.monotonic() + 1.5
        rows = []
        budget = 192
        for i in range(desktop.get_child_count()):
            budget -= 1
            if budget < 0 or time.monotonic() >= deadline:
                raise RuntimeError("AT-SPI window scan incomplete")
            app = desktop.get_child_at_index(i)
            if not app:
                continue
            app.clear_cache_single()
            # Match application restrictions exactly. Sanitizing or clipping
            # an invalid name could make it match an allowed application.
            name = app.get_name() or ""
            app_name = name if len(name) <= 256 and name.isprintable() else ""
            for j in range(app.get_child_count()):
                budget -= 1
                if budget < 0 or time.monotonic() >= deadline:
                    raise RuntimeError("AT-SPI window scan incomplete")
                window = app.get_child_at_index(j)
                if not window:
                    continue
                states = _states(window)
                if _DEAD & states or _STATE.SHOWING not in states:
                    continue
                if window.get_role().value_nick not in _WINDOWS:
                    continue
                title = window.get_name()
                row = dict(app=app_name, title=_clean(title),
                           id=self._ref("w", window, name, title),
                           active=_STATE.ACTIVE in states or
                           (not self.require_active and _STATE.FOCUSED in states))
                rows.append((row, window))
        return rows

    @_safe
    def windows(self):
        return [info for info, _ in self._windows()]

    def _current(self):
        windows = self._windows()
        owner = None
        if self.foreground is not None:
            # Several applications can claim focus on the accessibility bus.
            # Resolve the compositor owner before trusting ACTIVE, even when
            # only one of several windows from the same process claims it.
            current = self.foreground()
            pid, address = current.get("pid"), current.get("id")
            owner = (pid, address)
            windows = [(row, node) for row, node in windows
                       if address and pid and pid > 0 and node.get_process_id() == pid]
            if len(windows) > 1:
                # An untitled dialog has a name of its toolkit's, such as "Question".
                title = _clean(current.get("title"))
                windows = [(row, node) for row, node in windows if not title or row["title"] == title]
        active = [(row, node) for row, node in windows if row["active"]]
        if len(active) == 1:
            row, node = active[0]
        elif self.foreground is None and self.headless and len(windows) == 1:
            # A private virtual seat may lack keyboard focus until first input.
            row, node = windows[0]
        else:
            raise self.Transition("no unique active accessible window, check state or screenshot")
        # A page load or typing into an editor can rename the same window.
        identity = self._ref("w", node, owner)
        ref = self._ref("w", node, owner, row["id"]) if owner else row["id"]
        return dict(app=row["app"], title=row["title"], window=ref, _identity=identity), node

    @_safe
    def focused_input(self, pid=None, *, window=None, continuing=False):
        # Use only object identities, never read typed values or field labels.
        # Match the compositor PID or the specific active AT-SPI window
        # observed on a private Mutter display.
        self.control, self.missed = None, _UNANSWERED
        info, root = self._current()
        if window is not None:
            # Only an insert already in progress can follow a title change.
            # Its caller rechecks the title-independent window and field ID.
            if not window or (not continuing and info["window"] != window) or _STATE.ACTIVE not in _states(root):
                return None
            if self.require_active and info["app"] == "gnome-shell":
                # Its search, run dialog and prompts are the person's.
                self.missed = "GNOME Shell has the keyboard and gets no line, click the application first"
                return None
        elif not pid or root.get_process_id() != pid:
            return None
        # A page can grow too big to walk again in time while it is typed into.
        pending = [self._field if continuing else root]
        self._field = control = None
        whole = True
        # Where the compositor cannot name the window, a line depends on this search alone.
        most, seconds = (384, .12) if window is None else (2048, .5)
        deadline = time.monotonic() + seconds
        for _ in range(most):
            if not pending or time.monotonic() >= deadline:
                break
            node = pending.pop()
            states = _states(node) if node else {_STATE.DEFUNCT}
            if states == {_STATE.DEFUNCT}:
                whole = False  # It went, or did not answer in time.
                continue
            if _DEAD & states or _STATE.SHOWING not in states:
                continue
            if _STATE.FOCUSED in states:
                role = node.get_role().value_nick
                if window is not None and role == "password-text":
                    self.missed = "a password field has the keyboard, which is for a person to fill in"
                    return None
                control = self._ref("control", node, info["_identity"], role)
                # A terminal accepts keystrokes but has no replaceable field.
                self._terminal = node if role == "terminal" else None
                if _STATE.EDITABLE in states or (role == "terminal" and _STATE.SENSITIVE in states):
                    self._field = node
                    self.missed = None
                    return role, self._ref("input", node, info["_identity"], role)
            held = node.get_child_count()
            count = min(most - len(pending), held)
            whole = whole and count == held
            for i in reversed(range(count)):
                if time.monotonic() >= deadline:
                    whole = False
                    break
                pending.append(node.get_child_at_index(i))
        if pending or not whole:
            # Another in the part not seen may have the keyboard.
            self.missed = ("the window has too much in it to find what has the keyboard, "
                           "use type on an editable control from look")
        else:
            self.control, self.missed = control, None
        return None

    def terminal_screen(self):
        """What the terminal that focused_input found shows now. None if it does not say."""
        return _terminal_text(self._terminal) if self._terminal else None

    @_safe
    def active(self):
        info, _ = self._current()
        del info["_identity"]
        return info

    @_safe
    def focus(self, ident):
        for row, node in self._windows():
            if row["id"] == ident:
                if row["active"]:
                    return
                try:
                    if node.is_component() and node.grab_focus():
                        return
                except GLib.Error:
                    pass
                raise RuntimeError("the application does not take focus this way, click its window in a screenshot")
        raise ValueError("unknown or stale window")

    def _element(self, window, child, states=None, role=None):
        if states is None:
            states = _states(child)
        if _DEAD & states or _STATE.SHOWING not in states:
            return None, None
        if role is None:
            role = child.get_role().value_nick
        # Never read editable values via Text.get_text. GTK can expose
        # an invisible entry's cleartext under an ordinary text role.
        password = role == "password-text"
        name = "[password]" if password else child.get_name()
        editable = (not password and role != "terminal" and _STATE.EDITABLE in states
                    and _STATE.READ_ONLY not in states and child.is_editable_text())
        action = None if password or _STATE.SENSITIVE not in states else _action(child)
        # GTK 3 never says a check box is checkable, only that it is checked.
        checked = _STATE.CHECKED in states if _STATE.CHECKABLE in states or role in _CHECKS else None
        ident = self._ref("e", child, window, role, name, action, editable, checked)
        element = dict(id=ident, role=role, name=_clean(name), editable=editable,
                       activate=action is not None, focused=_STATE.FOCUSED in states,
                       selected=_STATE.SELECTED in states, disabled=_STATE.SENSITIVE not in states)
        if checked is not None:
            element["checked"] = checked
        if not (element["name"] or editable or element["focused"] or role == "terminal"
                or action and role not in ("table-cell", "list-item")):
            # Unnamed structural node. Traverse its children without emitting it.
            return {}, None
        return element, action

    def _scan(self, read_text=False):
        info, window = self._current()
        if self._browser and info["app"].casefold() not in _BROWSERS:
            raise ValueError("the window in front is not a supported browser, focus one from state")
        details = dict(url=None) if self._browser else {}
        tabs = {}
        blocked = window.get_role().value_nick in _DIALOGS
        if blocked:
            details["dialog"] = True
        document = None
        bounds = _rect(window) if self._browser else None
        paragraphs = []
        text_left = 4096
        nodes = {}
        dialog_nodes = {}
        deadline = time.monotonic() + 1.5
        remaining = 2048
        truncated = False

        def visit(parent, depth, *context, **scope):
            nonlocal remaining, truncated
            for index in range(parent.get_child_count()):
                if remaining <= 0 or depth > 64 or time.monotonic() >= deadline:
                    truncated = True
                    return
                remaining -= 1
                try:
                    enter(parent, index, depth, *context, **scope)
                except GLib.Error:
                    # It went, or failed to answer, while it was read.
                    truncated = True

        def enter(parent, index, depth, parent_name, page=None, viewport=None, dialog=False):
            nonlocal truncated, document, text_left, blocked
            child = parent.get_child_at_index(index)
            if not child:
                return
            states = _states(child)
            if states == {_STATE.DEFUNCT}:
                # What libatspi also says of a child that did not answer in time.
                truncated = True
                return
            if _DEAD & states or _STATE.SHOWING not in states:
                return
            role = child.get_role().value_nick
            in_dialog = dialog
            if role in _DIALOGS or _firefox_prompt(parent, role):
                # A non-modal alert can be a banner above the page.
                if role != "alert" or _STATE.MODAL in states:
                    blocked = in_dialog = True
                # In a browser it is an infobar.
                if blocked or info["app"].casefold() not in _BROWSERS:
                    details["dialog"] = True
                if self._browser:
                    return
            # Reused object paths and window titles can survive navigation.
            # Bind each descendant to its entire chain of documents.
            scope = page
            if role in _DOCUMENTS:
                url = _document_url(child, self.files)
                scope = self._ref("d", child, page, url)
            if self._browser:
                if _STATE.EDITABLE in states and role not in _CONTROLS:
                    return
                if role in _DOCUMENTS:
                    if page:
                        visit(child, depth + 1, "", scope, viewport=_clip(viewport, _rect(child)))
                        return
                    if document is not None:
                        raise RuntimeError("ambiguous active browser document")
                    document = child
                    details["url"] = url[:2048] if url else None
                    visit(child, depth + 1, "", scope, viewport=_clip(bounds, _rect(child) or bounds))
                    return
                if page and read_text and text_left > 0 and role in _PROSE:
                    line = _prose(child, viewport, text_left)
                    if line:
                        paragraphs.append(line)
                        text_left -= len(line) + 1
                        if text_left <= 0:
                            details["text_clipped"] = True
                if not (role in _CONTROLS if page else role == "page-tab"):
                    visit(child, depth + 1, "", page, viewport)
                    return
            if scope and not self.page_text and role not in _CONTROLS:
                visit(child, depth + 1, "", scope, viewport, in_dialog)
                return
            owner = (info["window"], scope) if scope else info["window"]
            element, _ = self._element(owner, child, states, role)
            if element is None:
                return
            if element:
                if element["role"] == "label" and element["name"] == parent_name:
                    return
                nodes[element["id"]] = element, child, owner
                if in_dialog:
                    dialog_nodes[element["id"]] = nodes[element["id"]]
                if self._browser and element["role"] == "page-tab":
                    tabs[element["id"]] = dict(id=element["id"], title=element["name"],
                                               selected=_STATE.SELECTED in states,
                                               activate=element["activate"])
                # What an editor holds is its value, however it is marked up.
                if (role == "password-text" or _STATE.EDITABLE in states
                        or self._browser and role in ("page-tab", "entry", "text")):
                    return
            visit(child, depth + 1, element.get("name", ""), scope, viewport, in_dialog)

        visit(window, 1, info["title"], dialog=blocked)
        truncated = truncated or time.monotonic() >= deadline
        if not (nodes or document or blocked or truncated) and self._woken != info["_identity"]:
            # Chromium and Electron build their tree once something asks for attributes.
            self._woken = info["_identity"]
            window.get_attributes()
            time.sleep(.5)
            return self._scan(read_text)
        if blocked:
            # A dialog can appear after its background in tree order.
            # Only look exposes the dialog's own controls.
            nodes = dialog_nodes
            if self._browser:
                nodes = {}
        elif self._browser and document is None and not tabs:
            raise RuntimeError("browser exposes no accessible document or tabs")
        # A later dialog matters even when the reply is full.
        # Cap the IDs only after traversal, both here and on action rescans.
        if len(nodes) > _CONTROL_LIMIT:
            details["controls_clipped"] = True
            nodes = dict(islice(nodes.items(), _CONTROL_LIMIT))
        if self._browser:
            details["tabs"] = [tabs[key] for key in nodes if key in tabs]
        if paragraphs and not blocked:
            details["document_text"] = "\n".join(paragraphs)
        return info, nodes, truncated, details

    @_safe
    def look(self, terminal_text=False):
        return self._observe(False, terminal_text)

    @_safe
    def browser(self, read_text=False):
        return self._observe(True, read_text=read_text)

    def _observe(self, browser, terminal_text=False, read_text=False):
        self._seen.clear()
        self.observed_window = None
        self._browser = browser
        info, nodes, truncated, details = self._scan(read_text=read_text)
        if terminal_text and not truncated and not details.get("dialog"):
            terminals = [n for e, n, _ in nodes.values() if e["role"] == "terminal" and e["focused"]]
            if len(terminals) == 1:
                text = _terminal_text(terminals[0])
                if text is not None:
                    details["terminal_text"] = text
        if info != self._current()[0]:
            raise self.Transition("active window changed during observation")
        self.observed_window = info.pop("_identity")
        elements = [e for e, _, _ in nodes.values() if not browser or e["role"] != "page-tab"]
        # A modal may occur after the scan limit. Keep the partial view
        # readable without granting actions on a possibly obscured page.
        if truncated:
            for element in elements:
                element["activate"] = element["editable"] = False
            for tab in details.get("tabs", []):
                tab["activate"] = False
        else:
            self._seen = set(nodes)
        return dict(info, elements=elements, truncated=truncated, **details)

    def _target(self, ident):
        if ident not in self._seen:
            raise ValueError("unknown element, look again")
        info, nodes, truncated, _ = self._scan()
        if truncated:
            self._seen.clear()
            raise ValueError("incomplete accessibility scan, use a screenshot")
        if ident not in nodes:
            raise ValueError("stale element, look again")
        # Scanning other controls can take time. Recheck this exact object
        # and its action immediately before sending anything.
        _, node, owner = nodes[ident]
        element, action = self._element(owner, node)
        if not element or element["id"] != ident or info != self._current()[0]:
            raise ValueError("stale element, look again")
        if element["disabled"]:
            raise ValueError("this control is disabled")
        return element, node, action

    @_safe
    def activate(self, ident, before=lambda: None):
        _, node, action = self._target(ident)
        if action is None:
            raise ValueError("this control has no action, take a screenshot and click it")
        before()
        try:
            accepted = self._do_action(node, action[0])
        except GLib.Error:
            raise RuntimeError("no answer from the application, which may have been activated. "
                               "Look before trying again") from None
        if not accepted:
            raise RuntimeError("AT-SPI activation failed")

    @_safe
    def set_text(self, ident, text, before=lambda: None):
        element, node, _ = self._target(ident)
        if element["role"] == "terminal":
            raise ValueError("use insert with a fresh frame for terminal input, submit=true for a command")
        if not element["editable"] or "\x00" in text:
            raise ValueError("this control does not take text this way, click it and use insert")
        before()
        try:
            accepted = node.set_text_contents(text)
        except GLib.Error:
            raise RuntimeError("no answer from the application, which may have taken the text. "
                               "Look before trying again") from None
        if not accepted:
            raise RuntimeError("AT-SPI edit failed")
