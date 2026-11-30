"""The tablet's camera, microphone and speakers as the PC's own: a webcam
("Plus One tablet camera", v4l2loopback's devices), a microphone ("Tablet
microphone", a virtual PipeWire source Plus One feeds) and an output
("Tablet speakers", a virtual sink Plus One plays from), each switched on in
the window. Nothing goes over the network until a program on the PC uses one:
then the tablet in use is asked for it, over WebRTC (rtc.py) for the camera
(over the link's own video channel, camlink.py, when the tablet has it) and
the microphone, as plain PCM (pcm.py) for the speakers, and lets go of it
when the program does.
"""
import collections
import ctypes
import errno
import functools
import importlib.util
import glob
import itertools
import json
import os
import re
import secrets
import shutil
import struct
import subprocess
import threading
import time
import types

import gi

gi.require_version("Gst", "1.0")
from gi.repository import Gio, GLib, Gst  # noqa: E402

from . import camlink, link, log, loopback, miclink, once, presence  # noqa: E402
from .link import channels  # noqa: E402

CAMERA_LABEL = "Plus One tablet camera"  # data/plus-one-camera-options.conf
MIC_NAME = "plusone_mic"
SPEAKERS_NAME = "plusone_speakers"
VOLUME_AFTER = 150  # ms the sink's volume is quiet before its gain is read (Speakers._on_event)
QUALITIES = {"720p": (1280, 720, 2_500_000), "1080p": (1920, 1080, 5_000_000)}
FPS = 30
AGAIN_AFTER_EVENT = 500  # ms: a stream's pause, play or link, looked at again (AudioDevice._look_again)
RETRY = 3          # seconds between attempts to reach the tablet while wanted
REFUSED_RETRY = 10  # seconds, after the app said no (the user may change their mind there)
UP_RETRY = 5        # seconds before the webcam's device is made again, after it could not be
UP_TRIES = 5        # times it is made again at most, until the tablet answers anew or the switch is turned on again
IN_USE_AFTER = 0.2  # seconds a program holds the device before the tablet is asked
IDLE_AFTER = 3      # seconds without one before the tablet stops
SILENT_FOR = 5      # seconds of a session without a packet before it is made again
LIVE_GAP = 0.5      # seconds without the tablet's picture before the webcam shows black
WRITER_QUEUE = 2    # frames the webcam's writer holds for a v4l2 device that is slow to take them
# The tablet's encoder makes a key frame only when asked (its interval is an hour): one
# lost, or broken by a loss in its own burst, and the picture stays black until the next
# loss makes the decoder ask again (34 s, seen). No picture for STALL_AFTER seconds while
# packets come, and a key frame is asked for again, each ASK_EVERY seconds.
STALL_AFTER = 1.0
ASK_EVERY = 1.5
FREEZE_MAX = 10.0  # seconds the last picture stays, a session's stall (the display does as much: it keeps
# its last frame), and then black: the tablet is not coming back soon
ASK_MOST = 6.0  # seconds: asking again waits twice as long each time, to this much. A key frame
# is a burst (100-170 KB at 1080p) and on a network that is stalling each one adds to the loss.
MIC_FEED = "plusone-mic-feed"  # the streams Plus One feeds the microphone with: MIC_FEED-<n>
# ns of sound that may wait before the oldest goes: what waits stays, as delay,
# once the sound comes as fast as it is played (160 ms measured 235 end to end).
MIC_BEHIND = 60_000_000
NOISE = ("off", "light", "neural")
# LADSPA plugins GStreamer finds (~/.ladspa, /usr/lib/ladspa...), by the end
# of their elements' names. DeepFilterNet's (MIT or Apache-2.0, not packaged:
# libdeep_filter_ladspa.so from its releases, in ~/.ladspa) takes the room's
# noise out of a voice with a neural network, 20 ms late, about half a core
# while a program records (measured). swh-plugins' compressor and limiter
# (Ubuntu's package).
DEEP_FILTER = "-deep-filter-mono"
COMPRESSOR = "-sc4m"
LIMITER = "-fastlookaheadlimiter"
# The level, from about -27 dBFS (libwebrtc's gain control on Android is a
# fixed +9 dB, the tablet a meter away) to about -18, as calls want: raised,
# a compressor that evens out loud and soft (RMS, 3:1 over -30 dB, 10 ms in,
# 300 ms out) and a limiter that keeps the peaks under -1 dBFS (it works on
# two channels: the one, twice). Measured: -17 to -19 dBFS, nothing over -1.
LEVEL = ("volume volume=3.98 "  # +12 dB
         "! {compressor} rms-peak=0 attack-time=10 release-time=300 threshold-level=-30 ratio=3 "
         "knee-radius=6 makeup-gain=9 "
         "! audioconvert ! audio/x-raw,format=F32LE,channels=2 ! {limiter} limit=-1 release-time=0.1 "
         "! audioconvert ! audio/x-raw,format=F32LE,channels=1")
# Without swh-plugins: a gain under which the voice's peaks stay under full
# scale (audiodynamic is no compressor: it bends each sample over its threshold).
PLAIN_LEVEL = "volume volume=2.0"  # +6 dB
# Software first: little work at these sizes, and decodebin's pick (NVIDIA's,
# here) held the whole pipeline still until the tablet's first frame.
H264_DECODERS = ("avdec_h264", "openh264dec", "vah264dec")
# The states in which no program can be using the device (a settled use is ignored there).
INACTIVE = ("off", "setup", "reload", "webrtc", "decoder", "waiting")


@functools.lru_cache(maxsize=None)
def ladspa(suffix):
    """The element of the LADSPA plugin whose element name ends so, or None
    (once per run: a scan of the whole registry)."""
    for factory in Gst.Registry.get().get_feature_list(Gst.ElementFactory):
        name = factory.get_name()
        if name.startswith("ladspa-") and name.endswith(suffix):
            return name
    return None


def neural_available():
    """Whether DeepFilterNet's plugin is there."""
    Gst.init(None)  # once is enough, again is harmless
    return ladspa(DEEP_FILTER) is not None


def voice(noise):
    """What the tablet's sound goes through (F32, mono, 48 kHz in and out),
    and the noise reduction it gets: "neural" only with DeepFilterNet's
    plugin, else the tablet's ("light")."""
    deep_filter = ladspa(DEEP_FILTER) if noise == "neural" else None
    if noise == "neural" and deep_filter is None:
        noise = "light"
    compressor, limiter = ladspa(COMPRESSOR), ladspa(LIMITER)
    level = LEVEL.format(compressor=compressor, limiter=limiter) if compressor and limiter else PLAIN_LEVEL
    # The network on a thread of its own: should it fall behind, the sound it
    # cannot take goes, not the packets webrtcbin's jitter buffer hands on.
    # The network's own thresholds (libDF's defaults; the plugin's let every
    # stage run on every frame): silence and clean speech cost less.
    neural = (f"queue max-size-time=100000000 max-size-buffers=0 max-size-bytes=0 leaky=downstream "
              f"! {deep_filter} min-processing-threshold=-10 max-erb-processing-threshold=30 "
              f"max-df-processing-threshold=20")
    return (f"{neural} ! {level}" if deep_filter else level), noise


# DeepFilterNet's plugin writes "Underrun detected" to stderr for each frame it is late
# with and, should it stay late, panics: the whole process aborts, the webcam and the
# microphone with it (seen: 100 s after the first). So many in so many seconds, and the
# microphone goes on without it (Microphone.overloaded).
UNDERRUN = b"Underrun detected"
UNDERRUN_LINES = 25
UNDERRUN_WINDOW = 10.0


class Underruns:
    """Whether the noise reduction's underruns (note(), at the time of each) came
    UNDERRUN_LINES within UNDERRUN_WINDOW seconds."""

    def __init__(self, lines=UNDERRUN_LINES, window=UNDERRUN_WINDOW):
        self.lines, self.window = lines, window
        self.times = collections.deque()
        self._lock = threading.Lock()  # noted on the stderr pump's thread, cleared on the main one

    def note(self, now):
        with self._lock:
            self.times.append(now)
            while self.times and now - self.times[0] > self.window:
                self.times.popleft()
            return len(self.times) >= self.lines

    def clear(self):
        with self._lock:
            self.times.clear()


_stderr_watchers = []
_stderr_tee = False


def watch_stderr(on_line):
    """on_line(bytes) for each line the process writes to stderr (a plugin's, which
    no log call of ours sees), which still goes where it went. One thread, once
    per process; False if stderr cannot be taken over."""
    global _stderr_tee
    if on_line not in _stderr_watchers:  # asked again with each session: one watcher, not one more each time
        _stderr_watchers.append(on_line)
    if _stderr_tee:
        return True
    try:
        original = os.dup(2)
        read, write = os.pipe()
        os.dup2(write, 2)
        os.close(write)
    except OSError:
        return False
    _stderr_tee = True

    def pump():
        pending = b""
        while True:
            try:
                data = os.read(read, 65536)
            except OSError:
                return
            if not data:
                return
            try:
                os.write(original, data)
            except OSError:
                pass  # the terminal gone: still drained, or the process blocks on it
            pending += data
            *lines, pending = pending.split(b"\n")
            pending = pending[-4096:]
            for line in lines:
                for watcher in list(_stderr_watchers):
                    try:
                        watcher(line)
                    except Exception:  # noqa: BLE001 - a watcher's fault must not stop the draining
                        pass

    threading.Thread(target=pump, name="plusone-stderr", daemon=True).start()
    return True


def force_key_unit():
    """The structure of an upstream key frame request (GstForceKeyUnit), parameter set and all."""
    structure = Gst.Structure.new_empty("GstForceKeyUnit")
    structure.set_value("all-headers", True)
    return structure


def h264_decoder():
    return next((name for name in H264_DECODERS if Gst.ElementFactory.find(name)), None)


@functools.lru_cache(maxsize=None)
def gpu_decoding():
    """Whether the picture is decoded, turned, converted and scaled on the integrated GPU (VA-API:
    vah264dec and vapostproc), as it is wherever it can be: at 1080p the software chain costs a core
    (12 ms a frame), and a PC with other work to do fell behind its 30 pictures a second, the delay
    growing to seconds; the GPU's costs a thirtieth of that, in the power of a low-power engine.
    PLUSONE_DECODER=software keeps the software chain."""
    if os.environ.get("PLUSONE_DECODER") == "software":
        return False
    Gst.init(None)
    if not (Gst.ElementFactory.find("vah264dec") and Gst.ElementFactory.find("vapostproc")):
        return False
    decoder = Gst.ElementFactory.make("vah264dec")  # the device opened: a missing or refusing one is found out here
    if decoder is None:
        return False
    ready = decoder.set_state(Gst.State.READY) != Gst.StateChangeReturn.FAILURE
    decoder.set_state(Gst.State.NULL)  # (disposed in READY, GStreamer complains)
    return ready


def hevc_gpu():
    """Whether H.265 is decoded on the GPU too (gpu_decoding(), and vah265dec)."""
    return gpu_decoding() and bool(Gst.ElementFactory.find("vah265dec"))


def camera_codecs():
    """The codecs this PC can decode the camera in, best first: the request's "codecs"
    (docs/CAMERA-LINK.md). HEVC when the GPU (vah265dec) or avdec_h265 can; PLUSONE_CODEC=h264
    offers only H.264 (as the display's offered_codecs, media.py)."""
    Gst.init(None)
    if os.environ.get("PLUSONE_CODEC", "").strip().lower() != "h264" and (
            hevc_gpu() or Gst.ElementFactory.find("avdec_h265")):
        return ["hevc", "h264"]
    return ["h264"]


def webrtc():
    """rtc.py, or None if this PC lacks WebRTC's pieces (webrtcbin, libnice,
    the GstWebRTC bindings): the devices then say what is missing."""
    try:
        from . import rtc
    except (ImportError, ValueError):
        return None
    Gst.init(None)  # once is enough, again is harmless
    return rtc if Gst.ElementFactory.find("webrtcbin") and Gst.ElementFactory.find("nicesrc") else None


def over_link(tablet, kind):
    """Whether a device ("camera": camlink.py, docs/CAMERA-LINK.md; "microphone":
    miclink.py, docs/MIC-LINK.md) goes over the link's media channel with this
    tablet (a channels.ChannelLink): when it advertises the feature of that name at
    version 2 or more; PLUSONE_CAMERA / PLUSONE_MICROPHONE =webrtc or =link says
    otherwise. WebRTC where there is no link (plusone_link missing, or the link of
    before)."""
    mode = os.environ.get(f"PLUSONE_{kind.upper()}", "")
    if mode == "webrtc" or channels.plusone_link is None or not isinstance(tablet, channels.ChannelLink):
        return False
    if mode == "link":
        return True
    try:
        found = next((d for d in tablet.connection.devices() if d["id"] == tablet.device), {})
    except Exception as e:  # noqa: BLE001 - not told: WebRTC, which every tablet has
        log(f"{kind}: the tablet's features are not known:", repr(e))
        return False
    features = found.get("features")
    version = features.get(kind) if isinstance(features, dict) else None
    return type(version) is int and version >= 2


def camera_over_link(tablet):
    return over_link(tablet, "camera")


def microphone_over_link(tablet):
    return over_link(tablet, "microphone")


class Feed:
    """One device's session with the tablet in use, on a thread of its own
    while wanted, made again when it drops: receiver() makes the device's
    rtc.Receiver (or pcm.PcmSender), whose offer goes over the paired link
    with the request; on_ready() once the app answered; on_problem(reason:
    "off", "permission", "background", "unavailable", "away"). by_link(use)
    makes the camera's or the microphone's session over the link instead
    (camlink.LinkReceiver, miclink.MicReceiver), when over_link() says so: no
    offer, the app answers "camera-link" or "microphone-link"."""

    def __init__(self, request, where, receiver, on_ready, on_problem, by_link=None):
        # One use (a program took the device): what the tablet's Stop holds
        # until the next (CaptureHandler.kt), whatever the requests again.
        self.request = dict(request, use=secrets.token_hex(4))
        self.where = where  # () -> (addresses, app id) of the tablet in use, or None
        self.receiver, self.on_ready, self.on_problem = receiver, on_ready, on_problem
        self.by_link = by_link
        self._wanted = threading.Event()
        self._unwanted = threading.Event()  # its opposite, to wait on
        self._link = None
        self._thread = None
        # The app id of the tablet that refused a session over the link as "unavailable" (it advertises the
        # feature and cannot serve it: no encoder, say): this feed's next sessions go over WebRTC, until the
        # tablet in use is another or the feed is started again.
        self._webrtc_for = None

    def start(self):
        if self._wanted.is_set():
            return
        self._webrtc_for = None
        self._unwanted.clear()
        self._wanted.set()
        self._thread = threading.Thread(target=self._run, name=f"plusone-{self.request['type']}", daemon=True)
        self._thread.start()

    def stop(self):
        self._wanted.clear()
        self._unwanted.set()
        tablet, self._link = self._link, None
        if tablet is not None:
            tablet.shutdown()  # the session's thread wakes, and ends it

    def _wait(self, seconds):
        self._unwanted.wait(seconds)

    def _run(self):
        kind = self.request["type"]
        while self._wanted.is_set():
            delay = self._session(kind)
            if delay:
                self._wait(delay)  # after the session's link and webrtcbin are closed
        log(f"{kind}: the tablet stopped")

    def _session(self, kind):
        """One session with the tablet in use, until it ends: seconds to
        wait before the next, or None."""
        tablet = receiver = None
        over_link = False  # this session is asked for over the link
        try:
            where = self.where()
            if self._webrtc_for is not None and (not where or where[1] != self._webrtc_for):
                self._webrtc_for = None  # another tablet: it may serve the link
            # Over the link (plus-one-link) when it runs and the app serves
            # this there (by cable too, with no address); else the link of before.
            tablet = self._link = channels.connect(where[1], kind) if where else None
            if tablet is None:
                if not where or not where[0]:
                    self.on_problem("away")
                    return RETRY
                tablet = self._link = link.connect(where[0], where[1])
            if not self._wanted.is_set():
                return None  # stopped while it connected: stop() had no link to close
            receiver = self._by_link(tablet)
            over_link = receiver is not None
            if not over_link:
                receiver = self.receiver()
            if hasattr(receiver, "peer"):
                receiver.peer = tablet.peer  # where pcm.PcmSender sends: the paired app's address
            if isinstance(tablet, channels.ChannelLink) and hasattr(receiver, "use_link"):
                receiver.use_link(tablet)  # its packets on the link's channels too
            if over_link:
                # No offer: the app opens the media channel (to receiver, by this use) and answers.
                codecs = getattr(receiver, "offered", None)  # what this PC decodes, best first
                reply = tablet.request(dict(self.request, transport="link", **({"codecs": codecs} if codecs else {})))
                if reply.get("type") != f"{kind}-link":  # "camera-link", "microphone-link"
                    raise ValueError(f"the app answered {reply.get('type')!r}")
                receiver.answer(reply)
                log(f"{kind}: from the tablet, over the link")
            else:
                reply = tablet.request(dict(self.request, sdp=receiver.offer()))
                if reply.get("type") != "answer":
                    raise ValueError(f"the app answered {reply.get('type')!r}")
                receiver.answer(str(reply.get("sdp", "")))
                log(f"{kind}: to the tablet, as it is" if kind == "speakers"
                    else f"{kind}: from the tablet, over WebRTC")
            self.on_ready()
            self._hold(kind, tablet, receiver)
            return None
        except link.Refused as e:
            if over_link and str(e) == "unavailable" and where:
                # Not "another app has it": this tablet cannot do it over the link. WebRTC, which every
                # tablet has, from the next session.
                self._webrtc_for = where[1]
                log(f"{kind}: the tablet cannot serve it over the link: over WebRTC from now on")
            log(f"{kind}: the tablet said no ({e})")
            self.on_problem(str(e))
            # Turned off or not allowed there: the user has to act; else soon.
            return REFUSED_RETRY if str(e) in ("off", "permission", "stopped") else RETRY
        except link.PairingRefused as e:
            # The tablet forgot this PC (or is another): pairing again is the user's.
            log(f"{kind}: the tablet does not know this PC ({e})")
            self.on_problem("unpaired")
            return REFUSED_RETRY
        except link.Incompatible as e:
            log(f"{kind}: {e}")
            self.on_problem("version")
            return REFUSED_RETRY
        except Exception as e:  # noqa: BLE001 - not there, not answering, or gone: again in a while
            if not self._wanted.is_set():
                return None
            log(f"{kind}: no tablet:", repr(e))
            self.on_problem("away")
            return RETRY
        finally:
            if receiver is not None:
                receiver.close()
            if tablet is not None:
                tablet.close()
            self._link = None

    def _by_link(self, tablet):
        """The session over the link if this one goes that way, else None (WebRTC,
        also when the link's media channel cannot be served)."""
        if self.by_link is None or self._webrtc_for is not None or not over_link(tablet, self.request["type"]):
            return None
        try:
            return self.by_link(self.request["use"])
        except Exception as e:  # noqa: BLE001 - WebRTC is there to fall back on
            log(f"{self.request['type']}: not over the link ({e!r}), over WebRTC")
            return None

    def _hold(self, kind, tablet, receiver):
        """While wanted, the link up (link.hold) and the media flowing: the
        app hangs up by closing it, Plus One by closing it too."""
        said, heard, last = (0, 0, 0), 0, time.monotonic()

        def flowing():
            nonlocal said, heard, last
            problem = receiver.failed()
            if problem:
                raise ConnectionError(problem)
            received, *losses = receiver.losses()
            if received > heard:
                heard, last = received, time.monotonic()
            elif time.monotonic() - last > SILENT_FOR:
                # Connected, and yet nothing comes: made again.
                raise TimeoutError(f"nothing from the tablet for {SILENT_FOR} s")
            if tuple(losses) != said:
                said = tuple(losses)
                words = getattr(receiver, "loss_text", "lost %d, asked again for %d, asked for %d key frames")
                log(f"{kind}: {received} packets, {words}" % said)

        tablet.hold(until=lambda: not self._wanted.is_set(), check=flowing, tick=1.0)


class Opened:
    """How many times a device file is open now, by anyone, from inotify's
    open and close events; on_change(count) on the main loop. baseline: how
    many of those are Plus One's own (started())."""
    IN_CLOSE_WRITE, IN_CLOSE_NOWRITE, IN_OPEN = 0x08, 0x10, 0x20

    def __init__(self, path, on_change):
        self.path = path
        self.on_change = on_change
        self.count = self.baseline = 0
        libc = ctypes.CDLL(None, use_errno=True)
        self.fd = libc.inotify_init1(os.O_NONBLOCK | os.O_CLOEXEC)
        if self.fd < 0:
            raise OSError(ctypes.get_errno(), "inotify")
        if libc.inotify_add_watch(self.fd, path.encode(), self.IN_OPEN | self.IN_CLOSE_WRITE
                                  | self.IN_CLOSE_NOWRITE) < 0:
            error = ctypes.get_errno()
            os.close(self.fd)
            raise OSError(error, "inotify")
        self.source = GLib.io_add_watch(GLib.IOChannel.unix_new(self.fd), GLib.PRIORITY_DEFAULT,
                                        GLib.IOCondition.IN, self._read)

    def drain(self):
        """The events waiting, counted now."""
        self._read(None, None)

    def started(self):
        """Plus One opened it: what is open now is Plus One's, and the
        programs' that had it open before the watch began (a Plus One
        restarted during a call), which inotify did not see open: counted
        now, or their closing would take the count below Plus One's own,
        and the next program's opening would not show."""
        self.drain()
        self.baseline = self.count
        self.count += holders(self.path)

    def _read(self, _channel, _condition):
        try:
            data = os.read(self.fd, 4096)
        except BlockingIOError:
            return True
        offset = 0
        while offset + 16 <= len(data):
            _wd, mask, _cookie, length = struct.unpack_from("iIII", data, offset)
            offset += 16 + length
            if mask & self.IN_OPEN:
                self.count += 1
            elif mask & (self.IN_CLOSE_WRITE | self.IN_CLOSE_NOWRITE):
                # Never below Plus One's own: one open before the watch, not
                # seen in /proc (another user's), closed.
                self.count = max(self.baseline, self.count - 1)
        self.on_change(self.count)
        return True

    def close(self):
        GLib.source_remove(self.source)
        os.close(self.fd)


def holders(path):
    """How many other processes have path open, as far as /proc shows."""
    count = 0
    for fds in glob.glob("/proc/[0-9]*/fd"):
        if fds == f"/proc/{os.getpid()}/fd":
            continue
        try:
            count += any(os.readlink(os.path.join(fds, fd)) == path for fd in os.listdir(fds))
        except OSError:
            pass  # gone, or not ours to look at
    return count


def holder_names(paths):
    """The names of the other processes that have one of paths open (as far
    as /proc shows): who uses the webcam, for the window."""
    names = set()
    for fds in glob.glob("/proc/[0-9]*/fd"):
        if fds == f"/proc/{os.getpid()}/fd":
            continue
        try:
            if any(os.readlink(os.path.join(fds, fd)) in paths for fd in os.listdir(fds)):
                with open(os.path.join(os.path.dirname(fds), "comm")) as f:
                    names.add(f.read().strip())
        except OSError:
            pass  # gone, or not ours to look at
    return sorted(names)


_said = set()


def said_once(line):
    """line in the log, the first time only (a state that is asked about again and again)."""
    if line not in _said:
        _said.add(line)
        log(line)


def camera_devices():
    """/dev/videoN of Plus One's v4l2loopback devices: the one it makes while the tablet answers
    (loopback.py), or, left by a Plus One that did not end cleanly or an older package's options
    (devices=2), the ones that were there."""
    found = []
    for entry in sorted(glob.glob("/sys/class/video4linux/video*")):
        try:
            with open(os.path.join(entry, "name")) as f:
                if f.read().strip().startswith(CAMERA_LABEL):
                    found.append("/dev/" + os.path.basename(entry))
        except OSError:
            pass
    return found


class Device:
    """What camera and microphone share: on and off with the switch, the
    tablet asked only while a program uses the device, and a state for the
    window: "off", "setup" (missing on this PC), "webrtc" (WebRTC missing on
    this PC), "waiting" (on, and the device not made: the tablet does not
    answer, presence.py), "ready", "in use", or why
    the tablet did not give it ("away", "tablet-off", "tablet-permission"...)."""

    def __init__(self, app, kind):
        self.app = app
        self.kind = kind
        self.state = "off"
        self.presence = None  # presence.Presence, shared (Devices): None, and the device is made at once
        self._on = False  # the switch is on (enable() to disable())
        self.feed = None
        self.users = []  # the programs using it, by name, for the window
        self._in_use = False
        self._timer = None
        self.gated = False  # seat.py: the desktop locked, or another user's in front

    def _set_state(self, state):
        if state != self.state:
            self.state = state
            self.app.devices_changed()

    def _users(self, names):
        if names != self.users:
            self.users = names
            self.app.devices_changed()

    def where(self):
        """The tablet in use's addresses and app id: from the feed's thread."""
        tablet = self.app.tablets.active()
        return (self.app.tablets.targets(tablet), tablet.app_id) if tablet else None

    def _present(self):
        """Whether the tablet answers (presence.py)."""
        return self.presence is None or self.presence.present

    def presence_changed(self, present):
        """The tablet began to answer, or stopped (on the main loop)."""

    def _problem(self, reason):
        """The tablet could not give it: "away", or the app's reason as "tablet-<reason>"."""
        state = reason if reason == "away" else "tablet-" + reason
        GLib.idle_add(once(lambda: self.feed and self._set_state(state)))

    def _used(self, in_use):
        """A program took the device, or let it go: the tablet follows, a little later."""
        if self._timer:
            GLib.source_remove(self._timer)
        self._timer = GLib.timeout_add(int(1000 * (IN_USE_AFTER if in_use else IDLE_AFTER)),
                                       once(self._settle, in_use))

    def _settle(self, in_use):
        self._timer = None
        if in_use == self._in_use or self.state in INACTIVE:
            return
        self._in_use = in_use
        if in_use:
            log(f"{self.kind}: a program uses it")
            if self.gated:
                self._set_state("locked")
                return
            self._set_state("in use")
            self._told()
            self.begin()
        else:
            log(f"{self.kind}: no program uses it")
            self.end()
            self._set_state("ready")

    def _told(self):
        """Which program turned the tablet's camera or microphone on, said
        each time (SEC-25): any program on this PC may, while the switch is on."""
        if self.kind not in ("camera", "microphone"):
            return
        title = ("A program uses the tablet's camera" if self.kind == "camera"
                 else "A program uses the tablet's microphone")
        self.app.notify(self.kind, title, "{programs}", programs=", ".join(self.users) or "?")

    def gate(self, closed):
        """seat.py: the desktop locked or another user's session in front,
        the tablet's feed pauses (no program gets its picture or sound
        meanwhile, SEC-22); open again, it goes on if a program still uses
        the device."""
        if closed == self.gated:
            return
        self.gated = closed
        if not self._in_use or self.state in INACTIVE:
            return
        if closed:
            log(f"{self.kind}: paused, the desktop is locked")
            self.end()
            self._set_state("locked")
        else:
            log(f"{self.kind}: on again")
            self._set_state("in use")
            self._told()
            self.begin()

    def begin(self):
        raise NotImplementedError

    def end(self):
        raise NotImplementedError

    def stop_feed(self):
        if self.feed:
            self.feed.stop()
            self.feed = None

    def _ready(self):
        GLib.idle_add(once(lambda: self.feed and self._set_state("in use")))

    def renew(self):
        """What a session asks for changed (the tablet in use, the noise
        reduction): one in progress is made again with it."""
        if self.feed:
            self.end()
            self.begin()


class Camera(Device):
    """The webcam: Plus One keeps writing to v4l2loopback's device while the
    switch is on (programs list it only then), black while no program uses
    it, the tablet's camera while one does.

    The writer only ever sees frames of one format, so the device is never
    asked to change (v4l2loopback refuses while a program reads: "busy"):
    the tablet's picture is decoded to it, black is one frame made once,
    written again by a timer when no picture comes: 30 times a second while
    a program has the device open, once a second otherwise (a full-rate
    black generator cost 6-12% of a core, idle)."""
    _media = None  # camlink.Media: the tablet's video channels, served while the camera is on
    _link_session = None  # the session over the link, which asks for the key frame instead of the chain

    def __init__(self, app):
        super().__init__(app, "camera")
        self.writers, self.opened = [], []
        self.frames = []
        self._black_timer = None  # (Device's _timer is the in-use one)
        self._fast = None  # the timer's pace: a program reading, or not
        self._live_at = 0.0  # monotonic time of the tablet's last frame
        self._last = None  # that frame, kept to show while the tablet's picture stalls
        self._chain = None  # the receiving chain of the session in progress (its sink takes the key frame asked for)
        self._chain_at = 0.0  # when it was made
        self._stalled_at = None  # since when the picture is missing, once STALL_AFTER seconds have passed
        self._asked_at = 0.0
        self._asks = 0  # key frames asked for since the picture went
        self._stall_timer = None
        self.restart_when_idle = False  # Devices.restart_camera
        self.loopback = loopback.Loopback()  # the module's control node: the device is made and removed through it
        self.paths = []  # the devices written to now
        self._dynamic = False  # made through the control node (else the module's options made them)
        self._down_pending = False  # the tablet is gone, and the device stays until no program reads it
        self._orphans = {}  # path -> Opened: devices that could not be removed yet, a program has them open
        self.module_old = False  # v4l2loopback is older than 0.15: no device can be made (the window says so)
        self._tries = 0  # times the device was made again after a failure (_retry_later)
        self._retry_timer = None

    def enable(self):
        self._on = True
        if self.writers:
            return
        self.decoder = h264_decoder()
        self.rtc = webrtc()
        if self.rtc is None:
            self._set_state("webrtc")
            return
        self._dynamic = self.loopback.usable()
        if not self._dynamic:
            # The package's udev rule gives the user the control node; without it the devices the
            # module's options made (an older package's) are written to as they are.
            if os.path.exists(self.loopback.control):
                said_once("camera: v4l2loopback's control is not available to this user: the package's udev "
                          "rule is missing (old package?)")
            if not camera_devices():
                # Loaded already (another program's settings): it applies after a restart.
                self._set_state("reload" if os.path.isdir("/sys/module/v4l2loopback") else "setup")
                return
        if self.decoder is None:
            self._set_state("decoder")
            return
        if not self._present():
            self._set_state("waiting")  # the device is made when the tablet answers (presence_changed)
            return
        self._up()

    def _up(self):
        """The device (made, if the control node allows) and the writers on it."""
        width, height, _bitrate = self.size = QUALITIES.get(self.app.settings.camera_quality, QUALITIES["720p"])
        self.out = (f"video/x-raw,format=YUY2,width={width},height={height},framerate={FPS}/1,"
                    f"pixel-aspect-ratio=1/1,interlace-mode=progressive,colorimetry=bt601,chroma-site=jpeg")
        # Black in YUY2: luma 16, chroma 128 (limited range, as bt601 says).
        self._black_frame = bytes((16, 128)) * (width * height)
        try:
            paths = self.paths = self._make_devices()
            for path in paths:
                # A queue of two at most, the older frame dropped: a program that reads
                # slowly (or has the device open and does not read) blocks v4l2sink,
                # and an appsrc without a limit queued every frame meanwhile (4 MB each at
                # 1080p, 30 a second: gigabytes, and seconds of lag on the webcam).
                writer = Gst.parse_launch(f"appsrc name=frames is-live=true do-timestamp=true format=time "
                                          f"max-bytes=0 max-buffers={WRITER_QUEUE} leaky-type=downstream "
                                          f"caps={self.out} ! v4l2sink device={path} sync=false")
                self.writers.append(writer)  # from now on disable() takes it down
                bus = writer.get_bus()
                bus.add_signal_watch()
                bus.connect("message::error", self._error)
                # Watched before the writer opens it, which it keeps open: what is
                # open once it plays is Plus One's, anything more another program's.
                opened = Opened(path, self._opened)
                self.opened.append(opened)
                if writer.set_state(Gst.State.PLAYING) == Gst.StateChangeReturn.FAILURE:
                    raise RuntimeError(f"cannot write to {path}")
                writer.get_state(2 * Gst.SECOND)
                opened.started()
            self.frames = [writer.get_by_name("frames") for writer in self.writers]
            self._black()  # at once: a device with nothing written is not listed
            self._pace(False)
        except loopback.Unsupported:
            # Debian's and Ubuntu's dkms module (0.12.x) has other control ioctls and no config struct, and
            # the package's options make no device (devices=0): nothing to write to. No retry: it stays so.
            said_once("camera: this v4l2loopback is older than 0.15: no webcam device can be made")
            self._teardown()
            self.module_old = True
            self._set_state("setup")
            return
        except (GLib.Error, OSError, RuntimeError) as e:
            log("camera: not on:", getattr(e, "message", None) or str(e))
            self._teardown()
            self._set_state("setup")
            self._retry_later()
            return
        self.module_old = False
        self._tries = 0
        self._set_state("ready")
        log("camera: on, as", ", ".join(paths))
        self._opened(None)  # a program that had it open already

    def _make_devices(self):
        """/dev/videoN to write to: the one made now through the control node, or the ones that
        are there (the module's options). One only, for good: any other of its label, left by a
        Plus One that did not end cleanly, is removed; if a program has it open it is written to
        (and removed with the rest)."""
        if not self._dynamic:
            return camera_devices()
        kept = []
        for path in camera_devices():
            number = loopback.number_of(path)
            try:
                self.loopback.remove(number)
                log(f"camera: {path}, left by a Plus One before, removed")
            except loopback.Unsupported:
                return self._static_device()
            except OSError as e:
                if e.errno == errno.EBUSY:
                    self._unwatch(path)
                    kept.append(path)
                elif e.errno != errno.ENODEV:
                    log(f"camera: {path} not removed:", e.strerror)
        if kept:
            for extra in kept[1:]:
                self._remove_when_free(extra, loopback.number_of(extra))
            return kept[:1]
        try:
            number = self.loopback.add(CAMERA_LABEL)
        except loopback.Unsupported:
            return self._static_device()
        path = f"/dev/video{number}"
        if not loopback.wait_for_node(path):
            self._remove([path])
            raise OSError(f"{path} did not come")
        return [path]

    def _static_device(self):
        """The module is too old to make devices (loopback.Unsupported): the one its options made, if
        there is one (packaging/debian/postinst writes devices=1 for such a module), and only that one,
        never two. None: Unsupported again."""
        found = camera_devices()
        if not found:
            raise loopback.Unsupported(errno.ENOTTY, "v4l2loopback is older than 0.15")
        said_once("camera: this v4l2loopback is older than 0.15: the device its options made is used")
        self._dynamic = False  # not ours to remove
        return found[:1]

    def _write(self, buffer):
        for frames in self.frames:
            frames.emit("push-buffer", buffer)

    def _black(self):
        """When the tablet's picture is not coming (its timer): in a session, its last
        picture for up to FREEZE_MAX seconds (a stall is a frozen picture, as on the
        display, not a black one), else black."""
        gap = time.monotonic() - self._live_at
        if self.frames and gap > LIVE_GAP:
            if self._last is not None and self.feed and gap < FREEZE_MAX:
                self._write(self._last.copy())  # the frame's memory shared, not copied
            else:
                self._last = None
                self._write(Gst.Buffer.new_wrapped(self._black_frame))
        return True

    def _pace(self, fast):
        if fast == self._fast:
            return
        self._fast = fast
        if self._black_timer:
            GLib.source_remove(self._black_timer)
        self._black_timer = GLib.timeout_add(1000 // FPS if fast else 1000, self._black)

    def disable(self):
        self._on = False
        self._tries = 0
        self.module_old = False
        self._teardown()
        self.restart_when_idle = False
        self._set_state("off")

    def _to_be_up(self):
        """Whether the device is wanted now and not there: the switch is on, the tablet answers (else
        presence_changed makes it when it does), and nothing is up."""
        return bool(self._on and self._present() and not self.writers)

    def _may_retry(self):
        """Whether the device is to be made again after it could not be: it is wanted, and not too many times."""
        return self._to_be_up() and self._tries < UP_TRIES

    def _retry_later(self):
        """_up failed (the control node or udev was slow, a transient error): again in UP_RETRY seconds."""
        if self._retry_timer is None and self._may_retry():
            self._tries += 1
            log(f"camera: the device is made again in {UP_RETRY} s ({self._tries} of {UP_TRIES})")
            self._retry_timer = GLib.timeout_add_seconds(UP_RETRY, once(self._retry))

    def _retry(self):
        self._retry_timer = None
        if self._to_be_up():  # (the tablet may have gone, or the switch been turned off, meanwhile)
            self.enable()

    def _teardown(self):
        """The writers closed and the device removed (once no program has it open)."""
        if self._retry_timer is not None:
            GLib.source_remove(self._retry_timer)
            self._retry_timer = None
        self.stop_feed()
        self._chain = self._link_session = None
        self._last = None
        if self._media is not None:
            self._media.close()
            self._media = None
        if self._black_timer:
            GLib.source_remove(self._black_timer)
        self._black_timer = self._fast = None
        for opened in self.opened:
            opened.close()
        for writer in self.writers:
            writer.get_bus().remove_signal_watch()
            writer.set_state(Gst.State.NULL)  # (closed: the device can be removed)
        self.writers, self.opened, self.frames = [], [], []
        self._in_use = False
        self._down_pending = False
        self._users([])
        paths, self.paths = self.paths, []
        if self._dynamic:
            self._remove(paths)

    # -- the device comes and goes with the tablet's answers (presence.py) -----------------------
    def presence_changed(self, present):
        if not self._on:
            return
        if present:
            self._down_pending = False  # it stayed, a program was reading it: nothing to make again
            if not self.writers:
                self._tries = 0
                self.enable()
        elif self.writers:
            if self._reading():
                # Removing it would break the program: the last picture (or black) is written
                # meanwhile, and the device goes when the last one lets go (_opened).
                self._down_pending = True
                log("camera: the tablet does not answer: the device stays while a program reads it")
            else:
                self._leave()

    def _reading(self):
        return any(opened.count > opened.baseline for opened in self.opened)

    def _leave(self):
        """The tablet does not answer, and no program has the device: it goes."""
        if self._on and self.writers and not self._present() and not self._reading():
            log("camera: the tablet does not answer: the device is removed")
            self._teardown()
            self._set_state("waiting")

    def _remove(self, paths):
        for path in paths:
            number = loopback.number_of(path)
            try:
                self.loopback.remove(number)
            except OSError as e:
                if e.errno == errno.EBUSY:
                    self._remove_when_free(path, number)  # a program opened it meanwhile
                elif e.errno != errno.ENODEV:
                    log(f"camera: {path} not removed:", e.strerror)

    def _remove_when_free(self, path, number):
        """A program has the device open and nothing writes to it any more (Plus One is
        switched off, or exits): it goes when the last lets go, as inotify says (no polling)."""
        if path in self._orphans:
            return
        try:
            watch = Opened(path, lambda _count: GLib.idle_add(once(self._free, path, number)))
        except OSError:
            return  # not watched: the next start removes it
        watch.count = holders(path)
        self._orphans[path] = watch
        log(f"camera: {path} stays while a program has it open")
        self._free(path, number)

    def _free(self, path, number):
        watch = self._orphans.get(path)
        if watch is None or watch.count > 0:
            return
        try:
            self.loopback.remove(number)
        except OSError as e:
            if e.errno == errno.EBUSY:
                return  # another program, since: its close is the next event
        self._unwatch(path)
        log(f"camera: {path} removed")

    def _unwatch(self, path):
        watch = self._orphans.pop(path, None)
        if watch is not None:
            watch.close()

    def _opened(self, _count):
        reading = self._reading()
        if self._down_pending and not reading:
            GLib.idle_add(once(self._leave))  # (not from inside the watch's own event)
        if self.frames:
            self._pace(reading)
        self._users(holder_names([opened.path for opened in self.opened]) if reading else [])
        self._used(reading)

    def begin(self):
        settings = self.app.settings
        width, height, bitrate = QUALITIES.get(settings.camera_quality, QUALITIES["720p"])
        request = {"type": "camera", "facing": settings.camera_facing, "width": width, "height": height,
                   "fps": FPS, "bitrate": bitrate}
        self.feed = Feed(request, self.where, self._receiver, self._ready, self._problem, by_link=self._by_link)
        self.feed.start()

    def end(self):
        self.stop_feed()
        self._live_at = 0.0  # black at the next tick, not half a second later
        self._last = None
        self._chain = self._link_session = None
        self._stalled_at = None
        self._asks = 0
        if self.restart_when_idle:
            GLib.idle_add(once(self.app.devices.restart_camera))  # its new size, now

    def _receiver(self):
        """The tablet's video, decoded at the device's size and format, into the writers."""
        self._link_session = None  # (one of a session before, over the link, is not this one's)
        return self.rtc.Receiver("video", self._on_pad)

    def _by_link(self, use):
        """The tablet's video over the link: a session whose frames are decoded as
        WebRTC's are. The channel it opens is served for as long as the camera is on."""
        if not self.feed:
            raise RuntimeError("the camera is off")  # stopped meanwhile: no channels served again
        if self._media is not None and not self._media.alive():
            # plus-one-link restarted: its events' thread returned, and nothing is served any more.
            log("camera: the link's media service ended: made again")
            self._media.close()
            self._media = None
        if self._media is None:
            media = camlink.Media()
            media.start()
            self._media = media
        self._link_session = camlink.LinkReceiver(
            self._media, use, lambda codec: self._decode_tail(rotate=True, codec=codec), self._new_chain,
            offered=camera_codecs())
        return self._link_session

    def _decode_tail(self, rotate=False, codec="h264"):
        """From the access units to the writers' format: the end of both chains. rotate: an
        element named "rotate" after the decoder, for the tablet's own rotation (the link's
        frames come as the sensor gave them; WebRTC's are upright). codec: "h264", or
        "hevc" (the link's only)."""
        end = f"! videorate drop-only=true ! {self.out} ! appsink name=decoded emit-signals=true sync=false max-buffers=2 drop=true"
        hevc = codec == "hevc"
        parse = "h265parse" if hevc else "h264parse"
        if hevc_gpu() if hevc else gpu_decoding():
            # Decoded, turned (rotate), converted and scaled with borders in the GPU, once.
            return (f"{parse} ! {'vah265dec' if hevc else 'vah264dec'} ! vapostproc{' name=rotate' if rotate else ''} "
                    f"add-borders=true {end}")
        decoder = "avdec_h265" if hevc else self.decoder
        decoder = f"{decoder} output-corrupt=false" if decoder.startswith("avdec_") else decoder
        flip = " ! videoflip name=rotate method=none" if rotate else ""
        return f"{parse} ! {decoder}{flip} ! videoconvert ! videoscale add-borders=true {end}"

    def _on_pad(self, receiver, pad):
        # Nothing before a key frame, a new one asked for (PLI) after a loss,
        # and no frame the decoder knows to be broken. videorate only drops
        # (the tablet sending more than 30): holding each frame until the
        # next, to repeat it should none come, was a frame (33 ms) late.
        self._new_chain(self.rtc.link(receiver.pipeline, pad, f"rtph264depay wait-for-keyframe=true "
                                                              f"request-keyframe=true ! {self._decode_tail()}"))

    def _new_chain(self, chain):
        """The session's receiving chain is up: its pictures to the writers, and the
        picture watched."""
        chain.get_by_name("decoded").connect("new-sample", self._decoded_frame)
        self._chain, self._chain_at, self._stalled_at = chain, time.monotonic(), None
        if self._stall_timer is None:
            self._stall_timer = GLib.timeout_add(500, self._watch_picture)

    def _watch_picture(self):
        """Its timer: no picture for STALL_AFTER seconds while the session is up, a
        key frame again (and a line in the log, with how long it took)."""
        if not self._chain:
            self._stall_timer = None
            return False  # no session: the timer goes, the next one makes it again
        now = time.monotonic()
        gap = now - max(self._live_at, self._chain_at)
        if gap > STALL_AFTER:
            if self._stalled_at is None:
                self._stalled_at = now - gap
                log(f"camera: no picture for {gap:.1f} s: asking for a key frame")
            if now - self._asked_at >= min(ASK_EVERY * 2 ** self._asks, ASK_MOST):
                self._asked_at = now
                self._asks += 1
                self._key_frame()
        elif self._stalled_at is not None:
            log(f"camera: the picture is back after {now - self._stalled_at:.1f} s")
            self._stalled_at = None
            self._asks = 0
        return True

    def _key_frame(self):
        """A key frame from the tablet: over the link, its session asks on the control
        channel; with WebRTC, upstream from the chain's sink, as the depayloader
        does after a loss (webrtcbin sends the PLI)."""
        session = self._link_session  # (another thread sets it to None when the session ends)
        if session is not None:
            session.request_key_frame()
            return
        pad = self._chain.get_static_pad("sink") if self._chain else None
        if pad is not None:
            event = Gst.Event.new_custom(Gst.EventType.CUSTOM_UPSTREAM, force_key_unit())
            pad.push_event(event)

    def _decoded_frame(self, sink):
        # The writer's own time on it (do-timestamp), not the session's.
        source = sink.emit("pull-sample").get_buffer()
        if self._link_session is not None:
            self._link_session.decoded(source.pts)  # (the frames in the decoder, counted; and the delay, when asked)
        # Into memory of its own, here, on the decoder's thread: what the GPU decodes into is the
        # GPU driver's, and the writers (another thread, a queue of two, the picture kept for a stall)
        # read it later, while the session's pipeline may be taken down: Intel's driver went down
        # in the writer's thread (iHD_drv_video, a segfault that took the whole app with it).
        ok, info = source.map(Gst.MapFlags.READ)
        if not ok:
            return Gst.FlowReturn.OK
        try:
            buffer = Gst.Buffer.new_wrapped(bytes(info.data))
        finally:
            source.unmap(info)
        self._live_at = time.monotonic()
        if self.feed:
            self._last = buffer
            self._write(buffer)
        return Gst.FlowReturn.OK

    def _error(self, bus, message):
        error, _debug = message.parse_error()
        log("camera:", error.message)


class AudioDevice(Device):
    """What microphone and speakers share: a virtual PipeWire node (a null
    sink, NAME) made while the switch is on, and the programs that use it,
    known from its links (pw-link) and named by pw-dump. Subclasses say
    what the node is (CLASS, CHANNELS, DESCRIPTION), which links are a
    program using it (ours()) and who they are (users_of())."""

    NAME = CLASS = DESCRIPTION = None
    CHANNELS = ("1", "mono")
    NEEDS = "webrtc"  # what else it needs: WebRTC for GStreamer, or python3-cryptography
    # Programs' streams that pause and play again while linked to it (a
    # paused video): watched (pactl subscribe), so a paused one stops using it.
    WATCH_PAUSES = False

    def __init__(self, app, kind):
        super().__init__(app, kind)
        self.module = None
        self.links = collections.Counter()  # ours (), by ports: counted()
        self.watch = None
        self.pauses = None  # pactl subscribe, when WATCH_PAUSES
        self._asked = 0  # the last look at who uses it (pw-dump), its number
        self._leave_pending = False  # the tablet is gone, and the node stays until no program is linked to it

    def enable(self):
        self._on = True
        if self.module:
            return
        if self.NEEDS == "webrtc":
            self.rtc = webrtc()
            if self.rtc is None:
                self._set_state("webrtc")
                return
        elif importlib.util.find_spec("cryptography") is None:
            self._set_state("setup")
            return
        if not all(shutil.which(tool) for tool in ("pactl", "pw-link", "pw-dump")):
            self._set_state("setup")
            return
        if not self._present():
            self._set_state("waiting")  # the node is made when the tablet answers (presence_changed)
            return
        self._create()

    def _create(self):
        unload_stale(self.NAME)
        try:
            # No rate of its own: it follows the graph's (Bluetooth headphones
            # run theirs at 44.1 kHz, and a 48 kHz source went silent in it).
            out = subprocess.run(["pactl", "load-module", "module-null-sink", f"sink_name={self.NAME}",
                                  f"media.class={self.CLASS}", f"channels={self.CHANNELS[0]}",
                                  f"channel_map={self.CHANNELS[1]}",
                                  f"sink_properties=\"device.description='{self.DESCRIPTION}'\""],
                                 capture_output=True, text=True, timeout=5, check=True).stdout
            self.module = out.strip()
        except (OSError, subprocess.SubprocessError) as e:
            log(f"{self.kind}: no PipeWire node:", repr(e))
            self._set_state("setup")
            return
        self._watch_links()
        self._set_state("ready")
        log(f"{self.kind}: on, as", self.NAME)

    def disable(self):
        self._on = False
        self._leave_pending = False
        self.end()
        if self.watch:
            self.watch.force_exit()
            self.watch = None
        if self.pauses:
            self.pauses.force_exit()
            self.pauses = None
        if self.module:
            try:
                subprocess.run(["pactl", "unload-module", self.module], capture_output=True, timeout=5)
            except (OSError, subprocess.SubprocessError) as e:
                log(f"{self.kind}: its node not removed:", repr(e))
            self.module = None
        self.links.clear()
        self._in_use = False
        self._set_state("off")

    # -- the node comes and goes with the tablet's answers (presence.py) -----------------------
    def presence_changed(self, present):
        if not self._on:
            return
        if present:
            self._leave_pending = False  # it stayed, a program was linked to it
            if not self.module:
                self.enable()
        elif self.module:
            if self.links:
                # Unloaded, the program would lose its microphone or output under it: it goes
                # when the last link does (_line).
                self._leave_pending = True
                log(f"{self.kind}: the tablet does not answer: its node stays while a program is linked to it")
            else:
                self._leave()

    def _leave(self):
        """The tablet does not answer, and no program is linked to the node: it goes."""
        if self._on and self.module and not self._present() and not self.links:
            log(f"{self.kind}: the tablet does not answer: its node is unloaded")
            self.disable()  # all that switching off does (the subclasses' too), but the switch stays on
            self._on = True
            self._set_state("waiting")

    def ours(self, link):
        """Whether link (output port, input port) is a program using it."""
        raise NotImplementedError

    def users_of(self, objects):
        """The programs using it, by name, from pw-dump's objects."""
        raise NotImplementedError

    # -- who uses it -------------------------------------------------------------
    def _watch_links(self):
        """pw-link tells each link made or removed."""
        self._parser = LinkParser()
        self.watch = Gio.Subprocess.new(["pw-link", "--monitor", "--links", "--output"],
                                        Gio.SubprocessFlags.STDOUT_PIPE | Gio.SubprocessFlags.STDERR_SILENCE)
        self._lines = Gio.DataInputStream.new(self.watch.get_stdout_pipe())
        self._lines.read_line_async(GLib.PRIORITY_DEFAULT, None, self._line, self.watch)
        if self.WATCH_PAUSES:
            # Events only (nothing polled): a stream made, changed (paused,
            # played again) or gone; who uses it is looked at again then.
            try:
                self.pauses = Gio.Subprocess.new(["pactl", "subscribe"],
                                                 Gio.SubprocessFlags.STDOUT_PIPE | Gio.SubprocessFlags.STDERR_SILENCE)
            except GLib.Error as e:
                log(f"{self.kind}: pauses not watched:", e.message)
                return
            events = Gio.DataInputStream.new(self.pauses.get_stdout_pipe())
            events.read_line_async(GLib.PRIORITY_DEFAULT, None, self._event, self.pauses)

    def _event(self, stream, result, pauses):
        try:
            line, _length = stream.read_line_finish_utf8(result)
        except GLib.Error:
            line = None
        if line is None or pauses is not self.pauses:
            return  # switched off, or PipeWire went (the links' watch handles that)
        if "sink-input" in line and self.links:
            self._look_again()
        if (on_event := getattr(self, "_on_event", None)) is not None:
            on_event(line)
        stream.read_line_async(GLib.PRIORITY_DEFAULT, None, self._event, pauses)

    def _on_event(self, line):
        """Each line pactl subscribe says (the sink's own changes among them)."""

    def _look_again(self):
        """Who uses it, now and once more a moment later: a stream played
        again (or made anew, as Chrome does after a pause) is told, and
        linked, before PipeWire runs its node, still "idle" then; looked at
        only once, a video played again after a pause went unheard."""
        self._who_records()
        for later in (AGAIN_AFTER_EVENT, 3 * AGAIN_AFTER_EVENT):
            GLib.timeout_add(later, once(lambda: self.links and self._who_records()))

    def _line(self, stream, result, watch):
        try:
            line, _length = stream.read_line_finish_utf8(result)
        except GLib.Error:
            line = None
        if watch is not self.watch:
            return  # switched off
        if line is None:
            # pw-link ended by itself: PipeWire was restarted, and the node
            # went with it. Made again once PipeWire is back.
            log(f"{self.kind}: PipeWire went away")
            self.module = None  # gone; its number may be another module's by now
            self.disable()
            GLib.timeout_add_seconds(RETRY, once(self._come_back))
            return
        changed = self._parser(line)
        if changed:
            sign, link = changed
            if self.ours(link):
                counted(self.links, sign, link)
                if self._leave_pending and not self.links:
                    self._leave()  # the last program let go of it
                    if self.module is None:
                        return  # the node is gone, and its watch with it
                    # Else it stayed (the tablet answers again): the watch goes on.
                self._look_again()
        stream.read_line_async(GLib.PRIORITY_DEFAULT, None, self._line, watch)

    def _who_records(self):
        """Whether a program uses it, from what pw-dump says of the streams
        linked to it (users_of())."""
        if not self.links:
            self._asked += 1  # an answer still coming is out of date
            self._used(False)
            return
        self._asked += 1
        dump = Gio.Subprocess.new(["pw-dump"], Gio.SubprocessFlags.STDOUT_PIPE | Gio.SubprocessFlags.STDERR_SILENCE)
        dump.communicate_utf8_async(None, None, self._dumped, (self.watch, self._asked))

    def _dumped(self, dump, result, asked):
        try:
            _ok, out, _err = dump.communicate_utf8_finish(result)
            names = self.users_of(pw_objects(out))
        except (GLib.Error, ValueError, TypeError, AttributeError) as e:
            log(f"{self.kind}: who uses it, not known:", repr(e))
            names = ["?"] * sum(self.links.values())  # as if each were a program's
        if asked == (self.watch, self._asked):
            self._users(sorted(set(n for n in names if n != "?")))
            self._used(bool(names))

    def _come_back(self):
        self.app.devices.apply()
        if self.state == "setup":
            GLib.timeout_add_seconds(RETRY, once(self._come_back))  # PipeWire not back yet


class Microphone(AudioDevice):
    """The microphone: a virtual PipeWire source (a null node that programs
    see as a microphone only), which a stream of Plus One's is linked into
    while a program records. About 30 ms on the PC (a pipe source was 170
    and grew with each burst of Wi-Fi); never more than MIC_BEHIND waits."""

    NAME, CLASS, DESCRIPTION = MIC_NAME, "Audio/Source/Virtual", "Tablet microphone (Plus One)"

    def __init__(self, app):
        super().__init__(app, "microphone")
        self._streams = itertools.count(1)
        self._underruns = Underruns()
        self._light = False  # DeepFilterNet could not keep up: the tablet's noise reduction until Plus One restarts
        self._overloaded_asked = False

    def _watch_underruns(self):
        if self._light:
            return
        self._underruns.clear()
        self._overloaded_asked = False
        watch_stderr(self._stderr_line)

    def _stderr_line(self, line):
        # On the stderr pump's thread: counted here, acted on in the main loop.
        if UNDERRUN in line and self.feed and not self._light and self._underruns.note(time.monotonic()) \
                and not self._overloaded_asked:
            self._overloaded_asked = True
            GLib.idle_add(self.overloaded)

    def overloaded(self):
        """The noise reduction is late, and would take the process down: the
        session again without it, the tablet's own noise reduction in its place."""
        if self.feed and not self._light:
            log("microphone: the noise reduction cannot keep up with this PC: the tablet's instead "
                "(neural again after Plus One restarts)")
            self._light = True
            self.renew()
        return False

    def ours(self, link):
        return link[0].startswith(MIC_NAME + ":")  # a program recording: a link from its ports

    def users_of(self, objects):
        # A level meter's ("Peak detect": GNOME Settings' Sound panel,
        # pavucontrol) does not count, or an open Sound panel would keep the
        # tablet's microphone on, only to show a level.
        return recorders(objects)

    # -- the tablet's sound into the source ---------------------------------------
    def begin(self):
        self.chain, self.noise = voice("light" if self._light else self.app.settings.microphone_noise)
        log(f"microphone: noise reduction {self.noise}")
        if self.noise == "neural":
            self._watch_underruns()
        # The tablet's libwebrtc takes the noise out only for "light": twice
        # (it and DeepFilterNet) took the voice's edges too.
        request = {"type": "microphone", "noise_reduction": self.noise == "light"}
        self.feed = Feed(request, self.where, self._receiver, self._ready, self._problem, by_link=self._by_link)
        self.feed.start()

    def end(self):
        self.stop_feed()

    def disable(self):
        super().disable()
        media, self._media = self._media, None
        if media is not None:
            media.close()  # the tablet's media channels are served while the microphone is on

    _media = None  # camlink.Media("mic-media"): started by the first session over the link

    def _receiver(self):
        """The tablet's sound, decoded into a stream of Plus One's, linked into
        the source by hand (nothing else plays it). webrtcbin's jitter buffer
        puts the packets back in order and evens out the Wi-Fi's timing; one
        still missing the decoder conceals."""
        return self.rtc.Receiver("audio", self._on_pad)

    def _by_link(self, use):
        """The tablet's sound over the link (miclink.py): a session whose packets are
        put in order and decoded into the chain WebRTC's are."""
        if not self.feed:
            raise RuntimeError("the microphone is off")  # stopped meanwhile: no channels served again
        if self._media is not None and not self._media.alive():
            log("microphone: the link's media service ended: made again")  # (plus-one-link restarted)
            self._media.close()
            self._media = None
        if self._media is None:
            media = camlink.Media(miclink.FEATURE)
            media.start()
            self._media = media
        name, tail = self._decode_tail()
        session = miclink.MicReceiver(self._media, use, tail, lambda pipeline: self._link_stream(session, name))
        return session

    def _decode_tail(self):
        """The stream's name and the end of both chains, after the decoder: the noise
        taken out if neural, the level set (voice()), into PipeWire. A name of its own:
        linked by name, and the last session's stream may still be there for a moment
        (or a second one of this session's)."""
        name = f"{MIC_FEED}-{next(self._streams)}"
        return name, (f"audioconvert ! audioresample "
                      f"! audio/x-raw,format=F32LE,rate=48000,channels=1 ! {self.chain} "
                      f"! audioconvert dithering=none ! audio/x-raw,format=S16LE,rate=48000,channels=1 "
                      f"! queue max-size-time={MIC_BEHIND} max-size-buffers=0 max-size-bytes=0 leaky=downstream "
                      # As it comes, not by the pipeline's clock (not PipeWire's: the sink
                      # came after webrtcbin started). PipeWire is asked to read 10 ms at
                      # a time: each 20 ms packet lasts it two reads. At its usual 21.3 ms
                      # a packet was always 64 samples short, and the source went silent.
                      f"! pipewiresink sync=false stream-properties=\"props,node.name={name},"
                      f"node.autoconnect=false,media.type=Audio,node.latency=480/48000\"")

    def _link_stream(self, receiver, name):
        # Its ports show once sound flows: waited for on another thread. Not
        # linked, the program would hear nothing: the session is made again.
        threading.Thread(target=lambda: link_feed(name) or receiver.fail("could not link Plus One's stream "
                                                                         "into the source"), daemon=True).start()

    def _on_pad(self, receiver, pad):
        name, tail = self._decode_tail()
        self.rtc.link(receiver.pipeline, pad, f"rtpopusdepay ! {miclink.DECODER} ! {tail}")
        self._link_stream(receiver, name)


def link_feed(name, wait=5):
    """Links Plus One's stream (node name) into the microphone's source, once
    PipeWire shows its ports: True if done."""
    deadline = time.monotonic() + wait
    while time.monotonic() < deadline:
        outputs = subprocess.run(["pw-link", "--output"], capture_output=True, text=True).stdout.split()
        inputs = subprocess.run(["pw-link", "--input"], capture_output=True, text=True).stdout.split()
        feed = [p for p in outputs if p.startswith(name + ":output")]
        source = [p for p in inputs if p.startswith(MIC_NAME + ":")]
        if feed and source:
            return subprocess.run(["pw-link", feed[0], source[0]], capture_output=True).returncode == 0
        time.sleep(0.05)
    return False


def recorders(objects):
    """The programs whose streams record from the microphone's source, in
    pw-dump's objects (links from it, to streams other than level meters'),
    by name; one entry per stream."""
    nodes = {o.get("id"): (o.get("info") or {}).get("props") or {}
             for o in objects if o.get("type") == "PipeWire:Interface:Node"}
    source = {id for id, props in nodes.items() if props.get("node.name") == MIC_NAME}
    found = []
    for o in objects:
        info = o.get("info") or {}
        if o.get("type") == "PipeWire:Interface:Link" and info.get("output-node-id") in source:
            props = nodes.get(info.get("input-node-id"), {})
            if props.get("stream.monitor") not in (True, "true", "1"):
                found.append(str(props.get("application.name") or props.get("node.name") or "?"))
    return found


def default_sink():
    """The output programs play to now, or None."""
    try:
        return subprocess.run(["pactl", "get-default-sink"], capture_output=True, text=True, timeout=5).stdout.strip()
    except (OSError, subprocess.SubprocessError):
        return None


def make_default_sink(name):
    """name the output programs play to (what GNOME's Sound settings set)."""
    try:
        subprocess.run(["pactl", "set-default-sink", name], capture_output=True, timeout=5)
    except (OSError, subprocess.SubprocessError) as e:
        log("speakers: not made the output:", repr(e))


class BluetoothAudio:
    """The tablet's own Bluetooth audio, off while the tablet is this PC's
    speakers (l15): else Android sends the tablet's sound to the PC over
    A2DP, the PC's default output (the tablet) plays it, and round. Off as
    Bluetooth goes: BlueZ disconnects the tablet's A2DP source, and Android
    plays on its own speaker again (PipeWire's card profile "off" was not
    enough: the A2DP link stayed, Android kept sending on it, and the PC
    dropped it: nothing heard at all). Looked at when BlueZ says a device
    connected or an audio transport came, while the speakers are on (no
    timer: nothing wakes while Bluetooth does nothing); connected again when
    they go, and at the next start after a crash (STATE)."""

    SETTLE = 300  # ms: the events of one connection come together, looked at once
    A2DP_SOURCE = "0000110a-0000-1000-8000-00805f9b34fb"  # the tablet's role: it sends
    STATE = os.path.join(GLib.get_user_state_dir(), "plus-one", "bluetooth-audio.json")

    def __init__(self, tablet_name):
        self.tablet_name = tablet_name  # () -> the tablet in use's name (its Bluetooth one), or None
        self._bus = None
        self._subscriptions = []
        self._soon = None

    def hold(self):
        """Watched from now; looked at now too (the tablet in use may be another since)."""
        if self._subscriptions:
            self._check()
            return
        try:
            self._bus = Gio.bus_get_sync(Gio.BusType.SYSTEM, None)
        except GLib.Error as e:
            log(f"speakers: Bluetooth not watched: {e.message}")
            self._bus = None
        if self._bus is not None:
            # A device connecting (its "Connected" changes), or an audio
            # transport made: the only ways its A2DP comes up.
            self._subscriptions = [
                self._bus.signal_subscribe("org.bluez", "org.freedesktop.DBus.Properties", "PropertiesChanged", None,
                                           "org.bluez.Device1", Gio.DBusSignalFlags.NONE, self._changed),
                self._bus.signal_subscribe("org.bluez", "org.freedesktop.DBus.ObjectManager", "InterfacesAdded", None,
                                           None, Gio.DBusSignalFlags.NONE, self._added)]
        self._check()

    def release(self):
        if self._soon is not None:
            GLib.source_remove(self._soon)
            self._soon = None
        for subscription in self._subscriptions:
            self._bus.signal_unsubscribe(subscription)
        self._subscriptions, self._bus = [], None
        self.restore()

    def _changed(self, _bus, _sender, _path, _interface, _signal, parameters):
        if "Connected" in parameters.unpack()[1]:
            self._later()

    def _added(self, _bus, _sender, _path, _interface, _signal, parameters):
        if "org.bluez.MediaTransport1" in parameters.unpack()[1]:
            self._later()

    def _later(self):
        if self._soon is None:
            self._soon = GLib.timeout_add(self.SETTLE, self._looked)

    def _looked(self):
        self._soon = None
        self._check()
        return False

    def _check(self):
        name = self.tablet_name()
        if not name:
            return  # no tablet in use: no device to match (None would match one with no name)
        objects = _bluez_objects()
        for path, interfaces in objects.items():
            device = interfaces.get("org.bluez.Device1")
            if not device or not device.get("Connected") or name not in (device.get("Name"), device.get("Alias")):
                continue
            # Its A2DP up: a media transport of the device's.
            if not any(p.startswith(path + "/") and "org.bluez.MediaTransport1" in i for p, i in objects.items()):
                continue
            self._save(path)
            log(f"speakers: {name}'s own Bluetooth audio disconnected: no sound round and round")
            _bluez_call(path, "DisconnectProfile", self.A2DP_SOURCE)

    @classmethod
    def restore(cls):
        """Each A2DP disconnected connected again (also after a crash)."""
        try:
            with open(cls.STATE) as f:
                saved = json.load(f)
        except (OSError, ValueError):
            return
        for path in saved if isinstance(saved, list) else []:
            if isinstance(path, str) and path.startswith("/org/bluez/"):
                _bluez_call(path, "ConnectProfile", cls.A2DP_SOURCE)
                log("speakers: the tablet's Bluetooth audio connected again")
        try:
            os.remove(cls.STATE)
        except OSError:
            pass

    def _save(self, path):
        try:
            with open(self.STATE) as f:
                saved = json.load(f)
        except (OSError, ValueError):
            saved = []
        if not isinstance(saved, list):
            saved = []
        if path not in saved:
            saved.append(path)
            os.makedirs(os.path.dirname(self.STATE), exist_ok=True)
            with open(self.STATE, "w") as f:
                json.dump(saved, f)


def _bluez_objects():
    try:
        bus = Gio.bus_get_sync(Gio.BusType.SYSTEM, None)
        return bus.call_sync("org.bluez", "/", "org.freedesktop.DBus.ObjectManager", "GetManagedObjects", None,
                             None, Gio.DBusCallFlags.NONE, 5000, None).unpack()[0]
    except GLib.Error:
        return {}


def _bluez_call(path, method, uuid):
    """Device1.method(uuid), not waited for (connecting takes seconds)."""
    try:
        bus = Gio.bus_get_sync(Gio.BusType.SYSTEM, None)
        bus.call("org.bluez", path, "org.bluez.Device1", method, GLib.Variant("(s)", (uuid,)), None,
                 Gio.DBusCallFlags.NONE, 20000, None, lambda b, r, _data: _bluez_done(b, r, method), None)
    except GLib.Error as e:
        log(f"speakers: Bluetooth {method}: {e.message}")


def _bluez_done(bus, result, method):
    try:
        bus.call_finish(result)
    except GLib.Error as e:
        log(f"speakers: Bluetooth {method}: {e.message}")


class Speakers(AudioDevice):
    """The tablet's speakers: a virtual PipeWire sink ("Tablet speakers"),
    which Plus One captures and sends to the tablet as it is (pcm.PcmSender)
    while a program plays into it, and nothing otherwise."""

    NAME, CLASS, DESCRIPTION = SPEAKERS_NAME, "Audio/Sink", "Tablet speakers (Plus One)"
    CHANNELS = ("2", "front-left,front-right")
    NEEDS = "cryptography"
    WATCH_PAUSES = True

    def __init__(self, app):
        super().__init__(app, "speakers")
        self._sender_now = None  # the PcmSender made last (its gain, volume_changed)
        self._volume_due = False
        self.bluetooth = BluetoothAudio(lambda: (self.app.tablets.active() or types.SimpleNamespace(name=None)).name)

    # The output the user picked, across Plus One's restarts (an update's):
    # with the sink gone for a moment, the PC's sound went to the next one
    # (earbuds, say) and stayed there.
    WAS_OUTPUT = os.path.join(GLib.get_user_state_dir(), "plus-one", "speakers-were-the-output")

    def _on_event(self, line):
        # The sink changed (its volume turned at the PC's keys, say): its gain told again,
        # once the changes stop for a moment (a volume dragged says many).
        if self.module and "'change' on sink #" in line and not self._volume_due:
            self._volume_due = True
            GLib.timeout_add(VOLUME_AFTER, once(self._volume_now))

    def _volume_now(self):
        self._volume_due = False
        threading.Thread(target=self.volume_changed, daemon=True).start()  # (pactl: not on the main loop)

    @staticmethod
    def sink_gain():
        """The sink's volume as the gain it applies (PipeWire's cubic: 24 % is
        -37 dB), 0 muted; None if unknown."""
        try:
            volume = subprocess.run(["pactl", "get-sink-volume", SPEAKERS_NAME], capture_output=True, text=True,
                                    timeout=5).stdout
            muted = subprocess.run(["pactl", "get-sink-mute", SPEAKERS_NAME], capture_output=True, text=True,
                                   timeout=5).stdout
        except (OSError, subprocess.SubprocessError):
            return None
        levels = [int(level) for level in re.findall(r"(\d+)%", volume)]
        if not levels:
            return None
        if re.search(r"\b(yes|sì|si)\b", muted.lower()):
            return 0.0
        return min(1.0, (sum(levels) / len(levels) / 100.0) ** 3)

    def volume_changed(self):
        """The PC's volume is the sink's: what the sink takes off is put back
        before the 16 bits (full scale on the way: a signal at -37 dB left 8
        bits and the tablet's silence gate) and told to the tablet, which
        applies it as its track's volume, in float, as the PC chose."""
        sender = self._sender_now
        gain = self.sink_gain()
        if sender is not None and gain is not None:
            sender.set_gain(gain)

    def enable(self):
        super().enable()
        if self.module:
            self.bluetooth.hold()
            if os.path.exists(self.WAS_OUTPUT):
                make_default_sink(SPEAKERS_NAME)
                os.remove(self.WAS_OUTPUT)

    def disable(self):
        # Also when the tablet is gone (AudioDevice._leave): the PC's sound goes to its own output,
        # and comes back to this one when the tablet answers again.
        if self.module and default_sink() == SPEAKERS_NAME:
            os.makedirs(os.path.dirname(self.WAS_OUTPUT), exist_ok=True)
            open(self.WAS_OUTPUT, "w").close()
        super().disable()
        self.bluetooth.release()

    def ours(self, link):
        return link[1].startswith(SPEAKERS_NAME + ":playback_")  # a program playing: a link into it

    def users_of(self, objects):
        return players(objects)

    def begin(self):
        self.feed = Feed({"type": "speakers"}, self.where, self._sender, self._ready, self._problem)
        self.feed.start()

    def end(self):
        self.stop_feed()

    def _sender(self):
        from .pcm import PcmSender
        # What plays into the sink, from its monitor, at the graph's own
        # pace (PcmSender cuts it in 5 ms packets whatever comes). Not 5 ms
        # forced on the whole graph: Chrome's playback, writing in larger
        # pieces, stopped itself after about 10 s at that (Firefox did not),
        # and every program's sound woke the CPU four times as often.
        sender = PcmSender(f"pipewiresrc target-object={SPEAKERS_NAME} do-timestamp=true "
                           f"stream-properties=\"props,stream.capture.sink=true,"
                           f"node.name=plusone-speakers-feed\"")
        self._sender_now = sender
        gain = self.sink_gain()
        if gain is not None:
            sender.set_gain(gain)
        return sender


def pw_objects(text):
    """pw-dump's objects. It prints one JSON array, and while the graph
    changes (a stream starting) more arrays after it, of what changed: each
    object as last told, those removed (info null) left out."""
    decoder, at, objects = json.JSONDecoder(), 0, {}
    while True:
        while at < len(text) and text[at].isspace():
            at += 1
        if at >= len(text):
            break
        document, at = decoder.raw_decode(text, at)
        for o in document if isinstance(document, list) else ():
            if isinstance(o, dict):
                objects[o.get("id")] = o
    return [o for o in objects.values() if o.get("info") is not None]


def players(objects):
    """The programs whose streams play into the speakers' sink, in pw-dump's
    objects (links to it), by name; one entry per stream. A stream linked
    but paused (a video paused, its tab still open: node state "idle") is
    no program playing: the tablet need not stay awake for it. The sink
    drives itself (node.driver), so a stream playing runs whether the
    tablet takes its sound yet or not."""
    nodes = {o.get("id"): o.get("info") or {} for o in objects if o.get("type") == "PipeWire:Interface:Node"}
    sink = {id for id, info in nodes.items() if (info.get("props") or {}).get("node.name") == SPEAKERS_NAME}
    found = []
    for o in objects:
        info = o.get("info") or {}
        if o.get("type") == "PipeWire:Interface:Link" and info.get("input-node-id") in sink:
            node = nodes.get(info.get("output-node-id"), {})
            if node.get("state", "running") != "running":
                continue
            props = node.get("props") or {}
            found.append(str(props.get("application.name") or props.get("node.name") or "?"))
    return found


def counted(links, sign, link):
    """A link made ("=", "+") or removed ("-"), counted in links (a
    Counter, by its ports' names): two streams of one program have ports
    of the same names (Chrome makes a new one after a pause or an ad, and
    drops the old one later). In a set the old one's link took the new
    one's with it: the speakers stopped while the video played on, until
    another program made a sound."""
    if sign in "=+":
        links[link] += 1
    elif links[link] > 1:
        links[link] -= 1
    else:
        links.pop(link, None)


class LinkParser:
    """Links from pw-link --monitor --links --output, line by line: ("+",
    (output port, input port)) for one made, "-" removed, "=" there already.
    Those there already come as a port's line, then "=   |-> input" lines."""

    def __init__(self):
        self.port = None

    def __call__(self, line):
        sign, _space, rest = line.rstrip().partition(" ")
        rest = rest.strip()
        if sign not in ("=", "+", "-"):
            return None
        if rest.startswith("|->"):
            return (sign, (self.port, rest[3:].strip())) if self.port else None
        if " -> " in rest:
            source, _arrow, target = rest.partition(" -> ")
            return sign, (source.strip(), target.strip())
        self.port = rest
        return None


def unload_stale(name=MIC_NAME):
    """A node left by a Plus One that did not end cleanly."""
    try:
        modules = subprocess.run(["pactl", "list", "modules", "short"], capture_output=True, text=True,
                                 timeout=5).stdout
    except (OSError, subprocess.SubprocessError):
        return
    for line in modules.splitlines():
        if f"sink_name={name}" in line or f"source_name={name}" in line:
            try:
                subprocess.run(["pactl", "unload-module", line.split()[0]], capture_output=True, timeout=5)
            except (OSError, subprocess.SubprocessError):
                pass


class Devices:
    """Camera, microphone and speakers, as the settings and the tablet in use say; the devices
    themselves exist only while the tablet answers (presence.py)."""
    presence = None  # presence.Presence, shared by the three
    watching = False  # a window shows whether the tablet is there: it is probed for that too
    _devices_wanted = False

    def __init__(self, app):
        self.app = app
        self.camera = Camera(app)
        self.microphone = Microphone(app)
        self.speakers = Speakers(app)
        self.tablet = None  # the fingerprint of the tablet in use, as last applied
        self.presence = presence.Presence(self.where, self._presence_changed, on_state=self._state_changed)
        for device in (self.camera, self.microphone, self.speakers):
            device.presence = self.presence

    def where(self):
        """The tablet in use's addresses and app id (the probe's thread), or None."""
        tablet = self.app.tablets.active()
        return (self.app.tablets.targets(tablet), tablet.app_id) if tablet else None

    def _presence_changed(self, present):
        for device in (self.camera, self.microphone, self.speakers):
            device.presence_changed(present)

    def _state_changed(self, state):
        """Connected, searching or disconnected, as the probe says (docs/CONNECTION.md): the windows say it."""
        changed = getattr(self.app, "connection_changed", None)
        if changed is not None:
            changed()

    def connection(self):
        """presence.CONNECTED, SEARCHING or DISCONNECTED, or None when the tablet is not probed now."""
        return None if self.presence is None else self.presence.state

    def watch(self, watching):
        """A window shows whether the tablet is there (True), or none does (False): it is probed
        for that while one does, besides while a device is on; no window and no device on: nothing
        runs."""
        if watching != self.watching:
            self.watching = watching
            self._probing()

    def _probing(self):
        if self.presence is not None:
            self.presence.want(self.tablet is not None and (self._devices_wanted or self.watching))

    def nudge(self):
        """The PC woke, or its network changed (resume.py): the tablet is asked at once, not at the probe's turn."""
        if self.presence is not None:
            self.presence.nudge()

    def sighted(self):
        """The tablet's app is on the network: one that did not answer is asked now."""
        if self.presence is not None and not self.presence.present:
            self.presence.nudge()

    def apply(self):
        settings = self.app.settings
        active = self.app.tablets.active()
        fingerprint = active.fingerprint if active is not None else None
        changed, self.tablet = fingerprint != self.tablet, fingerprint
        # The speakers only while the tablet's app is on the network, or
        # plus-one-link has a session with it (by cable, the Wi-Fi off): away,
        # the output goes, and the PC's sound back to its own (a camera or
        # microphone a program picked stays, and says the tablet is away).
        here = active is not None and (bool(self.app.tablets.addresses(active))
                                       or self.app.paths.path(active.fingerprint) is not None)
        wanted = [(self.camera, settings.camera), (self.microphone, settings.microphone),
                  (self.speakers, settings.speakers and here)]
        if self.presence is not None:
            # One probe of the tablet for the three, while any of them is on; another tablet: not
            # known to answer until it does.
            if changed:
                self.presence.retarget()
            self._devices_wanted = active is not None and any(on for _device, on in wanted)
            self._probing()
        for device, on in wanted:
            if on and active is not None:
                device.enable()
                if changed:
                    # Another tablet in use (or this one forgotten): not one
                    # more moment from the one before.
                    device.renew()
            else:
                device.disable()

    def gate(self, closed):
        """seat.py's say for the camera and the microphone (the speakers play
        on: they take nothing in)."""
        self.camera.gate(closed)
        self.microphone.gate(closed)

    def restart_camera(self):
        """Its quality changed: the device's format with it, which means a
        new device: not while a program uses it (its picture would stop, and
        it would have to find the camera again), but once it lets go."""
        if self.camera._in_use:
            log("camera: the new size once no program uses it")
            self.camera.restart_when_idle = True
            return
        self.camera.restart_when_idle = False
        self.camera.disable()
        self.apply()

    def shutdown(self):
        if self.presence is not None:
            self.presence.stop()
        self.camera.disable()
        self.microphone.disable()
        self.speakers.disable()
