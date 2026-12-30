"""One monitor via the XDG portals, or the private headless Mutter fixture."""

import contextlib
import errno
import functools
import os
import secrets
import shutil
import struct
import subprocess
import time
from pathlib import Path

import gi

gi.require_version("Gdk", "4.0")
gi.require_version("Gtk", "4.0")
from gi.repository import Gdk, Gio, GLib, Gtk

_BUS = "org.freedesktop.portal.Desktop"
_PATH = "/org/freedesktop/portal/desktop"
_REMOTE = "org.freedesktop.portal.RemoteDesktop"
_CAST = "org.freedesktop.portal.ScreenCast"
_REQUEST = "org.freedesktop.portal.Request"
_SESSION = "org.freedesktop.portal.Session"
_V = GLib.Variant


def _call(bus, path, interface, method, signature="", *args):
    return bus.call_sync(
        _BUS, path, interface, method, _V("(" + signature + ")", args),
        None, Gio.DBusCallFlags.NONE, 3000, None
    ).unpack()


def _pump():
    for _ in range(64):
        if not GLib.MainContext.default().iteration(False):
            break


def _request(bus, deadline, interface, method, signature, *args, **options):
    # Subscribe first. A portal may answer before the method return reaches us.
    loop = GLib.MainLoop()
    answers = []
    token = "desktop_" + secrets.token_hex(16)
    options["handle_token"] = _V("s", token)

    def response(connection, sender, path, iface, signal, values):
        if path == handle:
            answers.append(values.unpack())
            loop.quit()

    handle = None
    subscription = bus.signal_subscribe(
        _BUS, _REQUEST, "Response", None, None, Gio.DBusSignalFlags.NONE,
        response
    )
    try:
        handle, = _call(bus, _PATH, interface, method, signature + "a{sv}",
                        *args, options)
        timer = GLib.timeout_source_new(max(1, int((deadline - time.monotonic()) * 1000)))
        timer.set_callback(lambda *unused: loop.quit())
        timer.attach()
        try:
            loop.run()
        finally:
            timer.destroy()
    finally:
        bus.signal_unsubscribe(subscription)
    if not answers:
        _call(bus, handle, _REQUEST, "Close")
        raise RuntimeError("desktop portal permission request timed out")
    code, data = answers[0]
    if code:
        raise RuntimeError("desktop portal request cancelled or denied")
    return data


class _Portal:
    def __init__(self, read_only, remember):
        self.bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
        self.handle = None
        self.subscription = None
        self.closed = False
        # The token is spent here and kept again only by an orderly end, so when the person
        # stops the sharing, or anything goes wrong, the next session asks.
        self.remember, self.token = remember, None
        grant = {}
        if remember:
            grant["persist_mode"] = _V("u", 2)
            with contextlib.suppress(OSError, UnicodeDecodeError):
                grant["restore_token"] = _V("s", Path(remember).read_text("ascii").strip())
                os.unlink(remember)
        # Whose portal this is decides how it reads a position.
        self.mutter, = self.bus.call_sync(
            "org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus", "NameHasOwner",
            _V("(s)", ("org.gnome.Mutter.ScreenCast",)), None, Gio.DBusCallFlags.NONE, 3000, None).unpack()
        deadline = time.monotonic() + 55
        owner = _CAST if read_only else _REMOTE
        session = _request(
            self.bus, deadline, owner, "CreateSession", "",
            session_handle_token=_V("s", "desktop_" + secrets.token_hex(16))
        )
        self.handle = session["session_handle"]
        try:
            self.subscription = self.bus.signal_subscribe(
                _BUS, _SESSION, "Closed", self.handle, None,
                Gio.DBusSignalFlags.NONE, self._closed
            )
            if not read_only:
                _request(self.bus, deadline, _REMOTE, "SelectDevices", "o",
                         self.handle, types=_V("u", 3), **grant)
            _request(self.bus, deadline, _CAST, "SelectSources", "o",
                     self.handle, types=_V("u", 1), multiple=_V("b", False),
                     **(grant if read_only else {}))
            result = _request(self.bus, deadline, owner, "Start", "os",
                              self.handle, "")
            if not read_only and result.get("devices", 0) & 3 != 3:
                raise RuntimeError("input was not shared, turn on Allow Remote Interaction in the permission dialog")
            if len(result.get("streams", [])) != 1:
                raise RuntimeError("select one monitor in the desktop portal")
            self.node, properties = result["streams"][0]
            self.logical = properties.get("size")
            self.serial = properties.get("pipewire-serial")
            self.token = result.get("restore_token")
        except Exception:
            self.close()
            raise

    def _closed(self, *unused):
        self.closed = True

    def close(self):
        _pump()
        if self.remember and self.token and not self.closed:
            with contextlib.suppress(OSError):
                fd = os.open(self.remember, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
                with open(fd, "w") as file:
                    file.write(self.token)
        if self.subscription is not None:
            self.bus.signal_unsubscribe(self.subscription)
            self.subscription = None
        if not self.closed:
            self.closed = True
            try:
                _call(self.bus, self.handle, _SESSION, "Close")
            except GLib.Error:
                pass

    def open_pipewire(self):
        result, fds = self.bus.call_with_unix_fd_list_sync(
            _BUS, _PATH, _CAST, "OpenPipeWireRemote",
            _V("(oa{sv})", (self.handle, {})), GLib.VariantType.new("(h)"),
            Gio.DBusCallFlags.NONE, 3000, None, None
        )
        index, = result.unpack()
        if fds is None or not 0 <= index < fds.get_length():
            raise RuntimeError("portal did not grant a PipeWire connection")
        return fds.get(index)

    def notify(self, event, *args):
        signature = {
            "PointerMotionAbsolute": "udd", "PointerMotion": "dd", "PointerButton": "iu",
            "PointerAxisDiscrete": "ui", "KeyboardKeysym": "iu"
        }[event]
        if event == "PointerMotionAbsolute":
            args = (self.node, *args)
        _call(self.bus, _PATH, _REMOTE, "Notify" + event,
              "oa{sv}" + signature, self.handle, {}, *args)


class _Mutter:
    """Only for an isolated Mutter lab session selected by startup policy."""

    serial = None
    logical = None

    def __init__(self, read_only):
        self.bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
        self.closed = False
        path = self._proxy("RemoteDesktop").CreateSession()
        self.remote = self._proxy("RemoteDesktop", ".Session", path)
        self.remote.connect("g-signal", self._signal)
        try:
            sid = self.remote.get_cached_property("SessionId")
            path = self._proxy("ScreenCast").CreateSession(
                "(a{sv})", {"remote-desktop-session-id": sid})
            cast = self._proxy("ScreenCast", ".Session", path)
            self.path = cast.RecordMonitor("(sa{sv})", "", {})
            self.stream = self._proxy("ScreenCast", ".Stream", self.path)
            self.node = None
            self.stream.connect("g-signal", self._signal)
            self.remote.Start()
            deadline = time.monotonic() + 5
            while self.node is None:
                if self.closed or time.monotonic() >= deadline:
                    raise RuntimeError("virtual monitor unavailable")
                GLib.MainContext.default().iteration(False)
                time.sleep(0.005)
            # Headless seats start without a keyboard or pointer. Give the
            # fixture a chance to bind both before sending its first action.
            if not read_only and os.environ.get("WAYLAND_DISPLAY") == "wayland-test":
                self.remote.NotifyKeyboardKeycode("(ub)", 42, True)
                self.remote.NotifyKeyboardKeycode("(ub)", 42, False)
                self.remote.NotifyPointerMotionAbsolute("(sdd)", self.path, 0., 0.)
                time.sleep(.2)
        except Exception:
            self.close()
            raise

    @staticmethod
    def _proxy(name, suffix="", path=None):
        interface = "org.gnome.Mutter." + name
        proxy = Gio.DBusProxy.new_for_bus_sync(
            Gio.BusType.SESSION, 0, None, interface,
            path or "/" + interface.replace(".", "/"), interface + suffix, None
        )
        proxy.set_default_timeout(3000)
        return proxy

    def _signal(self, obj, sender, name, values):
        if name == "PipeWireStreamAdded":
            self.node, = values.unpack()
        elif name == "Closed":
            self.closed = True

    def close(self):
        if not self.closed:
            self.closed = True
            try:
                self.remote.Stop()
            except GLib.Error:
                pass

    def open_pipewire(self):
        return None

    def notify(self, event, *args):
        if event == "PointerMotionAbsolute":
            self.remote.NotifyPointerMotionAbsolute("(sdd)", self.path, *args)
        elif event == "PointerButton":
            self.remote.NotifyPointerButton("(ib)", *args)
        elif event == "PointerAxisDiscrete":
            self.remote.NotifyPointerAxisDiscrete("(ui)", *args)
        elif event == "KeyboardKeysym":
            self.remote.NotifyKeyboardKeysym("(ub)", *args)


def _frame(session):
    # Each gst process consumes one connection to the portal's restricted
    # PipeWire remote. Only the private fixture uses the default remote.
    target = ("target-object=" + str(session.serial) if session.serial
              else "path=" + str(session.node))
    fd = session.open_pipewire()
    try:
        proc = subprocess.run(
            ["gst-launch-1.0", "-q", "pipewiresrc", target,
             *([] if fd is None else ["fd=" + str(fd)]),
             "num-buffers=1", "!", "videoconvert", "!", "pngenc", "!",
             "fdsink", "fd=1"],
            stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL, timeout=7, check=True,
            pass_fds=() if fd is None else (fd,)
        )
        if not proc.stdout.startswith(b"\x89PNG\r\n\x1a\n") or len(proc.stdout) < 24:
            raise RuntimeError("invalid PipeWire frame")
        return proc.stdout
    except (OSError, subprocess.SubprocessError):
        raise RuntimeError("PipeWire frame unavailable") from None
    finally:
        if fd is not None:
            os.close(fd)


@functools.cache
def _need_gstreamer():
    for program in ("gst-launch-1.0", "gst-inspect-1.0"):
        if not shutil.which(program):
            raise FileNotFoundError(errno.ENOENT, "missing", program)
    for element in ("pipewiresrc", "videoconvert", "pngenc"):
        if subprocess.run(["gst-inspect-1.0", "--exists", element], timeout=5).returncode:
            raise RuntimeError(f"missing GStreamer element {element}")


def _need_keys(text):
    # Mutter looks a symbol up in the layout in use. It drops one that is not there, and types
    # another where the first key with it needs more than Shift or AltGr. Only a focused client is
    # told which layout is in use, so every one of them has to do.
    # GDK opens no display before GTK is ready. A new one has the keyboard as it is now.
    display = Gdk.Display.open(None) if Gtk.init_check() else None
    if display is None:
        raise RuntimeError("no Wayland display, pass WAYLAND_DISPLAY from the desktop session")

    @functools.cache
    def groups(code):
        found, keys, _ = display.map_keycode(code)
        return 1 + max(key.group for key in keys) if found else 1

    try:
        display.sync()  # Until then GDK assumes a US keyboard.
        for char in sorted(set(text)):
            _, keys = display.map_keyval(Gdk.unicode_to_keyval(ord(char)))
            for layout in range(groups(38)):  # The A key of a US keyboard, a letter in all of them.
                # The space bar is the same in every layout, so it has one group.
                found = [(key.keycode, key.level) for key in keys or ()
                         if key.group == layout % groups(key.keycode)]
                if not found or min(found)[1] > 2:
                    raise ValueError("a keyboard layout of this session cannot type all of this, "
                                     "use type on an editable control")
    finally:
        display.close()
    for led in Path("/sys/class/leds").glob("*::capslock/brightness"):
        if led.read_bytes().strip() != b"0":
            raise ValueError("Caps Lock is on, so letters would come out wrong")


def _private_display():
    if (os.path.exists("/.dockerenv") and os.environ.get("WAYLAND_DISPLAY") == "wayland-test"
            and os.environ.get("XDG_RUNTIME_DIR") == "/tmp/xdg"):
        return True
    # The host explicitly marks this dedicated KVM guest at boot. A normal
    # GNOME login, including one in a generic VM, still uses the portal.
    try:
        return (os.environ.get("XDG_SESSION_TYPE") == "wayland"
                and "GNOME" in os.environ.get("XDG_CURRENT_DESKTOP", "").split(":")
                and bool(os.environ.get("WAYLAND_DISPLAY"))
                and os.environ.get("XDG_RUNTIME_DIR") == f"/run/user/{os.getuid()}"
                and Path("/sys/class/dmi/id/product_name").read_bytes().strip() == b"Mensor-GNOME-Lab")
    except OSError:
        return False


class Wayland:
    def __init__(self, private=False, read_only=False, remember=None):
        if private and not _private_display():
            raise RuntimeError("private compositor requires an isolated test guest")
        if remember and not os.path.isabs(remember):
            raise ValueError("remember_consent takes an absolute path")
        self.private = private
        self.read_only = read_only
        self.remember = remember
        self.session = None
        self.pixels = None
        self.shown = False
        self.at = None
        self.pressed = False

    def status(self):
        _need_gstreamer()
        info = dict(backend="mutter-test" if self.private else "wayland")
        if self.pixels:
            info.update(width=self.pixels[0], height=self.pixels[1])
        if self.session:
            _pump()
            ready = not self.session.closed
            return dict(info, capture=ready, input=ready and not self.read_only,
                        authorization="active" if ready else "closed")
        if self.private:
            return dict(info, capture=True, input=not self.read_only, authorization="fixture")
        try:
            bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
            def available(interface, prop):
                value, = _call(bus, _PATH, "org.freedesktop.DBus.Properties",
                               "Get", "ss", interface, prop)
                return value
            ready = (available(_CAST, "AvailableSourceTypes") & 1 == 1 and
                     (self.read_only or available(_REMOTE, "AvailableDeviceTypes") & 3 == 3))
        except GLib.Error:
            ready = False
        return dict(info, capture=ready, input=ready and not self.read_only,
                    authorization="consent required" if ready else "unavailable")

    def _active(self, *, connect=False):
        if self.session is None:
            if not connect:
                raise RuntimeError("take a screenshot before input")
            _need_gstreamer()
            try:
                self.session = (_Mutter(self.read_only) if self.private
                                else _Portal(self.read_only, self.remember))
            except (GLib.Error, KeyError, TypeError):
                raise RuntimeError("Wayland desktop session unavailable") from None
            self.shown = False
        _pump()
        if self.session.closed:
            raise RuntimeError("the screen is no longer shared, release and take a screenshot to ask again")
        return self.session

    def capture(self):
        self.pixels = None
        session = self._active(connect=True)
        try:
            png = _frame(session)
        except (GLib.Error, RuntimeError):
            if not self.shown:
                raise RuntimeError("no picture from the shared monitor, check PipeWire") from None
            # A monitor that changed its mode or scale ends the stream for good.
            self.close()
            raise RuntimeError("screen capture ended, take another screenshot to start it again") from None
        self.shown = True
        width, height = struct.unpack(">II", png[16:24])
        if not 0 < width * height <= 32_000_000:
            raise RuntimeError("monitor exceeds 32 megapixels")
        self.pixels = width, height
        return png

    def _send(self, event, *args):
        if self.read_only or not self.pixels:
            raise RuntimeError("input requires an interactive screenshot")
        try:
            self._active().notify(event, *args)
        except GLib.Error:
            raise RuntimeError("desktop input unavailable") from None

    def move(self, x, y):
        if not self.pixels:
            raise RuntimeError("take a screenshot before pointer input")
        w, h = self.pixels
        if not (0 <= x < w and 0 <= y < h):
            raise ValueError("pointer outside screenshot")
        logical = self.pixels if self.private else self.session.logical
        if not logical or min(logical) <= 0:
            raise RuntimeError("portal did not supply monitor geometry")
        lx, ly = x * logical[0] / w, y * logical[1] / h
        if self.private or not self.session.mutter:
            self._send("PointerMotionAbsolute", lx, ly)
        elif self.pressed:
            # A drag goes on from where it is, without the detour below.
            self._send("PointerMotion", lx - self.at[0], ly - self.at[1])
        else:
            # The portal means logical units and refuses any past the logical size, but Mutter
            # divides what it is given by the scale again. Go as far as that reaches, then on
            # with a relative step, which both take as logical.
            ax, ay = min(x, logical[0] - 1), min(y, logical[1] - 1)
            self._send("PointerMotionAbsolute", ax, ay)
            step = lx - ax * logical[0] / w, ly - ay * logical[1] / h
            if any(step):
                self._send("PointerMotion", *step)
        self.at = lx, ly
        time.sleep(.025)

    def button(self, name, pressed):
        code = {"left": 272, "right": 273, "middle": 274}.get(name)
        if code is None:
            raise ValueError("unknown mouse button")
        self.pressed = pressed
        self._send("PointerButton", code, pressed)

    def scroll(self, dx, dy):
        for axis, steps in enumerate((dy, dx)):
            if steps:
                self._send("PointerAxisDiscrete", axis, steps)

    @staticmethod
    def _symbol(name):
        symbol = (Gdk.unicode_to_keyval(ord(name)) if len(name) == 1
                  else Gdk.keyval_from_name(name))
        if not symbol or symbol == 0xffffff:
            raise ValueError(f"unknown key {name!r}, use an XKB name such as Return, Page_Down or F5")
        return symbol

    def key(self, name, pressed):
        self._send("KeyboardKeysym", self._symbol(name), pressed)

    def chord(self, keys):
        symbols = [self._symbol(name) for name in keys]
        if len(set(symbols)) != len(symbols):
            raise ValueError("duplicate key in chord")
        try:
            with contextlib.ExitStack() as up:
                for symbol in symbols:
                    up.callback(self._send, "KeyboardKeysym", symbol, False)
                    self._send("KeyboardKeysym", symbol, True)
                time.sleep(.04)
        except Exception:
            raise RuntimeError("Wayland chord may be partially sent") from None

    def insert(self, text, *, foreground, submit=False, validate=None, deadline=float("inf")):
        if self.read_only or not foreground or not validate:
            raise ValueError("insert needs a verified input target")
        if not text or not all(" " <= char <= "~" for char in text):
            raise ValueError("insert takes one line of printable ASCII, for other text use type on an editable control")
        if not self.private:
            _need_keys(text)

        def tap(symbol):
            # The press can arrive even when its acknowledgement does not.
            try:
                self.key(symbol, True)
            finally:
                self.key(symbol, False)

        validate()
        if time.monotonic() >= deadline:
            raise ValueError("insert time budget exhausted before typing")
        try:
            for start in range(0, len(text), 32):
                if start:
                    validate(continuing=True)
                for char in text[start:start + 32]:
                    # Check only between complete down/up pairs.
                    if time.monotonic() >= deadline:
                        raise TimeoutError
                    tap(char)
            if submit:
                time.sleep(.04)
                validate(continuing=True)
                if time.monotonic() >= deadline:
                    raise TimeoutError
        except Exception:
            raise RuntimeError("text may be partially sent, Return withheld. Inspect the screen") from None
        if submit:
            try:
                tap("Return")
            except Exception:
                raise RuntimeError("text sent, Return unconfirmed. Inspect the screen") from None

    def close(self):
        if self.session is not None:
            self.session.close()
            self.session = None
        self.pixels = None
