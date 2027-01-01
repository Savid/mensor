"""Single X screen, using XTEST for input and EWMH for managed windows."""

import contextlib
import io
import os
import time


class X11:
    def __init__(self):
        if not os.getenv("DISPLAY"):
            raise RuntimeError("X11 requires DISPLAY")
        try:
            from Xlib import display
            # python-xlib may print authority-file diagnostics to stdout.
            with contextlib.redirect_stdout(io.StringIO()):
                self.d = display.Display()
        except Exception:
            raise RuntimeError("cannot connect to X11, check python3-xlib and Xauthority") from None
        if self.d.query_extension("XWAYLAND") or self.d.screen_count() != 1:
            self.d.close()
            raise RuntimeError("X11 requires one native X screen")
        self.root = self.d.screen().root
        self.xtest = self.d.has_extension("XTEST")
        self.held = {}
        self.buttons = set()
        self.seen = {}
        self.atoms = {}
        self.captured_size = None
    def _claim(self, *keys):
        """Leave word on the server of what this session holds or is about to press."""
        from Xlib import Xatom
        # Keycodes stop at 255. Buttons are counted from there.
        codes = {*keys, *self.held.values(), *(256 + self._buttons[name] for name in self.buttons)}
        self.root.change_property(self._atom("_MENSOR_PRESSED"), Xatom.CARDINAL, 32, sorted(codes))

    def _release_leftovers(self):
        # The server keeps an XTEST key or button down after its client has died. Release what
        # a dead session said it was pressing and nothing else: a person may hold the rest.
        from Xlib import X, Xatom
        left = self._property(self.root, "_MENSOR_PRESSED", Xatom.CARDINAL, 256)
        for code in left:
            self._send(X.KeyRelease if code < 256 else X.ButtonRelease, code % 256)
        if left:
            self._claim()

    def _size(self):
        geom = self.root.get_geometry()
        return geom.width, geom.height

    def status(self):
        from PIL import Image

        width, height = self._size()
        capture = (Image.core.HAVE_XCB and self.d.screen().root_depth == 24
                   and width * height <= 32_000_000)
        return dict(backend="x11", capture=capture, input=self.xtest,
                    width=width, height=height)

    def capture(self):
        from PIL import ImageGrab

        self.captured_size = None
        status = self.status()
        if not status["capture"]:
            raise RuntimeError("X11 capture requires Pillow with XCB and a 24-bit screen up to 32 MP")
        try:
            # Explicit display prevents Pillow from falling back to other
            # screenshot tools when the X server is unavailable.
            image = ImageGrab.grab(xdisplay=self.d.get_display_name())
        except (OSError, ValueError):
            raise RuntimeError("X11 capture requires Pillow with XCB and 24-bit color") from None
        if image.size != (status["width"], status["height"]) or image.size != self._size():
            raise RuntimeError("X11 screen size changed, capture again")
        out = io.BytesIO()
        image.save(out, format="PNG", compress_level=1)
        self.captured_size = image.size
        return out.getvalue()

    def _check_input(self):
        if not self.held and not self.buttons:
            self._release_leftovers()
        # Do not combine our events with someone else's held keys/buttons.
        keys = self.d.query_keymap()
        for code in self.held.values():
            keys[code // 8] &= ~(1 << (code % 8))
        buttons = self.root.query_pointer().mask >> 8 & 31
        for name in self.buttons:
            buttons &= ~(1 << (self._buttons[name] - 1))
        if any(keys) or buttons:
            raise RuntimeError("a key or button is held down by someone else")

    def _send(self, event, detail=0, **position):
        from Xlib.ext import xtest

        if not self.xtest:
            raise RuntimeError("XTEST extension unavailable")
        xtest.fake_input(self.d, event, detail, **position)
        self.d.sync()

    def move(self, x, y):
        from Xlib import X

        width, height = self._size()
        if not (0 <= x < min(width, 32768) and 0 <= y < min(height, 32768)):
            raise ValueError("pointer outside X11 screen")
        if (width, height) != self.captured_size:
            raise RuntimeError("capture the X11 screen before pointer input")
        self._check_input()
        self._send(X.MotionNotify, root=self.root, x=x, y=y)

    def back(self, x, y):
        """To where a drag began, whatever a person holds down by now."""
        from Xlib import X

        self._send(X.MotionNotify, root=self.root, x=x, y=y)

    _buttons = {"left": 1, "middle": 2, "right": 3}

    def button(self, name, pressed):
        from Xlib import X

        code = self._buttons.get(name)
        if not code:
            raise ValueError("unknown X11 button")
        if pressed:
            self._check_input()
            if name in self.buttons:
                raise RuntimeError("button already pressed")
            self.buttons.add(name)
            self._claim()
            self._send(X.ButtonPress, code)
        elif name in self.buttons:
            self._send(X.ButtonRelease, code)
            self.buttons.remove(name)
            self._claim()

    def scroll(self, dx, dy):
        from Xlib import X

        if abs(dx) + abs(dy) > 30:
            raise ValueError("too many X11 scroll steps")
        self._check_input()
        for value, code in ((dy, 5 if dy > 0 else 4), (dx, 7 if dx > 0 else 6)):
            for _ in range(abs(value)):
                self._send(X.ButtonPress, code)
                self._send(X.ButtonRelease, code)

    def _resolve_keys(self, names):
        from Xlib import X, XK

        pending = self.d.pending_events()
        if pending > 1024:
            raise RuntimeError("X11 event backlog, reopen the desktop")
        for _ in range(pending):
            event = self.d.next_event()
            if event.type == X.MappingNotify:
                self.d.refresh_keyboard_mapping(event)
        # Resolve the complete chord before even tapping a modifier. A lone
        # Super press and release, for instance, can open a launcher.
        planned = {}
        shifted = "Shift_L" in self.held or "Shift_R" in self.held
        for name in names:
            symbol = ord(name) if len(name) == 1 and ord(name) <= 255 else XK.string_to_keysym(name)
            mapping = self.d.keysym_to_keycodes(symbol) if symbol else ()
            for code, level in mapping:
                if level < 2:
                    if level and not shifted:
                        # The key alone would send another symbol, as "equal" for "plus".
                        planned.update(self._resolve_keys(["Shift_L"]))
                        shifted = True
                    if code in self.held.values() or code in planned.values():
                        raise ValueError("duplicate key in chord")
                    planned[name] = code
                    shifted |= name in ("Shift_L", "Shift_R")
                    break
            else:
                raise ValueError(f"key {name!r} is not on this keyboard, use an XKB name such as Return, Page_Down or F5")
        return planned

    def _check_layout(self):
        # Keycodes are looked up in the first layout. Under another they type other letters.
        if self.root.query_pointer().mask >> 13 & 3:
            raise ValueError("another keyboard layout is active, switch to the first one")

    def _press(self, name, code):
        from Xlib import X
        self.held[name] = code
        self._claim()
        self._send(X.KeyPress, code)

    def key(self, name, pressed):
        from Xlib import X
        if pressed:
            self._check_input()
            self._press(name, self._resolve_keys([name])[name])
        elif name in self.held:
            # Always release the original keycode, even after a layout change.
            self._send(X.KeyRelease, self.held[name])
            del self.held[name]
            self._claim()

    def _atom(self, name):
        if name not in self.atoms:
            self.atoms[name] = self.d.intern_atom(name)
        return self.atoms[name]

    def _property(self, window, name, kind, length):
        from Xlib import Xatom

        prop = window.get_property(self._atom(name), kind, 0, length)
        # Clients may set arbitrary property types and widths on their windows.
        expected = 32 if kind in (Xatom.WINDOW, Xatom.CARDINAL, Xatom.ATOM) else 8
        return prop.value if prop is not None and prop.property_type and prop.format == expected else ()

    def _managed(self):
        from Xlib import Xatom

        prop = self.root.get_property(self._atom("_NET_CLIENT_LIST"), Xatom.WINDOW, 0, 4096)
        if prop is None or prop.property_type != Xatom.WINDOW or prop.format != 32 or prop.bytes_after:
            return None
        return set(prop.value)

    def is_open(self, ident):
        # Unmapping a minimized client does not close it.
        clients = self._managed()
        if clients is None:
            raise RuntimeError("X11 client list unavailable, cannot confirm closure")
        return any(ident == f"x{num:08x}" for num in clients)

    def _supports_close(self):
        from Xlib import Xatom

        return self._atom("_NET_CLOSE_WINDOW") in self._property(self.root, "_NET_SUPPORTED", Xatom.ATOM, 512)

    def _kind(self, window):
        from Xlib import Xatom

        # A window that names no type is a normal one, says the EWMH.
        types = self._property(window, "_NET_WM_WINDOW_TYPE", Xatom.ATOM, 16)
        if self._property(window, "WM_TRANSIENT_FOR", Xatom.WINDOW, 1):
            return "dialog"
        for kind in ("normal", "dialog", "dock", "desktop"):
            if types and types[0] == self._atom("_NET_WM_WINDOW_TYPE_" + kind.upper()):
                return kind
        return "other" if types else "normal"

    def _can_close(self, window):
        from Xlib import Xatom

        # Without WM_DELETE_WINDOW the WM might destroy the X client.
        if self._atom("WM_DELETE_WINDOW") not in self._property(window, "WM_PROTOCOLS", Xatom.ATOM, 64):
            return False
        actions = window.get_property(self._atom("_NET_WM_ALLOWED_ACTIONS"), Xatom.ATOM, 0, 64)
        return (actions is None or (actions.property_type == Xatom.ATOM and actions.format == 32
                                    and self._atom("_NET_WM_ACTION_CLOSE") in actions.value))

    def _clients(self):
        from Xlib import Xatom

        for atom in ("_NET_CLIENT_LIST_STACKING", "_NET_CLIENT_LIST"):
            clients = self._property(self.root, atom, Xatom.WINDOW, 512)
            if clients:
                return [self.d.create_resource_object("window", x) for x in reversed(clients) if x]
        return list(reversed(self.root.query_tree().children[-512:]))

    def _focused(self):
        from Xlib import Xatom

        prop = self._property(self.root, "_NET_ACTIVE_WINDOW", Xatom.WINDOW, 1)
        if prop:
            return prop[0]
        return getattr(self.d.get_input_focus().focus, "id", None)

    @staticmethod
    def _text(raw):
        if not isinstance(raw, bytes):
            return ""
        return "".join(c if c.isprintable() else " " for c in raw.decode("utf-8", "replace"))[:256]

    def _describe(self, window, active):
        from Xlib import X, Xatom

        attrs = window.get_attributes()
        if attrs.override_redirect or attrs.map_state != X.IsViewable:
            return None
        wm_class = self._property(window, "WM_CLASS", Xatom.STRING, 100)
        name = self._property(window, "_NET_WM_NAME", X.AnyPropertyType, 200)
        if not name:
            name = self._property(window, "WM_NAME", Xatom.STRING, 200)
        app = self._text(wm_class.rstrip(b"\0").split(b"\0")[-1]) if wm_class else ""
        pid = self._property(window, "_NET_WM_PID", Xatom.CARDINAL, 1)
        return dict(id=f"x{window.id:08x}", title=self._text(name),
                    active=window.id == active, app=app, pid=int(pid[0]) if pid else None)

    def windows(self):
        from Xlib import error

        focused = self._focused()
        managed = self._managed() if self._supports_close() else None
        result = []
        self.seen.clear()
        for window in self._clients():
            try:
                item = self._describe(window, focused)
                if item:
                    kind = self._kind(window)
                    item.update(kind=kind, closeable=kind == "normal" and managed is not None
                                and window.id in managed and self._can_close(window))
            except error.BadWindow:
                continue
            if item:
                result.append(item)
                self.seen[item["id"]] = (window, item.copy())
        return result

    def active(self):
        from Xlib import error

        focused = self._focused()
        if focused:
            try:
                window = self.d.create_resource_object("window", focused)
                item = self._describe(window, focused)
                if item:
                    del item["active"]
                    return item
            except error.BadWindow:
                pass
        return dict(id="", app="", title="", pid=None)

    def layers(self):
        """Every window on the screen, top first, with its bounds. A menu is one too."""
        from Xlib import X, error
        result = []
        for window in reversed(self.root.query_tree().children[-512:]):
            try:
                if window.get_attributes().map_state == X.IsViewable:
                    g = window.get_geometry()
                    result.append((window.id, g.x, g.y, g.x + g.width, g.y + g.height))
            except (error.BadWindow, error.BadDrawable):
                continue
        return result

    @staticmethod
    def same_layers(before, now, points):
        def top(layers, x, y):
            return next((w for w, left, up, right, down in layers if left <= x < right and up <= y < down), None)
        return all(top(before, x, y) == top(now, x, y) for x, y in points)

    def above(self):
        """What may have taken the keyboard from the window in front, which X11 does not tell."""
        return [window for window, *_ in self.layers()]

    def client_bounds(self, foreground):
        """Return the client rectangle in root coordinates if entirely on screen."""
        from Xlib import error

        focused = self._focused()
        if not focused or foreground["id"] != f"x{focused:08x}":
            return None
        window = self.d.create_resource_object("window", focused)
        try:
            geom = window.get_geometry()
            origin = self.root.translate_coords(window, 0, 0)
        except (error.BadWindow, error.BadDrawable):
            return None
        x, y = origin.x, origin.y
        width, height = self._size()
        if 0 <= x < x + geom.width <= width and 0 <= y < y + geom.height <= height:
            return x, y, x + geom.width, y + geom.height
        return None

    def _keyboard_target(self):
        # A menu or dialog can take the keyboard while EWMH still points
        # at its parent. Only send to the active client or its child.
        from Xlib import error
        focus = self.d.get_input_focus().focus
        target = self._focused()
        for _ in range(16):
            if not target or not hasattr(focus, "id") or focus == self.root:
                raise ValueError("no focused X11 client, check state")
            if focus.id == target:
                return f"x{target:08x}"
            try:
                focus = focus.query_tree().parent
            except error.BadWindow:
                raise ValueError("X11 input focus changed, check state") from None
        else:
            raise ValueError("cannot confirm X11 input focus")

    def insert(self, text, *, foreground, submit=False, validate=None, deadline=float("inf"),
               over=lambda: False, renamed=False):
        from Xlib import X, XK
        from Xlib.ext import xtest

        if not text or not all(" " <= char <= "~" for char in text):
            raise ValueError("X11 insert takes one line of printable ASCII, for other text use type on an editable control")
        if not self.xtest:
            raise RuntimeError("XTEST extension unavailable")
        # Resolve the complete line before sending anything. Never modify
        # the global layout, read the clipboard or translate control bytes.
        first = self.d.display.info.min_keycode
        count = self.d.display.info.max_keycode - first + 1
        mapping = self.d.get_keyboard_mapping(first, count)
        codes = {}
        for code, levels in enumerate(mapping, first):
            for shifted, symbol in enumerate(levels[:2]):
                if symbol and symbol not in codes:
                    codes[symbol] = (code, shifted)
        if any(ord(char) not in codes for char in text) or XK.XK_Shift_L not in codes:
            raise ValueError("a character of this line is not on the keyboard layout, use type on an editable control")
        shift = codes[XK.XK_Shift_L][0]

        def check(continuing=False):
            self._check_input()
            # Mod2 is normally Num Lock. Do not depend on other locked
            # modifiers or groups for producing literal characters.
            self._check_layout()
            if self.root.query_pointer().mask & ~X.Mod2Mask:
                raise ValueError("X11 modifiers active, check the keyboard")
            if validate:
                validate()
            current = self.active()
            if renamed or continuing and validate:
                current = dict(current, title=foreground["title"])
            if current != foreground or self._keyboard_target() != foreground["id"]:
                raise ValueError("X11 input focus changed, check state")
            if over() or time.monotonic() >= deadline:
                raise ValueError("insert time budget exhausted")

        check()
        try:
            for start in range(0, len(text), 32):
                if start:
                    check(continuing=True)
                self._claim(shift, *(codes[ord(char)][0] for char in text[start:start + 32]))
                for char in text[start:start + 32]:
                    code, shifted = codes[ord(char)]
                    if shifted:
                        xtest.fake_input(self.d, X.KeyPress, shift)
                    xtest.fake_input(self.d, X.KeyPress, code)
                    xtest.fake_input(self.d, X.KeyRelease, code)
                    if shifted:
                        xtest.fake_input(self.d, X.KeyRelease, shift)
                self._claim()
                self.d.sync()
            if submit:
                time.sleep(.04)
                check(continuing=True)
        except Exception:
            raise RuntimeError("text may be partially sent, Return withheld. Inspect the screen") from None
        if submit:
            try:
                self._tap(["Return"], foreground["id"])
            except Exception:
                raise RuntimeError("text sent, Return unconfirmed. Inspect the screen") from None

    def chord(self, keys, *, target, verify):
        verify()
        self._tap(keys, target)

    def _tap(self, keys, target):
        if not target:
            raise ValueError("no focused X11 client, check state")
        self._check_layout()
        planned = self._resolve_keys(keys)
        started = False
        try:
            with contextlib.ExitStack() as up:
                for name, code in planned.items():
                    self._check_input()
                    if self._keyboard_target() != target:
                        raise ValueError("X11 input focus changed")
                    up.callback(self.key, name, False)
                    started = True
                    self._press(name, code)
                time.sleep(.04)
        except Exception:
            if not started:
                raise
            raise RuntimeError("X11 chord may be partially sent") from None

    def _observed(self, window_id):
        from Xlib import error

        if window_id not in self.seen:
            raise ValueError("list X11 windows first")
        window, previous = self.seen[window_id]
        try:
            current = self._describe(window, self._focused())
        except error.BadWindow:
            current = None
        if not current or any(current[k] != previous[k] for k in ("app", "title", "pid")):
            raise ValueError("stale X11 window, list windows again")
        return window, current

    def request_close(self, ident):
        from Xlib import X, error, protocol

        window, _ = self._observed(ident)
        try:
            if (not self.seen[ident][1]["closeable"] or not self._supports_close()
                    or not self.is_open(ident) or self._kind(window) != "normal"
                    or not self._can_close(window)):
                raise ValueError("X11 window cannot be closed gracefully")
        except error.BadWindow:
            raise ValueError("stale X11 window, list windows again") from None
        self._check_input()
        request = protocol.event.ClientMessage(
            window=window, client_type=self._atom("_NET_CLOSE_WINDOW"),
            data=(32, [X.CurrentTime, 2, 0, 0, 0]))
        self.seen.pop(ident)
        self.root.send_event(request, event_mask=X.SubstructureRedirectMask | X.SubstructureNotifyMask)
        self.d.flush()

    def focus(self, window_id):
        from Xlib import X, Xatom, protocol

        window, current = self._observed(window_id)
        if current["active"]:
            return
        self._check_input()
        if self._property(self.root, "_NET_SUPPORTING_WM_CHECK", Xatom.WINDOW, 1):
            request = protocol.event.ClientMessage(
                window=window, client_type=self.d.intern_atom("_NET_ACTIVE_WINDOW"),
                data=(32, [2, X.CurrentTime, 0, 0, 0]))
            self.root.send_event(request, event_mask=X.SubstructureRedirectMask | X.SubstructureNotifyMask)
        else:
            window.set_input_focus(X.RevertToParent, X.CurrentTime)
        deadline = time.monotonic() + 0.5
        while self._focused() != window.id:
            if time.monotonic() >= deadline:
                raise RuntimeError("X11 focus not confirmed")
            time.sleep(0.02)

    def close(self):
        if self.d is None:
            return
        try:
            for key in reversed(list(self.held)):
                self.key(key, False)
            for name in list(self.buttons):
                self.button(name, False)
        finally:
            display, self.d = self.d, None
            display.close()
