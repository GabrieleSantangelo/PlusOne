"""The tablet's camera over the link (docs/CAMERA-LINK.md): its pieces of
frames, put together here, decoded into the webcam's chain.

The tablet opens a Video channel toward this PC (feature "camera-media",
name = the request's "use"), each message one piece of a frame: a 17-byte
header (PIECE) and Annex B H.264 or H.265 (the codec the app answers with). FrameAssembler is the part with no GStreamer
in it: pieces in, whole frames out, and the word that a key frame is needed.
LinkReceiver is what devices.Feed uses as a session (as rtc.Receiver is):
Media serves the feature once for the camera and hands each channel to the
session whose "use" it carries.
"""
import collections
import os
import struct
import threading
import time
import typing

import gi

gi.require_version("Gst", "1.0")
from gi.repository import Gst  # noqa: E402

from . import log  # noqa: E402

try:
    import plusone_link
except ImportError:  # a Plus One without the link: WebRTC only
    plusone_link = None

FEATURE = "camera-media"
# The app's rotation (degrees clockwise to be upright) as videoflip's method: any other value is 0.
ROTATIONS = {90: "clockwise", 180: "rotate-180", 270: "counterclockwise"}  # videoflip's methods
VA_ROTATIONS = {90: "90r", 180: "180", 270: "90l"}  # vapostproc's video-direction (the GPU turns it)
PIECE = struct.Struct("!BIHHq")  # flags (bit 0: key frame) | frame | index | count | captured (ns)
KEY = 1
CODECS = {"h264": "video/x-h264", "hevc": "video/x-h265"}  # the answer's names, and their caps
EARLY = 30  # frames kept for the decoder that is not built yet (the channel may beat the app's answer)
ASK_MIN = 0.3  # seconds between two key frame requests, the tablet makes at most one each (KEYFRAME_MIN_MS)
ASK_AGAIN = 1.0  # seconds a key frame that does not come is waited for before asking again
GRACE = 0.25  # seconds a whole frame waits for an older one that is incomplete (QUIC sends it again) before that is given up
MAX_HELD = 8  # frames pending at most: more, or a number that far ahead, and the oldest are given up
# What a peer that is not the app may send (the tablet is paired, but the channel's bytes are still read as hostile):
MAX_COUNT = 4096  # pieces of a frame at most (a 1080p key frame is about 150 KB: 110 pieces)
MAX_DATAGRAM = 1380  # bytes of data in a piece at most (what the tablet's sender cuts to)
MAX_AHEAD = 65536  # frames a number may be after the next expected: more is no numbering of this channel's
MAX_BYTES = 24_000_000  # bytes held across the pending frames at most: more, and the oldest are given up
DECODE_BEHIND_BYTES = 2_000_000  # bytes waiting in the decoder's source: more, and frames are dropped until a key frame
# The picture's delay is bounded, whatever makes it grow (the decoder starved by a PC under load, the reader waiting for
# the CPU, a burst after a stall): a frame older than LAG_MAX seconds more than the freshest ones have been (the tablet's
# clock against this PC's, their offset the least seen lately), or more than FLIGHT_MAX frames in the decoder, and the
# frames are dropped until a key frame; one resumes only if it is no older than LAG_OK.
LAG_MAX = 0.5
LAG_OK = 0.25
FLIGHT_MAX = 10  # frames pushed into the decoder and not out of it yet
LAG_WINDOW = 20.0  # seconds: the least delay seen is of this window and the one before
READ_TICK = 0.05  # seconds the reader waits for a message while a frame is held (FrameAssembler.tick)
IDLE_TICK = 0.2  # ... and otherwise, before it looks whether it is wanted still


class Frame(typing.NamedTuple):
    number: int
    key: bool
    captured: int  # the tablet's clock, ns
    data: bytes  # an access unit


def _ahead(number, than):
    """How many frames number is after than (negative: before), the u32
    numbers wrapping."""
    return ((number - than + (1 << 31)) & 0xFFFFFFFF) - (1 << 31)


class FrameAssembler:
    """Pieces in (push, tick), the frames to decode out, by the receiving
    policy of docs/CAMERA-LINK.md. Each frame is a QUIC stream of its own, so
    a frame whose packet was lost is completed by the retransmission while the
    next frames are delivered first: several frames are in progress, and they
    are decoded in the order of their numbers; a frame whole behind an
    incomplete one is held, not dropped.

    A frame is given up (the numbers missing, in front of the oldest held
    frame) when a held frame has waited GRACE seconds since it was whole, or
    more than MAX_HELD frames are pending, or a number jumps more than
    MAX_HELD ahead (the link gave up groups). Then the sync is lost: nothing
    is decoded until a key frame, and needs_keyframe says one is wanted. A
    whole key frame resyncs at once, whatever is incomplete before it. Nothing
    is decoded either before the first key frame.

    Bounds, for a peer that is not trusted: a piece of more than MAX_COUNT
    pieces to its frame or more than MAX_DATAGRAM bytes of data, or a number
    more than MAX_AHEAD frames after the next expected, is malformed (taken
    for nothing, the numbering stays); more than MAX_BYTES held across the
    pending frames and the oldest are given up, as for MAX_HELD.

    Counters: pieces (taken), frames (whole), given_up (frames that never
    came whole), late (pieces of a frame emitted or given up already),
    duplicates, malformed, skipped (whole frames not decoded for lack of a
    key frame)."""

    def __init__(self):
        self.pieces = self.frames = self.given_up = self.late = self.duplicates = self.malformed = self.skipped = 0
        self.reset()

    def reset(self):
        """A new numbering (another channel): nothing known, a key frame first."""
        self._next = None  # the number of the next frame to emit (or give up)
        self._pending = {}  # number -> [count, key, captured, {index: data}, whole_at (None: not whole)]
        self._bytes = 0  # the data held in _pending
        self.synced = False  # the next frame may be decoded
        self.needs_keyframe = False

    def lose_sync(self):
        """What is decoded is not keeping up: frames are dropped (by the caller) and the
        next one decoded must be a key frame, which needs_keyframe says is wanted."""
        self.synced = False
        self.needs_keyframe = True

    @property
    def holding(self):
        """Whether a whole frame waits for an older one: tick() has to be called."""
        return any(entry[4] is not None for entry in self._pending.values())

    def push(self, message, now=None):
        """One piece (header and data), received at now (monotonic seconds);
        the frames now to be decoded, in order: a list of Frame, mostly empty
        or one."""
        now = time.monotonic() if now is None else now
        if len(message) < PIECE.size:
            self.malformed += 1
            return self.tick(now)
        flags, number, index, count, captured = PIECE.unpack_from(message)
        if (count == 0 or index >= count or count > MAX_COUNT or len(message) - PIECE.size > MAX_DATAGRAM
                or (self._next is not None and _ahead(number, self._next) > MAX_AHEAD)):
            self.malformed += 1
            return self.tick(now)
        if self._next is None:
            self._next = number
        ahead = _ahead(number, self._next)
        if ahead < 0:
            self.late += 1
            return self.tick(now)
        if ahead > MAX_HELD:
            self._give_up(number)  # the link gave up what is between
        entry = self._pending.get(number)
        if entry is None:
            entry = self._pending[number] = [count, False, captured, {}, None]
        if count != entry[0]:
            self.malformed += 1
        elif index in entry[3]:
            self.duplicates += 1
        else:
            entry[3][index] = message[PIECE.size:]
            self._bytes += len(entry[3][index])
            entry[1] = entry[1] or bool(flags & KEY)
            self.pieces += 1
            if len(entry[3]) == count:
                entry[4] = now
                self.frames += 1
            while self._bytes > MAX_BYTES and self._pending:
                # More held than a link of this speed has any use for: the oldest go, as for MAX_HELD.
                oldest = min(self._pending, key=lambda n: _ahead(n, self._next))
                self._give_up((oldest + 1) & 0xFFFFFFFF)
        return self.tick(now)

    def tick(self, now=None):
        """The frames that can be emitted now (a held frame's time may have run out)."""
        now = time.monotonic() if now is None else now
        out = []
        while True:
            entry = self._pending.get(self._next)
            if entry is not None and entry[4] is not None:
                del self._pending[self._next]
                self._bytes -= sum(len(d) for d in entry[3].values())
                frame = Frame(self._next, entry[1], entry[2], b"".join(entry[3][i] for i in range(entry[0])))
                self._next = (self._next + 1) & 0xFFFFFFFF
                if frame.key:
                    self.synced, self.needs_keyframe = True, False
                    out.append(frame)
                elif self.synced:
                    out.append(frame)
                else:
                    self.skipped += 1
                    self.needs_keyframe = True
                continue
            if self._next is None:
                return out
            # The next one is not whole: what to do about the ones after it.
            held = sorted((n for n, e in self._pending.items() if e[4] is not None),
                          key=lambda n: _ahead(n, self._next))
            if held:
                key = next((n for n in held if self._pending[n][1]), None)
                if key is not None:  # a key frame resyncs: what is before it is of no use
                    self._give_up(key)
                elif len(self._pending) > MAX_HELD or any(now - self._pending[n][4] > GRACE for n in held):
                    self._give_up(held[0])
                else:
                    return out
            elif len(self._pending) > MAX_HELD:
                self._give_up(max(self._pending, key=lambda n: _ahead(n, self._next)))
            else:
                return out

    def _give_up(self, target):
        """The frames before target are not coming (or are of no use): the next one
        is target, the sync lost (a key frame at target restores it at once)."""
        span = _ahead(target, self._next)
        before = [n for n in self._pending if _ahead(n, self._next) < span]
        dropped = [self._pending.pop(n) for n in before]
        self._bytes -= sum(len(d) for entry in dropped for d in entry[3].values())
        whole = sum(entry[4] is not None for entry in dropped)
        self.given_up += span - whole
        self.skipped += whole
        self._next = target
        self.synced = False
        self.needs_keyframe = True


class LinkReceiver:
    """The camera's session over the link, as devices.Feed uses a session:
    offer(), answer(), failed(), losses(), close(); use_link() is told the
    control channel, which key frames are asked on.

    tail(codec): the decode chain for the codec the app answers with ("h264" or
    "hevc"), from its parser to the appsink "decoded" (what devices.Camera
    shares with its WebRTC chain, with an element named "rotate" in it, for the
    app's rotation); a string is the same for both. offered: the codecs this PC
    asked for, best first (the request's "codecs"): the answer's is one of them.
    The decode pipeline is built by answer(), once the codec is known; on_chain(pipeline)
    is called then (the camera starts to watch its picture). The frames that
    came before it wait, EARLY at most. media: the Media that hands this
    session its channel, or None (run() is called by whoever has the channel)."""

    def __init__(self, media, use, tail, on_chain, offered=("h264",)):
        Gst.init(None)
        self.use, self.media, self.on_chain = use, media, on_chain
        self.tail = tail if callable(tail) else (lambda codec: tail)
        self.offered = list(offered)
        self.codec = None  # the answer's
        self.assembler = FrameAssembler()
        self.asked = 0
        self.pipeline = self._source = self._rotate = None
        self._early = collections.deque(maxlen=EARLY)  # buffers, until answer() builds the pipeline
        self._tablet = None  # the ChannelLink: its control channel takes the key frame requests
        self._lock = threading.Lock()
        self._closed = False
        self._channel = None
        self._ended = False  # the channel has come and gone
        self._asked_at = float("-inf")
        self._clock = time.monotonic  # (tests set it)
        self._fresh = True  # a loss of sync not yet asked about
        self._base = None  # the first frame's capture time: this session's zero
        self._said = False
        self._behind = False  # frames are being dropped for a decoder that is behind (said once each time)
        self._boot_ns = lambda: time.clock_gettime_ns(time.CLOCK_BOOTTIME)  # (tests set it)
        self.lag_max, self.lag_ok, self.flight_max = LAG_MAX, LAG_OK, FLIGHT_MAX  # (and these)
        self._lag_cur = self._lag_prev = None  # the least (this PC's boot clock - the frame's capture) of the window
        self._lag_epoch = float("-inf")
        self._flight = collections.OrderedDict()  # pts -> when it was pushed, until it comes out of the decoder
        self.broken = None
        if media is not None:
            media.register(use, self)

    @property
    def device(self):
        """The tablet's id, once known: a channel from another is not this session's."""
        return getattr(self._tablet, "device", None)

    # What devices.Feed asks of a session.

    def use_link(self, tablet):
        self._tablet = tablet

    def offer(self):
        return None  # nothing to offer: the tablet opens the media channel

    def answer(self, reply):
        """The app's camera-link answer: ValueError if its codec is not one of those
        offered. Builds the decode pipeline for it. Its "rotation" (degrees
        clockwise to be upright; else 0) turns the decoded picture."""
        codec = reply.get("codec") or "h264"
        if codec not in CODECS or codec not in self.offered:
            raise ValueError(f"the app sends {codec!r}, not one of {self.offered}")
        pipeline = Gst.parse_launch(f"appsrc name=pieces is-live=true format=time do-timestamp=false block=false "
                                    f"caps={CODECS[codec]},stream-format=byte-stream,alignment=au "
                                    f"! {self.tail(codec)}")
        rotate = pipeline.get_by_name("rotate")  # the tail's, if it has one
        if rotate is not None:
            turn = reply.get("rotation")
            if rotate.get_factory().get_name() == "vapostproc":
                rotate.set_property("video-direction", VA_ROTATIONS.get(turn, "identity"))
            else:
                rotate.set_property("method", ROTATIONS.get(turn, "none"))
        source = pipeline.get_by_name("pieces")
        pipeline.set_state(Gst.State.PLAYING)
        try:
            self.on_chain(pipeline)  # before the frames go in: the camera wants every picture
        except BaseException:
            pipeline.set_state(Gst.State.NULL)
            raise
        with self._lock:
            if self._closed:
                pipeline.set_state(Gst.State.NULL)
                return
            self.codec, self.pipeline, self._source, self._rotate = codec, pipeline, source, rotate
            while self._early:  # what came first, in its order (a key frame is what matters)
                source.emit("push-buffer", self._early.popleft())

    def losses(self):
        """(pieces received, frames given up, 0, key frames asked for)."""
        return self.assembler.pieces, self.assembler.given_up, 0, self.asked

    def failed(self):
        """Why the session is over, or None: what decodes broke, or the media
        channel ended (the tablet closed it, or the session)."""
        bus = self.pipeline.get_bus() if self.pipeline is not None else None
        while bus is not None and (message := bus.pop()) is not None:
            if message.type == Gst.MessageType.ERROR and not self.broken:
                error, _debug = message.parse_error()
                self.broken = f"{message.src.get_name()}: {error.message}"
        if self.broken:
            return self.broken
        return "the media channel ended" if self._ended else None

    def close(self):
        with self._lock:
            if self._closed:
                return
            self._closed = True
        if self.media is not None:
            self.media.forget(self.use, self)
        if self.pipeline is not None:
            self.pipeline.set_state(Gst.State.NULL)

    # The channel.

    def attach(self, channel):
        """A channel came: its messages are read until it ends or this is closed
        (on the caller's thread, the one the link gave the channel on)."""
        with self._lock:
            if self._closed:
                channel.close()
                return
            old, self._channel = self._channel, channel
            self._ended = False
        if old is not None:
            old.close()  # the tablet opened another: its reader ends
        self.assembler.reset()
        self._base = None
        self._fresh = True
        self.run(channel)

    def run(self, channel):
        try:
            while not self._closed:
                try:
                    message = channel.recv(timeout=READ_TICK if self.assembler.holding else IDLE_TICK)
                except (OSError, ValueError):
                    break
                if message is None:
                    self._after(self.assembler.tick(self._clock()))  # a held frame's time may have run out
                    continue
                if message == b"":
                    break
                self._piece(message)
        finally:
            channel.close()
            with self._lock:
                if self._channel is channel:
                    self._ended = not self._closed
                    self._channel = None

    def _piece(self, message):
        self._after(self.assembler.push(message, self._clock()))

    def _after(self, frames):
        for frame in frames:
            self._decode(frame)
        if self.assembler.needs_keyframe:
            # At once when sync was just lost, again if the key frame does not come.
            if self._fresh and self.request_key_frame():
                self._fresh = False
            elif not self._fresh and self._clock() - self._asked_at >= ASK_AGAIN:
                self.request_key_frame()
        else:
            self._fresh = True

    def _age(self, captured):
        """ms since the tablet captured a frame, by its clock and PLUSONE_CAMERA_AGE's offset (ns: the
        tablet's boot clock less this PC's, measured by the one who asks): a measure, not a feature."""
        return (time.clock_gettime_ns(time.CLOCK_BOOTTIME) + int(os.environ["PLUSONE_CAMERA_AGE"]) - captured) / 1e6

    def _tap(self, kind, age):
        taps = self.__dict__.setdefault("_taps", {})
        taps.setdefault(kind, []).append(age)
        now = time.monotonic()
        if now - self.__dict__.setdefault("_tapped", now) >= 1.0:
            self._tapped = now
            level = self._source.get_property("current-level-bytes") // 1000 if self._source else 0
            said = " ".join(f"{k} {sorted(v)[len(v) // 2]:.0f}/{max(v):.0f} ms (n={len(v)})" for k, v in taps.items() if v)
            log(f"camera age (median/max): {said}; decoder queue {level} KB; held {len(self.assembler._held) if hasattr(self.assembler, '_held') else '?'}")
            taps.clear()

    def decoded(self, pts):
        """A decoded frame (its pts is the one `_decode` gave): it and the ones before it are out of the decoder;
        and its age, when measured."""
        with self._lock:
            while self._flight and next(iter(self._flight)) <= pts:
                self._flight.popitem(last=False)
        if "PLUSONE_CAMERA_AGE" in os.environ and self._base is not None:
            self._tap("decoded", self._age(self._base + pts))

    def _lag(self, frame):
        """Seconds this frame is later than the freshest frames lately were: its age by the tablet's boot clock
        against this PC's, less the least of that seen in the last LAG_WINDOW seconds (the clocks' own offset
        and the path's shortest time)."""
        raw = self._boot_ns() - frame.captured
        now = self._clock()
        if now - self._lag_epoch >= LAG_WINDOW:
            self._lag_prev, self._lag_cur, self._lag_epoch = self._lag_cur, raw, now
        else:
            self._lag_cur = min(self._lag_cur, raw)
        least = min(v for v in (self._lag_prev, self._lag_cur) if v is not None)
        return (raw - least) / 1e9

    def _decode(self, frame):
        if self._base is None:
            self._base = frame.captured
        if "PLUSONE_CAMERA_AGE" in os.environ:
            self._tap("assembled", self._age(frame.captured))
        buffer = Gst.Buffer.new_wrapped(frame.data)
        buffer.pts = max(0, frame.captured - self._base)  # the tablet's own spacing: arrival jitter is not the picture's
        buffer.dts = Gst.CLOCK_TIME_NONE
        with self._lock:
            if self._source is None:  # the app has not answered yet: its codec is not known
                self._early.append(buffer)
                return
            source = self._source
        lag = self._lag(frame)
        with self._lock:
            in_flight = len(self._flight)
        # Behind: the decoder does not keep up (the source's queue has no limit of its own), or the frames came
        # late (the reader or the link waited): what is queued is old already. Dropped, not pushed; the next one
        # decoded is a key frame, so no picture is built on the frames that are gone, and one is asked for (at
        # most as often as ASK_MIN allows). After a drop only a fresh key frame is taken.
        if (source.get_property("current-level-bytes") > DECODE_BEHIND_BYTES or in_flight > self.flight_max
                or lag > (self.lag_ok if self._behind else self.lag_max)):
            self.assembler.lose_sync()
            self.request_key_frame()
            if not self._behind:
                self._behind = True
                log("camera: the decoder is behind: frames dropped until a key frame")
            return
        self._behind = False
        with self._lock:
            self._flight[buffer.pts] = self._clock()
            while len(self._flight) > 4 * FLIGHT_MAX:  # (frames the decoder dropped, never shown)
                self._flight.popitem(last=False)
        if source.emit("push-buffer", buffer) != Gst.FlowReturn.OK and not self._closed and not self._said:
            self._said = True
            log("camera: the decoder takes nothing more")

    def request_key_frame(self):
        """A key frame from the tablet, on the control channel, unless one was asked
        for ASK_MIN ago or less: whether it was asked."""
        now = self._clock()
        with self._lock:
            if self._closed or self._tablet is None or now - self._asked_at < ASK_MIN:
                return False
            self._asked_at = now
            self.asked += 1
        # Its own thread: the control channel may be slow, and this is called from the
        # reader and from the main loop.
        threading.Thread(target=self._send_key_frame, name="plusone-camera-key", daemon=True).start()
        return True

    def _send_key_frame(self):
        try:
            self._tablet.send({"type": "keyframe"})
        except Exception as e:  # noqa: BLE001 - the session's own end says it
            log("camera: could not ask for a key frame:", repr(e))


class Media:
    """The feature "camera-media" (or another one: miclink.py serves "mic-media"
    the same way) served for as long as the device is on: each channel the
    tablet opens goes to the session whose use is its name; one for no
    session (one that ended, a stranger) is closed."""

    def __init__(self, feature=FEATURE):
        self.feature = feature
        self._sessions = {}
        self._lock = threading.Lock()
        self._link = self._server = None

    def start(self):
        """Serve the feature (LinkError if plus-one-link is not there)."""
        if plusone_link is None:
            raise RuntimeError("no plus-one-link")
        self._link = plusone_link.Link()
        try:
            self._server = self._link.serve(self.feature, self._incoming)
        except BaseException:
            self._link.close()
            self._link = None
            raise

    @property
    def serving(self):
        return self._server is not None

    def alive(self):
        """Whether the feature is still served: the thread that reads plus-one-link's events
        (plusone_link._Events) returns, without a word, when the daemon's socket dies (plus-one-link
        restarted): nothing is served any more, and the Media is to be made again."""
        thread = getattr(self._server, "thread", None)
        return thread is not None and thread.is_alive()

    def register(self, use, session):
        with self._lock:
            self._sessions[use] = session

    def forget(self, use, session):
        with self._lock:
            if self._sessions.get(use) is session:
                del self._sessions[use]

    def _incoming(self, channel):
        with self._lock:
            session = self._sessions.get(channel.name)
        device = getattr(session, "device", None)
        if session is None or (device is not None and channel.device != device):
            channel.close()
            return
        session.attach(channel)

    def close(self):
        server, self._server = self._server, None
        link, self._link = self._link, None
        if server is not None:
            server.close()
        if link is not None:
            link.close()
        with self._lock:
            self._sessions.clear()
