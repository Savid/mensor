"""The shared monitor as H.264, for one viewer at a time that connects to a private socket.

Beside another reader of the stream, one that begins gets no picture of a screen that stands
still. So while somebody watches, screenshots are made of the video's own pictures."""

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
RATE = 15  # Pictures a second. A few more come through.
BITS = 2_000_000  # A second. A screen that stands still takes few.
# A slow viewer misses pictures before they are encoded, so what comes is never late. The last
# picture is sent again on a still screen, which sharpens it, and tells of a viewer that left.
PIPELINE = """
pipewiresrc name=source keepalive-time=500 do-timestamp=true
! video/x-raw,max-framerate=30/1 ! tee name=pictures
pictures. ! fakesink name=still sync=false async=false
pictures. ! queue leaky=downstream max-size-buffers=1 max-size-bytes=0 max-size-time=0
! videorate drop-only=true max-rate={rate} ! videoconvertscale
! video/x-raw,format=I420,width={width},height={height}
! openh264enc usage-type=screen complexity=low rate-control=bitrate bitrate={bits} gop-size=300
! video/x-h264,stream-format=byte-stream,alignment=au
! fdsink name=viewer sync=false async=false
"""


class Video:
    def __init__(self, path, only=None):
        if not os.path.isabs(path):
            raise ValueError("video takes an absolute path")
        try:
            gi.require_version("Gst", "1.0")
            gi.require_version("GstVideo", "1.0")
        except ValueError as e:
            raise RuntimeError(str(e)) from None
        from gi.repository import Gst, GstVideo
        self.only = only
        self.gst, self.convert = Gst, GstVideo.video_convert_sample
        Gst.init(None)
        for element in ("pipewiresrc", "videoconvertscale", "openh264enc", "pngenc"):
            if not Gst.ElementFactory.find(element):
                raise RuntimeError(f"missing GStreamer element {element}")
        # Held by whoever reads the stream, or begins or ends to.
        self.lock = threading.Lock()
        self.session = self.size = None
        self.pipeline = None
        with contextlib.suppress(FileNotFoundError):
            if not stat.S_ISSOCK(os.lstat(path).st_mode):
                raise RuntimeError("video names a file that is no socket, so it is left alone")
            os.unlink(path)
        listener = socket.socket(socket.AF_UNIX)
        mask = os.umask(0o177)
        try:
            listener.bind(path)
        finally:
            os.umask(mask)
        listener.listen(1)
        threading.Thread(target=self._serve, args=(listener,), daemon=True).start()

    def _serve(self, listener):
        while True:
            viewer, _ = listener.accept()
            with viewer:
                pid, _, _ = struct.unpack("3i", viewer.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
                if self.only not in (None, pid):
                    continue
                try:
                    viewer.setsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF, 64 * 1024)
                    self._show(viewer)
                except Exception as e:
                    print(f"desktop video: {e}", file=sys.stderr)

    def _show(self, viewer):
        """Until the viewer leaves, which is all it can say, or the monitor is no longer shared."""
        begun = False
        try:
            while not select.select([viewer], [], [], .1)[0]:
                with self.lock:
                    if begun and (self.pipeline is None or self._ended()):
                        return
                    if not begun and self.session and not self.session.closed:
                        begun = True
                        self._begin(viewer)
        finally:
            with self.lock:
                self._end()

    def _begin(self, viewer):
        scale = min(1, LONGEST / max(self.size))
        width, height = (max(2, round(side * scale / 2) * 2) for side in self.size)
        self.pipeline = self.gst.parse_launch(
            PIPELINE.format(width=width, height=height, rate=RATE, bits=BITS))
        self.pipeline.get_by_name("viewer").set_property("fd", viewer.fileno())
        source = self.pipeline.get_by_name("source")
        if self.session.serial:
            source.set_property("target-object", str(self.session.serial))
        else:
            source.set_property("path", str(self.session.node))
        fd = self.session.open_pipewire()
        try:
            if fd is not None:
                source.set_property("fd", fd)
            self.pipeline.set_state(self.gst.State.PLAYING)
            deadline = time.monotonic() + 5
            while not self._sample():
                if self._ended() or time.monotonic() >= deadline:
                    raise RuntimeError("no picture from the shared monitor")
                time.sleep(.005)
        finally:
            if fd is not None:
                os.close(fd)

    def _end(self):
        if self.pipeline:
            self.pipeline.set_state(self.gst.State.NULL)
            self.pipeline = None

    def _ended(self):
        kinds = self.gst.MessageType.ERROR | self.gst.MessageType.EOS
        return self.pipeline.get_bus().pop_filtered(kinds) is not None

    def _sample(self):
        return self.pipeline.get_by_name("still").get_property("last-sample")

    def still(self, alone):
        """The screen as a PNG: from the video, or by `alone` while there is none."""
        with self.lock:
            if self.pipeline and self._ended():
                self._end()
            if not self.pipeline:
                return alone()
            sample = self._sample()
            caps = self.gst.Caps.from_string("image/png")
            picture = self.convert(sample, caps, 5 * self.gst.SECOND).get_buffer()
            return picture.extract_dup(0, picture.get_size())

    def share(self, session, size=None):
        """What to show from now on, with its size in pixels, or None for nothing."""
        with self.lock:
            if session is not self.session:
                self._end()
                self.session, self.size = session, size
