"""One monitor via the XDG portals, or the private headless Mutter fixture."""

import contextlib
import errno
import functools
import os
import re
import secrets
import shutil
import stat
import struct
import subprocess
import tempfile
import threading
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


def _running(bus, name):
    return bus.call_sync("org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus", "NameHasOwner",
                         _V("(s)", (name,)), None, Gio.DBusCallFlags.NONE, 3000, None).unpack()[0]


class _Consent:
    """The portal's token for not asking again, in a file that nothing else is kept in."""

    FORM = re.compile(rb"portal-token ([\w-]{1,128})\n")

    def __init__(self, path):
        if not os.path.isabs(path) or not os.access(os.path.dirname(path), os.W_OK | os.X_OK):
            raise RuntimeError("remember_consent takes an absolute path in a folder that can be written")
        self.path = path
        self.error = None
        self.token()

    def token(self):
        held = b""
        try:
            # Neither a link nor a pipe that nobody writes to is followed or waited for.
            fd = os.open(self.path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
        except FileNotFoundError:
            return None
        except OSError:
            pass
        else:
            info = os.fstat(fd)
            if stat.S_ISREG(info.st_mode) and info.st_uid == os.getuid():
                held = os.read(fd, 256)
            os.close(fd)
        found = self.FORM.fullmatch(held)
        if not found:
            raise RuntimeError("remember_consent names a file this harness did not write, so it is left alone")
        return found[1].decode()

    def keep(self, token):
        """Replaces what is kept. None forgets it."""
        self.error = None
        try:
            if token == self.token():
                return
            if token is None:
                os.unlink(self.path)
                return
            fd, fresh = tempfile.mkstemp(dir=os.path.dirname(self.path))
            try:
                with open(fd, "w") as file:
                    file.write(f"portal-token {token}\n")
                os.replace(fresh, self.path)
            except OSError:
                os.unlink(fresh)
                raise
        except (OSError, RuntimeError):
            self.error = "remember_consent could not be saved, so the next session asks again"


class _Portal:
    def __init__(self, read_only, consent):
        self.bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
        self.handle = self.watch = self.token = None
        self.closed = False
        self.consent = consent
        self.table = "screencast" if read_only else "remote-desktop"
        # Whose portal this is decides how it reads a position.
        self.mutter = _running(self.bus, "org.gnome.Mutter.ScreenCast")
        if self.mutter and self._locked():
            # Asking now would only spend the permission.
            raise RuntimeError("the screen is locked, a person has to unlock it")
        grant = {}
        if consent:
            grant["persist_mode"] = _V("u", 2)
            token = consent.token()
            if token:
                grant["restore_token"] = _V("s", token)
        deadline = time.monotonic() + 55
        owner = _CAST if read_only else _REMOTE
        session = _request(
            self.bus, deadline, owner, "CreateSession", "",
            session_handle_token=_V("s", "desktop_" + secrets.token_hex(16))
        )
        self.handle = session["session_handle"]
        try:
            self.context, ready = GLib.MainContext.new(), threading.Event()
            self.watch = threading.Thread(target=self._watch, args=(ready,), daemon=True)
            self.watch.start()
            ready.wait(3)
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
            if consent:
                self.token = result.get("restore_token")
                consent.keep(self.token)
        except Exception:
            self.close()
            raise

    def _locked(self):
        """Whether Mutter shares no screen at all now, as while a person has locked it, or has gone itself. None if it
        does not say."""
        name = "org.gnome.Mutter.ScreenCast"

        def call(path, interface, method, args=None):
            return self.bus.call_sync(name, path, interface, method, args, None,
                                      Gio.DBusCallFlags.NO_AUTO_START, 3000, None).unpack()
        try:
            path, = call("/org/gnome/Mutter/ScreenCast", name, "CreateSession", _V("(a{sv})", ({},)))
            call(path, name + ".Session", "Stop")
            return False
        except GLib.Error as e:
            return "inhibited" in e.message or not _running(self.bus, name) or None

    def _watch(self, ready):
        # A lock of the screen ends the session as the person's stop does. Which one it was can
        # only be told as it happens, so this waits for it beside the requests.
        self.context.push_thread_default()
        subscription = self.bus.signal_subscribe(
            _BUS, _SESSION, "Closed", self.handle, None, Gio.DBusSignalFlags.NONE, self._closed)
        ready.set()
        while not self.closed:
            self.context.iteration(True)
        self.bus.signal_unsubscribe(subscription)
        self.context.pop_thread_default()

    def _closed(self, *unused):
        if self.token and (not self.mutter or self._locked() is False):
            self.consent.keep(None)
            store = "org.freedesktop.impl.portal.PermissionStore"
            with contextlib.suppress(GLib.Error):
                self.bus.call_sync(store, "/" + store.replace(".", "/"), store, "Delete",
                                   _V("(ss)", (self.table, self.token)), None, Gio.DBusCallFlags.NONE, 3000, None)
        self.closed = True

    def close(self):
        if not self.closed:
            self.closed = True
            try:
                _call(self.bus, self.handle, _SESSION, "Close")
            except GLib.Error:
                pass
        if self.watch:
            self.context.wakeup()
            self.watch.join(5)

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


def _strokes(symbols):
    """The keys to press for each symbol, or None where the layouts of the session do not agree on them.

    Mutter looks a symbol up in the layout in use, drops one that is not there, and adds the Shift
    or AltGr it takes. It would leave that one down if the session ended then, but releases a key
    it was sent. Only a focused client is told which layout is in use, so all of them have to do.
    """
    # GDK opens no display before GTK is ready. A new one has the keyboard as it is now.
    display = Gdk.Display.open(None) if Gtk.init_check() else None
    if display is None:
        raise RuntimeError("no Wayland display, pass WAYLAND_DISPLAY from the desktop session")

    @functools.cache
    def rows(code):
        found, keys, values = display.map_keycode(code)
        return [(key.group, key.level, value) for key, value in zip(keys, values)] if found else []

    def groups(code):
        # The space bar is the same in every layout, so it has one group.
        return 1 + max((group for group, _, _ in rows(code)), default=0)

    def first(symbol, layout):
        _, keys = display.map_keyval(symbol)
        return min(((key.keycode, key.level) for key in keys or ()
                    if key.group == layout % groups(key.keycode)), default=(0, 3))

    def way(symbol, layout):
        code, level = first(symbol, layout)
        if not level:
            return (symbol,)
        base = next((value for group, at, value in rows(code) if (group, at) == (layout % groups(code), 0)), None)
        if level > 2 or base is None or first(base, layout) != (code, 0):
            return None
        return Gdk.KEY_Shift_L if level == 1 else Gdk.KEY_ISO_Level3_Shift, base

    try:
        display.sync()  # Until then GDK assumes a US keyboard.
        count = groups(38)  # The A key of a US keyboard, a letter in all of them.
        count = min(count, _sources()[0] or count)
        ways = {symbol: {way(symbol, layout) for layout in range(count)} for symbol in symbols}
        return {symbol: found.pop() if len(found) == 1 else None for symbol, found in ways.items()}
    finally:
        display.close()


def _sources():
    """How many of the keyboard's layouts are in use, if GNOME says, and whether an input method is."""
    bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
    fcitx = _running(bus, "org.fcitx.Fcitx5")
    schema = Gio.SettingsSchemaSource.get_default().lookup("org.gnome.desktop.input-sources", True)
    if schema is None or not _running(bus, "org.gnome.Shell"):
        return None, fcitx
    settings = Gio.Settings.new_full(schema, None, None)
    kinds = [kind for kind, _ in settings.get_value("sources").unpack()]
    # GNOME puts the language's own layout after them, which only an option of this kind reaches.
    reached = any(option.startswith("grp:") for option in settings.get_strv("xkb-options"))
    return None if reached else len(kinds), fcitx or "ibus" in kinds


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
    def __init__(self, private=False, read_only=False, remember=None, video=None):
        if private and not _private_display():
            raise RuntimeError("private compositor requires an isolated test guest")
        self.private = private
        self.read_only = read_only
        self.consent = _Consent(remember) if remember else None
        self.video = video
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
        info.update(self.notes())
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

    def notes(self):
        error = self.consent and self.consent.error
        return {"consent_error": error} if error else {}

    def _active(self, *, connect=False):
        if self.session is None:
            if not connect:
                raise RuntimeError("take a screenshot before input")
            _need_gstreamer()
            try:
                self.session = (_Mutter(self.read_only) if self.private
                                else _Portal(self.read_only, self.consent))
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
            png = self.video.still(session, lambda: _frame(session)) if self.video else _frame(session)
        except TimeoutError:
            raise RuntimeError("no new picture of the screen came in time, take another screenshot") from None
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
        if self.video:
            self.video.share(session, self.pixels)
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

    def _press(self, symbols, hold=0):
        # A press can arrive even when its acknowledgement does not, so its release comes first here.
        with contextlib.ExitStack() as up:
            for symbol in symbols:
                up.callback(self._send, "KeyboardKeysym", symbol, False)
                self._send("KeyboardKeysym", symbol, True)
            time.sleep(hold)

    def chord(self, keys, verify):
        symbols = [self._symbol(name) for name in keys]
        if len(set(symbols)) != len(symbols):
            raise ValueError("duplicate key in chord")
        strokes = _strokes(symbols)
        if None in strokes.values():
            # Mutter would drop the key without a word where the layout in use lacks it.
            raise ValueError("the keyboard layouts of this session do not all have this with the same keys, "
                             "click what it is for instead")
        verify()
        try:
            self._press(dict.fromkeys(key for symbol in symbols for key in strokes[symbol]), .04)
        except Exception:
            raise RuntimeError("Wayland chord may be partially sent") from None

    def _line(self, text):
        if _sources()[1]:
            raise ValueError("an input method can rewrite what is typed, use type on an editable control")
        strokes = _strokes({Gdk.unicode_to_keyval(ord(char)) for char in text})
        if None in strokes.values():
            raise ValueError("the keyboard layouts of this session do not all type this with the same keys, "
                             "use type on an editable control")
        # A container sees the lights of its host's keyboard.
        for led in () if self.private else Path("/sys/class/leds").glob("*::capslock/brightness"):
            if led.read_bytes().strip() != b"0":
                raise ValueError("Caps Lock is on, so letters would come out wrong")
        return [strokes[Gdk.unicode_to_keyval(ord(char))] for char in text]

    def insert(self, text, *, foreground, submit=False, validate=None, deadline=float("inf")):
        if self.read_only or not foreground or not validate:
            raise ValueError("insert needs a verified input target")
        if not text or not all(" " <= char <= "~" for char in text):
            raise ValueError("insert takes one line of printable ASCII, for other text use type on an editable control")
        line = self._line(text)

        def check(submit=False):
            if self._line(text) != line:
                raise ValueError("the keyboard layout changed")
            validate(continuing=True, submit=submit)

        validate()
        if time.monotonic() >= deadline:
            raise ValueError("insert time budget exhausted before typing")
        try:
            for start in range(0, len(line), 32):
                if start:
                    check()
                for symbols in line[start:start + 32]:
                    # Check only between complete down/up pairs.
                    if time.monotonic() >= deadline:
                        raise TimeoutError
                    self._press(symbols)
            time.sleep(.04)
            check(submit)
            if submit and time.monotonic() >= deadline:
                raise TimeoutError
        except Exception:
            raise RuntimeError("text may be partially sent" + (", Return withheld" if submit else "")
                               + ". Inspect the screen") from None
        if submit:
            try:
                self._press((Gdk.KEY_Return,))
            except Exception:
                raise RuntimeError("text sent, Return unconfirmed. Inspect the screen") from None

    def close(self):
        if self.session is not None:
            if self.video:
                self.video.share(None)
            self.session.close()
            self.session = None
        self.pixels = None
