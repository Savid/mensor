"""One Hyprland or Sway output, with native compositor and virtual input protocols."""
from contextlib import ExitStack, contextmanager, suppress
from contextvars import ContextVar
from itertools import islice
import errno
import importlib
import json
import os
import re
import shutil
import subprocess
import time


# Focus checks can query the compositor through an AT-SPI callback. Keep
# those subprocesses on the same deadline as the input they validate.
_deadline = ContextVar("deadline", default=float("inf"))


def run(*args, data=None):
    timeout = min(8, _deadline.get() - time.monotonic())
    if timeout <= 0:
        raise ValueError("insert time budget exhausted")
    try:
        result = subprocess.run(args, capture_output=True, input=data, timeout=timeout)
    except subprocess.TimeoutExpired:
        raise RuntimeError(args[0] + " timed out") from None
    if result.returncode:
        why = result.stderr.decode("utf-8", "replace").strip()
        # wtype reads all its arguments before it opens a keyboard.
        if args[0] == "wtype" and why.startswith("Unknown key"):
            raise ValueError(why + ", use an XKB name such as Return, Page_Down or F5")
        raise RuntimeError(args[0] + " failed: " + why[-200:])
    return result.stdout


def compositor_json(*args):
    # Preserve malformed title bytes in comparisons. Only the driver reply
    # replaces surrogates, so distinct damaged titles still invalidate input.
    data = run(*args).decode("utf-8", "surrogateescape")
    try:
        return json.loads(data)
    except ValueError:
        raise RuntimeError(args[0] + " returned invalid JSON") from None


def query(subject):
    return compositor_json("hyprctl", "-j", subject)


def window(row):
    return dict(id=row.get("address", ""), pid=row.get("pid"), app=row.get("class", "")[:256],
                title=row.get("title", "")[:256])


class _Direct:
    def __init__(self, read_only=False):
        self.read_only = read_only
        self.connection = None
        self.pointer = None
        self.seen = {}

    @staticmethod
    @contextmanager
    def budget(deadline):
        token = _deadline.set(min(deadline, _deadline.get()))
        try:
            yield
        finally:
            _deadline.reset(token)

    def windows(self):
        self.seen.clear()
        rows = list(islice(self._clients(), 512))
        self.seen = {r["id"]: r.copy() for r in rows if r["closeable"]}
        return rows

    def _check_close(self, ident):
        previous = self.seen.pop(ident, None)
        if not previous:
            raise ValueError("list closeable windows first")
        row = next((r for r in self._clients() if r["id"] == ident), None)
        if not row or not row["closeable"] or any(row[k] != previous[k] for k in ("app", "title", "pid")):
            raise ValueError("stale window, list windows again")

    def close(self):
        if self.connection is not None:
            self.connection.disconnect()
            self.connection = self.pointer = self.manager = self.registry = None

    def status(self):
        self.workspace()
        for program in ("grim", "wtype"):
            if not shutil.which(program):
                raise FileNotFoundError(errno.ENOENT, "missing", program)
        importlib.import_module("PIL.Image")
        importlib.import_module("mensor_pointer.wlr_virtual_pointer_unstable_v1")
        return dict(capture=True, input=True)

    def capture(self):
        # Every output, as the layout has them, at the resolution of the sharpest one.
        # The virtual pointer spans the same layout, in whatever units it is given.
        for scale in ((), ("-s", "1")):
            image = run("grim", *scale, "-t", "ppm", "-")
            self.extent = tuple(int(n) for n in image[:64].split(maxsplit=3)[1:3])
            if self.extent[0] * self.extent[1] <= 32_000_000:
                break
        if not self.read_only:
            # A seat without a mouse gets one here, so that applications know of it by the first click.
            with suppress(ImportError):
                self._connect()
        return image

    def layers(self):
        return [(row["id"], row["at"], row["size"]) for row in self._clients() if row.get("visible") is not False]

    @staticmethod
    def same_layers(before, now, _points):
        return before == now

    def above(self):
        """Panels over the windows, such as a launcher, which are not clients. Sway does not tell them."""
        return []

    def chord(self, keys, *, target, verify):
        verify()
        self._tap(keys)

    def _tap(self, keys):
        modifiers = {"Control_L": "ctrl", "Shift_L": "shift", "Alt_L": "alt", "Super_L": "logo"}
        if len(keys) == 2 and keys[0] == "Shift_L" and len(keys[1]) == 1:
            # wtype's keymap has no second level to shift to. As text it types the capital.
            args = [keys[1].upper()]
        else:
            args = [arg for mod in keys[:-1] for arg in ("-M", modifiers[mod])] + ["-k", keys[-1]]
            # Sway keeps the modifiers of a keyboard that goes away while holding them.
            args += [arg for mod in keys[:-1] for arg in ("-m", modifiers[mod])]
            # GTK 3 does not find the last key of a keymap, so end this one with another.
            args += ["-p", "Shift_L"]
        # A transient virtual keyboard can disappear before the client sees
        # its focus and key events. Keep it around on both sides of the chord.
        try:
            run("wtype", "-s", "12", *args, "-s", "12")
        except RuntimeError as e:
            raise RuntimeError(f"{e}. The chord may be sent, inspect the screen before trying again") from None

    def insert(self, text, *, foreground, submit=False, validate=None, role=None, deadline=float("inf"),
               over=lambda: False, renamed=False):
        # Offering a selection exposes it to every client, even before paste.
        # Require a positively identified text field and never offer commands.
        can_paste = not submit and validate is not None and role in ("entry", "text")
        if any(ord(c) < 32 and c not in "\n\t" or 127 <= ord(c) <= 159 for c in text):
            raise ValueError("unsupported control character")
        multiline = "\n" in text or "\t" in text
        if multiline and not can_paste:
            raise ValueError("multiline input requires a verified text field without submit")

        def check_focus(continuing=False):
            if time.monotonic() >= deadline:
                raise ValueError("insert time budget exhausted")
            if validate is not None:
                validate()
            current = self.active()
            if renamed or continuing and validate:
                current = dict(current, title=foreground["title"])
            if not foreground["id"] or current != foreground:
                raise ValueError("active window changed, check the result before retrying")
            if over() or time.monotonic() >= deadline:
                raise ValueError("insert time budget exhausted")

        def paste():
            check_focus()
            try:
                self._tap(["Control_L", "v"])
            except RuntimeError:
                raise RuntimeError("paste unconfirmed") from None

        with self.budget(deadline):
            check_focus()
            if can_paste and (multiline or len(text) >= 64):
                if paste_if_empty(text.encode(), paste):
                    return
                if multiline:
                    raise ValueError("multiline input needs an empty clipboard")
                check_focus()
            try:
                # It takes 4 ms for each character, and nothing stops it on the way.
                for start in range(0, len(text), 16):
                    if start:
                        # A focus check takes as long as typing this much.
                        if start % 128 == 0:
                            check_focus(continuing=True)
                        elif over() or time.monotonic() >= deadline:
                            raise TimeoutError
                    run("wtype", "-", data=text[start:start + 16].encode())
            except Exception:
                raise RuntimeError("text may be partially sent, Return withheld. Inspect the screen") from None
            if submit:
                try:
                    check_focus(continuing=True)
                except Exception:
                    raise RuntimeError("text sent, Return withheld after a focus change or timeout. "
                                       "Inspect the screen before continuing") from None
                try:
                    self._tap(["Return"])
                except Exception:
                    raise RuntimeError("text sent, Return unconfirmed. Inspect the screen before continuing") from None

    def _connect(self):
        if self.pointer is None:
            from pywayland.client import Display
            from mensor_pointer.wlr_virtual_pointer_unstable_v1 import ZwlrVirtualPointerManagerV1 as Manager

            self.connection = Display()
            self.connection.connect()
            self.registry = self.connection.get_registry()

            def bind(registry, name, interface, version):
                if interface == Manager.name:
                    self.manager = registry.bind(name, Manager, min(version, 2))
                    self.pointer = self.manager.create_virtual_pointer(None)

            self.registry.dispatcher["global"] = bind
            self.connection.roundtrip()
            if self.pointer is None:
                raise RuntimeError("virtual pointer unavailable")

    def send(self, method, *args):
        self._connect()
        getattr(self.pointer, method)(int(time.monotonic() * 1000) & 0xffffffff, *args)
        self.pointer.frame()
        self.connection.roundtrip()

    def move(self, x, y):
        self.send("motion_absolute", x, y, *self.extent)

    back = move

    def button(self, name, down):
        self.send("button", {"left": 272, "right": 273, "middle": 274}[name], int(down))

    def scroll(self, dx, dy):
        ticks = dx or dy
        self.send("axis_discrete", int(bool(dx)), 10.0 * ticks, ticks)


def paste_if_empty(data, paste):
    """Borrow an empty clipboard. Disconnect to release only our own selection."""
    from pywayland.client import Display
    try:
        from pywayland.protocol.ext_data_control_v1 import ExtDataControlManagerV1 as Manager
    except ImportError:
        return False
    from pywayland.protocol.wayland import WlSeat

    with Display() as display, ExitStack() as cleanup:
        registry = display.get_registry()
        bindings = {}

        def bind(registry, name, interface, version):
            for cls in (Manager, WlSeat):
                if cls.name == interface:
                    bindings[cls] = registry.bind(name, cls, 1)

        registry.dispatcher["global"] = bind
        display.roundtrip()
        if Manager not in bindings or WlSeat not in bindings:
            return False
        device = bindings[Manager].get_data_device(bindings[WlSeat])
        # PyWayland can associate offers with another open display. Destroy
        # them before disconnecting this one. Never request the contents.
        selections = []

        def track(_, offer):
            cleanup.callback(offer.destroy)

        device.dispatcher["data_offer"] = track
        device.dispatcher["selection"] = lambda _, offer: selections.append(offer)
        display.roundtrip()
        if selections != [None]:
            return False

        source = bindings[Manager].create_data_source()
        cancelled = delivered = False
        hint = "x-kde-passwordManagerHint"

        def send(_, mime, fd):
            nonlocal delivered
            try:
                os.set_blocking(fd, False)
                if mime == hint:
                    os.write(fd, b"secret")
                elif os.write(fd, data) == len(data):
                    delivered = True
            except OSError:
                pass
            finally:
                os.close(fd)

        def cancel(_):
            nonlocal cancelled
            cancelled = True

        source.dispatcher["send"] = send
        source.dispatcher["cancelled"] = cancel
        for mime in ("text/plain;charset=utf-8", "text/plain", hint):
            source.offer(mime)
        device.set_selection(source)
        display.roundtrip()
        if cancelled:
            raise ValueError("clipboard changed, nothing pasted")

        # A clipboard manager may have read the selection before the shortcut.
        delivered = False
        paste()
        deadline = min(_deadline.get(), time.monotonic() + 1)
        while not delivered:
            display.roundtrip()
            if cancelled or time.monotonic() >= deadline:
                raise RuntimeError("paste unconfirmed, check the result before retrying")
            if not delivered:
                time.sleep(.01)
        return True


class Hyprland(_Direct):
    @staticmethod
    def _clients():
        for row in query("clients"):
            if row["mapped"] and not row["hidden"]:
                # Floating clients may be dialogs. XWayland does not tell us
                # whether the client supports a graceful WM_DELETE_WINDOW.
                native = row.get("xwayland") is False and not row["floating"]
                yield dict(window(row), workspace=row["workspace"]["name"][:80],
                           visible=row.get("visible"), at=row["at"], size=row["size"],
                           fullscreen=bool(row["fullscreen"]), floating=row["floating"],
                           kind="normal" if native else "other",
                           closeable=native and bool(row.get("pid")) and row.get("visible") is not False)

    def above(self):
        # A launcher here can have the keyboard while the window under it stays the active one.
        # Levels 0 and 1 are under the windows.
        return [[panel[k] for k in ("address", "x", "y", "w", "h")] for screen in query("layers").values()
                for level in ("2", "3") for panel in screen["levels"].get(level, [])]

    def is_open(self, ident):
        return any(row.get("address") == ident for row in query("clients"))

    def request_close(self, ident):
        if not re.fullmatch("0x[0-9a-fA-F]+", ident):
            raise ValueError("invalid window")
        self._check_close(ident)
        run("hyprctl", "dispatch", 'hl.dsp.window.close({ window = "address:' + ident + '" })')

    def workspace(self):
        return query("activeworkspace").get("name", "")[:80]

    def active(self):
        return window(query("activewindow"))

    def focus(self, ident):
        if not re.fullmatch("0x[0-9a-fA-F]+", ident):
            raise ValueError("invalid window")
        run("hyprctl", "dispatch", 'hl.dsp.focus({ window = "address:' + ident + '" })')
        if self.active()["id"] != ident:
            raise RuntimeError("Hyprland focus not confirmed")


def sway_query(name):
    return compositor_json("swaymsg", "-r", "-t", name)


class Sway(_Direct):
    def workspace(self):
        return next((w["name"][:80] for w in sway_query("get_workspaces") if w["focused"]), "")

    @staticmethod
    def _clients():
        def visit(node, workspace, floating):
            if node["type"] == "workspace":
                workspace = node["name"][:80]
            if node.get("pid") and node["type"] in ("con", "floating_con"):
                props = node.get("window_properties") or {}
                app = node.get("app_id") or props.get("class") or ""
                rect = node["rect"]
                native = (node.get("shell") == "xdg_shell" and not node.get("window")
                          and not floating and not node.get("nodes") and not node.get("floating_nodes"))
                yield dict(id=str(node["id"]), pid=node["pid"], app=app[:256],
                           title=(node.get("name") or "")[:256], active=node["focused"],
                           workspace=workspace, visible=node.get("visible"),
                           kind="normal" if native else "other",
                           closeable=native and node.get("visible") is True,
                           at=[rect["x"], rect["y"]], size=[rect["width"], rect["height"]],
                           fullscreen=bool(node.get("fullscreen_mode")), floating=floating)
            for child in node.get("nodes", []):
                yield from visit(child, workspace, floating)
            for child in node.get("floating_nodes", []):
                yield from visit(child, workspace, True)
        return visit(sway_query("get_tree"), "", False)

    def is_open(self, ident):
        return any(r["id"] == ident for r in self._clients())

    def request_close(self, ident):
        if not re.fullmatch("[0-9]+", ident):
            raise ValueError("invalid window")
        self._check_close(ident)
        # Sway's kill command sends xdg_toplevel.close for a single native
        # leaf. Never target a container subtree, workspace or XWayland.
        run("swaymsg", "-q", "[con_id=" + ident + "] kill")

    def active(self):
        for row in self._clients():
            if row["active"]:
                return {k: row[k] for k in ("id", "pid", "app", "title")}
        return dict(id="", pid=None, app="", title="")

    def focus(self, ident):
        if not re.fullmatch("[0-9]+", ident):
            raise ValueError("invalid window")
        run("swaymsg", "-q", "[con_id=" + ident + "] focus")
        if self.active()["id"] != ident:
            raise RuntimeError("Sway focus not confirmed")
