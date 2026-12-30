"""The shared monitor as H.264, for the one process that the policy names, over a private socket.

Beside another reader of the stream, one that begins gets no picture of a screen that stands
still. So while the video runs, screenshots are made of its own pictures."""

import atexit
import contextlib
import os
import select
import socket
import stat
import struct
import sys
import threading
import time

import gi

LONGEST = 1280  # Pixels: enough to read a window by.
RATE = 15  # Pictures a second, at most.
BITS = 2_000_000  # A second. A screen that stands still takes few.
AGAIN = .2  # Seconds after which a still screen's last picture comes again.
# A compositor stamps a picture with the time it means to show it, up to one refresh after it
# was painted. Only one stamped this much after a request is sure to be painted after it.
AHEAD = .05
WAIT = 1.5  # Seconds for such a picture. Without any for as long, the stream has ended.
BEGIN = 4  # Seconds to begin.
# As a live source it would shift the stamps, and hold every picture as long as it did the first.
# A slow viewer misses pictures before they are encoded, so what comes is never late.
PIPELINE = """
pipewiresrc name=source stream-properties=props,stream.is-live=(string)false
keepalive-time={again} on-disconnect=error
! video/x-raw,max-framerate={rate}/1 ! tee name=pictures
pictures. ! fakesink name=still sync=false async=false
pictures. ! queue leaky=downstream max-size-buffers=1 max-size-bytes=0 max-size-time=0
! videoconvertscale ! video/x-raw,format=I420,width={width},height={height}
! openh264enc usage-type=screen complexity=low rate-control=bitrate bitrate={bits} gop-size=300
! video/x-h264,stream-format=byte-stream,alignment=au
! fdsink name=viewer sync=false async=false
"""


class Video:
    def __init__(self, path, viewer):
        if not os.path.isabs(path):
            raise RuntimeError("video takes an absolute path")
        try:
            gi.require_version("Gst", "1.0")
            gi.require_version("GstVideo", "1.0")
        except ValueError as e:
            raise RuntimeError(str(e)) from None
        from gi.repository import Gst, GstVideo
        self.gst, self.convert = Gst, GstVideo.video_convert_sample
        Gst.init(None)
        for element in ("pipewiresrc", "videoconvertscale", "openh264enc", "pngenc"):
            if not Gst.ElementFactory.find(element):
                raise RuntimeError(f"missing GStreamer element {element}")
        if not Gst.ElementFactory.make("pipewiresrc").find_property("on-disconnect"):
            raise RuntimeError("video needs PipeWire 1.6, as an older one does not tell when the sharing ends")
        self.path, self.viewer = path, viewer
        try:
            # Its number may be another's once it has gone. This stays its own.
            self.alive = os.pidfd_open(viewer)
        except OSError:
            raise RuntimeError("video_viewer is no process that runs") from None
        # Held by whoever reads the stream, or begins or ends to. Others wait only so long.
        self.lock = threading.Lock()
        self.shared = self.pipeline = self.source = None
        listener = self._listen(path)
        threading.Thread(target=self._serve, args=(listener,), daemon=True).start()

    @staticmethod
    def _listen(path):
        listener = socket.socket(socket.AF_UNIX)
        mask = os.umask(0o177)
        try:
            with contextlib.suppress(FileNotFoundError):
                if not stat.S_ISSOCK(os.lstat(path).st_mode):
                    raise RuntimeError("video names a file that is no socket, so it is left alone")
                with socket.socket(socket.AF_UNIX) as other:
                    other.settimeout(1)
                    try:
                        other.connect(path)
                    except ConnectionRefusedError:
                        os.unlink(path)  # Of one that was killed.
                    else:
                        raise RuntimeError("video names a socket in use, each session takes one of its own")
            listener.bind(path)
        except RuntimeError:
            listener.close()
            raise
        except OSError as e:
            listener.close()
            raise RuntimeError(f"video cannot have its socket: {e.strerror or e}") from None
        finally:
            os.umask(mask)
        listener.listen(1)
        own = os.lstat(path).st_ino

        def remove():
            with contextlib.suppress(OSError):
                if os.lstat(path).st_ino == own:
                    os.unlink(path)
        atexit.register(remove)
        return listener

    def _serve(self, listener):
        while True:
            ready = select.select([listener, self.alive], [], [])[0]
            if self.alive in ready:
                return listener.close()
            viewer, _ = listener.accept()
            with viewer:
                pid, _, _ = struct.unpack("3i", viewer.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
                if pid != self.viewer:
                    continue
                try:
                    viewer.setblocking(False)  # One that stops reading holds up nothing.
                    viewer.setsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF, 64 * 1024)
                    self._show(viewer)
                except Exception as e:
                    print(f"desktop video: {e}", file=sys.stderr)

    def _show(self, viewer):
        """Until the viewer leaves, which is all it can say, or the monitor is no longer shared."""
        session = None
        try:
            while not select.select([viewer, self.alive], [], [], .1)[0]:
                if session:
                    with self.lock:
                        if self.shared is None or self.shared[0] is not session or session.closed or not self._runs():
                            return
                elif self.shared and not self.shared[0].closed:
                    with self.lock:
                        session, size = self.shared or (None, None)
                        if session:
                            self._begin(viewer, session, size)
        finally:
            with self.lock:
                self._end()

    def _begin(self, viewer, session, size):
        scale = min(1, LONGEST / max(size))
        width, height = (max(2, round(side * scale / 2) * 2) for side in size)
        self.pipeline = self.gst.parse_launch(PIPELINE.format(
            width=width, height=height, rate=RATE, bits=BITS, again=round(AGAIN * 1000)))
        self.source = session
        self.pipeline.use_clock(self.gst.SystemClock.obtain())  # What the stamps go by, as time.monotonic does.
        self.pipeline.get_by_name("viewer").set_property("fd", viewer.fileno())
        source = self.pipeline.get_by_name("source")
        if session.serial:
            source.set_property("target-object", str(session.serial))
        else:
            source.set_property("path", str(session.node))
        fd = session.open_pipewire()
        try:
            if fd is not None:
                source.set_property("fd", fd)
            deadline = time.monotonic() + BEGIN
            self.pipeline.set_state(self.gst.State.PLAYING)
            while not self._sample():
                if self._failed() or time.monotonic() >= deadline:
                    raise RuntimeError("no picture from the shared monitor")
                time.sleep(.005)
            if not self._runs():
                raise RuntimeError("the compositor does not say when it painted a picture")
        finally:
            if fd is not None:
                os.close(fd)

    def _end(self):
        if self.pipeline:
            self.pipeline.set_state(self.gst.State.NULL)
        self.pipeline = self.source = None

    def _failed(self):
        kinds = self.gst.MessageType.ERROR | self.gst.MessageType.EOS
        message = self.pipeline.get_bus().pop_filtered(kinds)
        if message and message.type == self.gst.MessageType.ERROR:
            print(f"desktop video: {message.parse_error()[0].message}", file=sys.stderr)
        return message is not None

    def _runs(self):
        """Whether pictures still come. If not, it is put away."""
        if self.pipeline and (self._failed() or abs(time.monotonic() - self._stamp(self._sample())) > WAIT):
            self._end()
        return self.pipeline is not None

    def _sample(self):
        return self.pipeline.get_by_name("still").get_property("last-sample")

    def _stamp(self, sample):
        return sample.get_buffer().pts / self.gst.SECOND

    def still(self, session, alone):
        """The screen as a PNG, painted after this was called: from the video, or by `alone` while there is none."""
        asked = time.monotonic()
        if not self.lock.acquire(timeout=BEGIN + 1):
            raise TimeoutError
        try:
            while self.source is session and self._runs():
                sample = self._sample()
                if self._stamp(sample) > asked + AHEAD:
                    caps = self.gst.Caps.from_string("image/png")
                    picture = self.convert(sample, caps, 5 * self.gst.SECOND).get_buffer()
                    return picture.extract_dup(0, picture.get_size())
                if time.monotonic() > asked + WAIT:
                    raise TimeoutError
                time.sleep(.005)
            return alone()
        finally:
            self.lock.release()

    def share(self, session, size=None):
        """What to show from now on, with its size in pixels, or None for nothing."""
        self.shared = session and (session, size)
