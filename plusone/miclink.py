"""The tablet's microphone over the link (docs/MIC-LINK.md): its Opus packets,
put in order here and decoded into the microphone's chain.

The tablet opens a Realtime channel toward this PC (feature "mic-media",
name = the request's "use"), each message one 20 ms Opus packet with a 12-byte
head (HEAD). PacketOrderer is the part with no GStreamer in it: packets in,
packets in order out, a gap where one never came. MicReceiver is what
devices.Feed uses as a session (as rtc.Receiver is); camlink.Media serves the
feature and hands each channel to the session whose "use" it carries.
"""
import collections
import struct
import threading
import time
import typing

import gi

gi.require_version("Gst", "1.0")
from gi.repository import Gst  # noqa: E402

from . import camlink, log  # noqa: E402

FEATURE = "mic-media"
HEAD = struct.Struct("!Iq")  # seq (wraps at 2^32) | captured (ns, the tablet's SystemClock.elapsedRealtimeNanos)
RATE = 48000
FRAME_MS = 20
# The decoder of both chains (this one and devices.Microphone's WebRTC one): what is lost is
# concealed, and with FEC the packet after a hole gives back some of it.
DECODER = "opusdec plc=true use-inband-fec=true"
CAPS = f"audio/x-opus,channel-mapping-family=(int)0,rate=(int){RATE},channels=(int)1"
WINDOW = 3  # packets held at most for one that is late
WAIT = 0.06  # seconds the one expected next is waited for, from when a later one came
JUMP = 50  # a number this far ahead or behind starts a new numbering
EARLY = 25  # packets kept for the decoder that is not built yet (the channel may beat the app's answer)
READ_TICK = 0.01  # seconds the reader waits for a message while packets are held (PacketOrderer.tick)
IDLE_TICK = 0.2  # ... and otherwise, before it looks whether it is wanted still
# The source's queue is bounded: a decoder that is stuck (or a pipeline that does not pull) must not
# make a queue that grows for ever. Past it the oldest packets are dropped (a gap in the sound).
QUEUE_MAX = 50  # packets (1 s of 20 ms): far more than the sound ever waits
SETTLE = 0.02  # seconds at most that a gap waits for the packets before it to leave the source's queue


class Out(typing.NamedTuple):
    seq: int
    item: typing.Any  # what was pushed; None: this packet never came (a gap)


class PacketOrderer:
    """Packets in (push, tick), in order out, by the receiving policy of docs/MIC-LINK.md.

    The one expected next is waited for while at most WINDOW packets behind it are
    held and the oldest of them has waited less than WAIT seconds; then it is given up:
    a gap (Out with item None) is reported for each number that is missing, and the
    held packets go on. A packet before the next expected (it came after its gap was
    given up) is dropped. A number more than JUMP from the next expected, either way,
    is a new numbering: what is held is dropped, nothing is reported lost.

    Counters: lost (gaps reported), late (dropped as old), duplicates, restarts."""

    def __init__(self, window=WINDOW, wait=WAIT, jump=JUMP):
        self.window, self.wait, self.jump = window, wait, jump
        self.lost = self.late = self.duplicates = self.restarts = 0
        self.reset()

    def reset(self):
        """A new channel: nothing known."""
        self._next = None  # the number of the next packet to emit (or give up)
        self._held = {}  # number -> (item, arrival)

    @property
    def holding(self):
        """Whether a packet waits for an older one: tick() has to be called."""
        return bool(self._held)

    def push(self, seq, item, now):
        """One packet, received at now (monotonic seconds): a list of Out, now to be played."""
        if self._next is None:
            self._next = seq
        ahead = camlink._ahead(seq, self._next)
        if abs(ahead) > self.jump:
            self._held.clear()
            self._next = seq
            self.restarts += 1
            ahead = 0
        if ahead < 0:
            self.late += 1
        elif seq in self._held:
            self.duplicates += 1
        else:
            self._held[seq] = (item, now)
            out = []
            if ahead > self.window:  # one more than the window holds: the next ones are given up
                out += self._give_up((seq - self.window) & 0xFFFFFFFF)
            return out + self.tick(now)
        return self.tick(now)

    def tick(self, now):
        """What can be played now (the time of the oldest held packet may have run out)."""
        out = self._drain()
        while self._held and now - min(arrival for _item, arrival in self._held.values()) >= self.wait:
            out += self._give_up(min(self._held, key=lambda n: camlink._ahead(n, self._next)))
        return out

    def _drain(self):
        out = []
        while self._next in self._held:
            out.append(Out(self._next, self._held.pop(self._next)[0]))
            self._next = (self._next + 1) & 0xFFFFFFFF
        return out

    def _give_up(self, target):
        """The numbers before target are not coming: gaps for the missing, the held ones as they are."""
        out = []
        while camlink._ahead(target, self._next) > 0:
            if self._next in self._held:
                out.append(Out(self._next, self._held.pop(self._next)[0]))
            else:
                self.lost += 1
                out.append(Out(self._next, None))
            self._next = (self._next + 1) & 0xFFFFFFFF
        return out + self._drain()


class MicReceiver:
    """The microphone's session over the link, as devices.Feed uses a session:
    offer(), answer(), failed(), losses(), close(); use_link() is told the
    control channel (nothing is asked on it here).

    tail: the decode chain after the decoder (what devices.Microphone shares with its
    WebRTC chain, down to the sink); on_chain(pipeline) is called once the app has
    answered and the chain plays (the microphone links its stream then). offered: the
    codecs this PC decodes: the answer's is one. The decode pipeline is built by
    answer(). The packets that came before it wait, EARLY at most. media: the
    camlink.Media that hands this session its channel, or None (run() is called by
    whoever has the channel)."""

    loss_text = "lost %d, late %d, new numberings %d"  # for devices.Feed's line, after the packets' count

    def __init__(self, media, use, tail, on_chain, offered=("opus",)):
        Gst.init(None)
        self.use, self.media, self.tail, self.on_chain = use, media, tail, on_chain
        self.offered = list(offered)
        self.orderer = PacketOrderer()
        self.received = self.malformed = 0
        self.frame_ns = FRAME_MS * Gst.MSECOND
        self.pipeline = self._source = None
        self._early = collections.deque(maxlen=EARLY)  # (buffer, or the pts of a gap), until answer() builds the pipeline
        self._tablet = None
        self._lock = threading.Lock()
        self._closed = False
        self._channel = None
        self._ended = False  # the channel has come and gone
        self._clock = time.monotonic  # (tests set it)
        self._base = None  # the first packet's capture time: this session's zero
        self._last = None  # the pts of the packet before
        self._restarts = 0  # the orderer's, as seen when the last buffer was made
        self._discont = True  # the next buffer follows a break
        self._started = False  # a packet is in the source: a gap may follow it
        self._said = False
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
        """The app's microphone-link answer: ValueError if it is not Opus, 48 kHz, mono
        (what the tail and the source's caps are). Builds the decode pipeline."""
        codec, rate, channels = reply.get("codec"), reply.get("rate"), reply.get("channels")
        if codec not in self.offered or rate != RATE or channels != 1:
            raise ValueError(f"the app sends {codec!r} at {rate} Hz, {channels} channels: not {self.offered}, "
                             f"{RATE} Hz, 1")
        frame_ms = reply.get("frame_ms", FRAME_MS)
        if type(frame_ms) is not int or not 2 <= frame_ms <= 60:
            raise ValueError(f"the app sends frames of {frame_ms!r} ms")
        pipeline = Gst.parse_launch(f"appsrc name=packets is-live=true format=time do-timestamp=false block=false "
                                    f"max-bytes=0 max-buffers={QUEUE_MAX} leaky-type=downstream caps={CAPS} ! {DECODER} ! {self.tail}")
        source = pipeline.get_by_name("packets")
        pipeline.set_state(Gst.State.PLAYING)
        try:
            self.on_chain(pipeline)
        except BaseException:
            pipeline.set_state(Gst.State.NULL)
            raise
        with self._lock:
            if self._closed:
                pipeline.set_state(Gst.State.NULL)
                return
            self.frame_ns = frame_ms * Gst.MSECOND
            self.pipeline, self._source = pipeline, source
            while self._early:  # what came first, in its order
                self._push(source, self._early.popleft())

    def losses(self):
        """(packets received, lost, late, new numberings): after the first, what loss_text says."""
        return self.received, self.orderer.lost, self.orderer.late, self.orderer.restarts

    def fail(self, reason):
        """What links the sound found it could not: the session is over."""
        self.broken = self.broken or reason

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
        self.orderer.reset()
        self._base = self._last = None
        self._discont = True
        self.run(channel)

    def run(self, channel):
        try:
            while not self._closed:
                try:
                    message = channel.recv(timeout=READ_TICK if self.orderer.holding else IDLE_TICK)
                except (OSError, ValueError):
                    break
                if message is None:
                    self._play(self.orderer.tick(self._clock()))  # a held packet's time may have run out
                    continue
                if message == b"":
                    break
                self._packet(message)
        finally:
            channel.close()
            with self._lock:
                if self._channel is channel:
                    self._ended = not self._closed
                    self._channel = None

    def _packet(self, message):
        if len(message) <= HEAD.size:
            self.malformed += 1
            return
        seq, captured = HEAD.unpack_from(message)
        self.received += 1
        self._play(self.orderer.push(seq, (captured, message[HEAD.size:]), self._clock()))

    def _play(self, outs):
        for seq, item in outs:
            if item is None:  # never came: the decoder conceals its 20 ms
                if self._last is None:
                    continue
                self._last += self.frame_ns
                self._deliver(self._last)
                continue
            captured, data = item
            if self._base is None:
                self._base = captured
            pts = max(0, captured - self._base)  # the tablet's own spacing: arrival jitter is not the sound's
            if self.orderer.restarts != self._restarts:
                self._restarts, self._discont = self.orderer.restarts, True
            buffer = Gst.Buffer.new_wrapped(data)
            buffer.pts, buffer.dts, buffer.duration = pts, Gst.CLOCK_TIME_NONE, self.frame_ns
            if self._discont:
                buffer.set_flags(Gst.BufferFlags.DISCONT)
                self._discont = False
            self._last = pts
            self._deliver(buffer)

    def _deliver(self, entry):
        with self._lock:
            if self._source is None:  # the app has not answered yet
                self._early.append(entry)
                return
            source = self._source
            self._push(source, entry)  # in the lock: after the packets that waited, not between them

    def _push(self, source, entry):
        """A buffer into the source, or a gap (its pts) as the event that makes the decoder
        conceal: it goes by the pad, so it waits for the buffers before it to leave the
        source's queue."""
        if isinstance(entry, int):
            if not self._started:
                return  # nothing before it: no stream to be late in
            deadline = time.monotonic() + SETTLE
            while source.get_property("current-level-buffers") and time.monotonic() < deadline:
                time.sleep(0.001)
            source.get_static_pad("src").push_event(Gst.Event.new_gap(entry, self.frame_ns))
            return
        self._started = True
        if source.emit("push-buffer", entry) != Gst.FlowReturn.OK and not self._closed and not self._said:
            self._said = True
            log("microphone: the decoder takes nothing more")
