"""The microphone over the link (plusone/miclink.py, docs/MIC-LINK.md): packets
put in order, the session devices.Feed uses, the transport's choice, and a real
Opus stream with a packet lost, concealed by the decoder."""
import json
import re
import types

import gi
import pytest

gi.require_version("Gst", "1.0")
from gi.repository import Gst  # noqa: E402

from plusone import camlink, devices, miclink  # noqa: E402
from plusone.miclink import HEAD, PacketOrderer  # noqa: E402

from test_camlink import FakeChannel  # noqa: E402
from test_devices import FakeApp, FakeControl, FakeReceiver, spin  # noqa: E402

FRAME = 20_000_000  # ns


def packet(seq, captured=None, data=b"opus"):
    return HEAD.pack(seq, seq * FRAME if captured is None else captured) + data


def played(outs):
    """[(seq, item)] as [seq or -seq for a gap]: easy to compare."""
    return [o.seq if o.item is not None else -o.seq - 1 for o in outs]


# PacketOrderer

def feed(orderer, steps):
    """steps: (seq, now) pushes or ("tick", now); everything played, in order."""
    out = []
    for step, now in steps:
        out += orderer.push(step, step, now) if step != "tick" else orderer.tick(now)
    return out


@pytest.mark.parametrize("steps, expected", [
    # in order: each at once
    ([(0, 0), (1, .02), (2, .04)], [0, 1, 2]),
    # a packet late by one: the ones after wait for it
    ([(0, 0), (2, .02), (1, .03)], [0, 1, 2]),
    ([(0, 0), (3, .02), (2, .03), (1, .035)], [0, 1, 2, 3]),  # three held: the window's whole
    # one that never comes: left to the decoder after 60 ms (from the one behind it)
    ([(0, 0), (2, .02), ("tick", .07)], [0]),
    ([(0, 0), (2, .02), ("tick", .08)], [0, -2, 2]),
    # the window's limit: a fourth packet behind the hole gives it up at once
    ([(0, 0), (2, .02), (3, .04), (4, .06)], [0]),  # 2, 3, 4 behind 1: the window
    ([(0, 0), (2, .02), (3, .04), (4, .05), (5, .051)], [0, -2, 2, 3, 4, 5]),
    # two missing in a row
    ([(0, 0), (3, .02), ("tick", .09)], [0, -2, -3, 3]),
    # a duplicate is nothing, an old one (its gap given up already) is dropped
    ([(0, 0), (0, .001), (1, .02)], [0, 1]),
    ([(0, 0), (2, .02), ("tick", .09), (1, .1), (3, .11)], [0, -2, 2, 3]),
    # a first packet that is not 0: the numbering starts there
    ([(7, 0), (8, .02)], [7, 8]),
])
def test_the_orderer_policy(steps, expected):
    orderer = PacketOrderer()
    assert played(feed(orderer, steps)) == expected


def test_the_orderer_counts_what_it_reports():
    orderer = PacketOrderer()
    feed(orderer, [(0, 0), (3, .01), (3, .02), ("tick", .09), (1, .1), (5, .12)])
    assert (orderer.lost, orderer.late, orderer.duplicates, orderer.restarts) == (2, 1, 1, 0)
    assert orderer.holding  # 5 waits for 4
    assert played(orderer.tick(.2)) == [-5, 5] and not orderer.holding and orderer.lost == 3


def test_the_window_is_three_packets_and_sixty_ms():
    assert (miclink.WINDOW, miclink.WAIT, miclink.JUMP) == (3, 0.06, 50)
    orderer = PacketOrderer()
    orderer.push(0, 0, 0)
    for seq in (2, 3, 4):  # 1 is missing: three packets wait for it
        assert orderer.push(seq, seq, 0.01) == []
    assert played(orderer.push(5, 5, 0.02)) == [-2, 2, 3, 4, 5]  # a fourth, and it is given up
    orderer.push(7, 7, 1.0)
    assert orderer.tick(1.059) == [] and played(orderer.tick(1.06)) == [-7, 7]


def test_a_big_jump_or_a_step_back_is_a_new_numbering():
    orderer = PacketOrderer()
    feed(orderer, [(0, 0), (1, .02), (3, .04)])  # 3 held, 2 missing
    assert played(orderer.push(1000, 1000, .06)) == [1000]  # no gap for the 999 before it, what was held is let go
    assert orderer.restarts == 1 and orderer.lost == 0 and not orderer.holding
    assert played(orderer.push(1001, 1001, .08)) == [1001]
    assert played(orderer.push(5, 5, .1)) == [5] and orderer.restarts == 2  # far back: not "old"
    # near, back: an old packet
    orderer.push(6, 6, .12)
    assert orderer.push(3, 3, .14) == [] and orderer.late == 1 and orderer.restarts == 2
    # exactly JUMP ahead is still the same numbering, a gap; one more is not
    orderer = PacketOrderer()
    orderer.push(0, 0, 0)
    assert orderer.push(1 + miclink.JUMP, 0, 0) != [] or orderer.restarts == 0
    assert orderer.restarts == 0
    orderer.push(2 + 2 * miclink.JUMP + 1, 0, 0.01)
    assert orderer.restarts == 1


def test_the_numbers_wrap_at_two_to_the_32():
    orderer = PacketOrderer()
    assert played(feed(orderer, [(0xFFFFFFFE, 0), (0xFFFFFFFF, .02), (0, .04), (1, .06)])) == \
        [0xFFFFFFFE, 0xFFFFFFFF, 0, 1]
    assert orderer.restarts == 0
    # late across the wrap, then the hole across the wrap
    orderer = PacketOrderer()
    assert played(feed(orderer, [(0xFFFFFFFF, 0), (1, .02), (0, .03)])) == [0xFFFFFFFF, 0, 1]
    orderer = PacketOrderer()
    out = feed(orderer, [(0xFFFFFFFE, 0), (0, .02), ("tick", .09)])
    assert [o.seq for o in out] == [0xFFFFFFFE, 0xFFFFFFFF, 0] and [o.item is None for o in out] == [False, True, False]
    assert orderer.push(0xFFFFFFFF, 1, .1) == [] and orderer.late == 1  # the one that was given up


def test_the_orderer_tick_is_nothing_when_nothing_is_held():
    orderer = PacketOrderer()
    assert orderer.tick(5.0) == [] and not orderer.holding
    orderer.push(0, 0, 0)
    assert orderer.tick(9.0) == [] and not orderer.holding


# MicReceiver

PCM = "audioconvert ! audio/x-raw,format=S16LE,rate=48000,channels=1 ! appsink name=out emit-signals=true sync=false"
ANSWER = {"type": "microphone-link", "codec": "opus", "rate": 48000, "channels": 1, "frame_ms": 20}


def receiver_with(tail="fakesink", media=None, chains=None):
    return miclink.MicReceiver(media, "ab12cd34", tail, (chains if chains is not None else []).append)


def spy_source(receiver):
    """A receiver that takes what is pushed into a list instead of an appsrc."""
    got = []
    receiver._source = object()
    receiver._push = lambda source, entry: got.append(entry if isinstance(entry, int) else entry.pts)
    return got


def test_the_buffers_are_the_tablets_pace_not_the_arrivals():
    receiver = receiver_with()
    got = spy_source(receiver)
    base = 5_000_000_000_000  # the tablet's boot clock
    now = [0.0]
    receiver._clock = lambda: now[0]
    # 0, 2, 1, 3: the first two arrive together, 1 late, with jitter
    for seq, at in ((0, 0.0), (2, 0.0), (1, 0.035), (3, 0.05)):
        now[0] = at
        receiver._packet(packet(seq, base + seq * FRAME))
    assert got == [0, FRAME, 2 * FRAME, 3 * FRAME]
    assert receiver.losses() == (4, 0, 0, 0)


def test_a_missing_packet_is_a_gap_for_its_20_ms():
    receiver = receiver_with()
    got = spy_source(receiver)
    now = [0.0]
    receiver._clock = lambda: now[0]
    receiver._packet(packet(0))
    receiver._packet(packet(2))
    now[0] = 0.1
    receiver._play(receiver.orderer.tick(now[0]))
    assert got == [0, FRAME, 2 * FRAME]  # the gap's pts is the packet's that did not come: an int
    assert receiver.losses()[:2] == (2, 1)


def test_a_gap_is_a_pts_and_a_packet_is_a_buffer():
    receiver = receiver_with()
    entries = []
    receiver._source = object()
    receiver._push = lambda source, entry: entries.append(entry)
    receiver._packet(packet(0, 1000))
    receiver._packet(packet(2, 1000 + 2 * FRAME))
    receiver._play(receiver.orderer.tick(receiver._clock() + 1))
    assert isinstance(entries[0], Gst.Buffer) and entries[0].pts == 0 and entries[0].duration == FRAME
    assert entries[0].has_flags(Gst.BufferFlags.DISCONT)  # the first of a channel
    assert entries[1] == FRAME and isinstance(entries[2], Gst.Buffer) and entries[2].pts == 2 * FRAME
    assert not entries[2].has_flags(Gst.BufferFlags.DISCONT)


def test_a_message_without_an_opus_packet_is_malformed():
    receiver = receiver_with()
    got = spy_source(receiver)
    receiver._packet(b"\x00" * 5)
    receiver._packet(HEAD.pack(0, 0))  # a head and nothing
    assert got == [] and receiver.malformed == 2 and receiver.losses() == (0, 0, 0, 0)


def test_the_packets_before_the_answer_wait_and_go_in_order_after_it():
    chains = []
    receiver = receiver_with("fakesink", chains=chains)
    try:
        for seq in range(miclink.EARLY + 5):
            receiver._packet(packet(seq))
        assert len(receiver._early) == miclink.EARLY and receiver.pipeline is None
        receiver.answer(ANSWER)
        assert chains == [receiver.pipeline] and not receiver._early
    finally:
        receiver.close()


def test_the_answer_must_be_opus_48k_mono():
    chains = []
    receiver = receiver_with("fakesink", chains=chains)
    try:
        for bad in ({"codec": "aac"}, {"codec": "opus", "rate": 44100, "channels": 1},
                    {"codec": "opus", "rate": 48000, "channels": 2}, {"codec": "opus", "rate": 48000},
                    {"codec": "opus", "rate": 48000, "channels": 1, "frame_ms": "20"},
                    {"codec": "opus", "rate": 48000, "channels": 1, "frame_ms": 0}, {}):
            with pytest.raises(ValueError):
                receiver.answer(bad)
        assert chains == [] and receiver.pipeline is None
        receiver.answer(ANSWER)
        assert chains == [receiver.pipeline] and receiver.offer() is None and receiver.offered == ["opus"]
    finally:
        receiver.close()


def test_the_decoders_queue_is_bounded_and_drops_the_oldest():
    receiver = receiver_with()
    try:
        receiver.answer(ANSWER)
        source = receiver._source
        assert source.get_property("max-buffers") == miclink.QUEUE_MAX
        assert source.get_property("max-bytes") == 0
        assert source.get_property("leaky-type") == 2  # downstream: the oldest go
    finally:
        receiver.close()


def test_a_chain_that_cannot_start_ends_the_pipeline_and_the_answer():
    def broken(pipeline):
        raise RuntimeError("no stream")
    receiver = miclink.MicReceiver(None, "ab12cd34", "fakesink", broken)
    with pytest.raises(RuntimeError):
        receiver.answer(ANSWER)
    assert receiver.pipeline is None
    receiver.close()


def test_the_session_ends_when_its_channel_does_or_its_chain_fails():
    receiver = receiver_with()
    spy_source(receiver)
    assert receiver.failed() is None
    receiver.attach(FakeChannel([packet(0)]))
    assert receiver.failed() == "the media channel ended"
    receiver = receiver_with()
    receiver.fail("could not link Plus One's stream into the source")
    receiver.fail("another")
    assert receiver.failed() == "could not link Plus One's stream into the source"


def test_a_closed_session_closes_the_channel_it_is_given():
    receiver = receiver_with()
    receiver.close()
    channel = FakeChannel([packet(0)])
    receiver.attach(channel)
    assert channel.closed and receiver.received == 0


def test_the_reader_plays_a_held_packet_when_its_time_runs_out():
    receiver = receiver_with()
    got = spy_source(receiver)
    now = [0.0]
    receiver._clock = lambda: now[0]
    receiver.attach(FakeChannel([packet(0), packet(2)], clock=now, silent=1))
    assert got == [0, FRAME, 2 * FRAME]  # the silent read took the clock 0.3 s on: 1 is given up


def test_the_media_serves_the_feature_and_hands_the_channel_to_its_session():
    media = camlink.Media(miclink.FEATURE)
    assert media.feature == "mic-media" and camlink.Media().feature == "camera-media"
    receiver = receiver_with("fakesink", media)
    receiver._tablet = types.SimpleNamespace(device="a1b2")
    got = spy_source(receiver)
    try:
        stranger = FakeChannel([], name="00000000")
        media._incoming(stranger)
        assert stranger.closed
        other = FakeChannel([packet(0)], device="another tablet")
        media._incoming(other)
        assert other.closed and got == []
        mine = FakeChannel([packet(0), packet(1)])
        media._incoming(mine)
        assert mine.closed and got == [0, FRAME]
    finally:
        receiver.close()


def test_the_media_serves_the_name_it_is_given(monkeypatch):
    served = []

    class Link:
        def serve(self, feature, handler):
            served.append(feature)
            return types.SimpleNamespace(close=lambda: None)

        def close(self):
            pass
    monkeypatch.setattr(camlink, "plusone_link", types.SimpleNamespace(Link=Link))
    camlink.Media(miclink.FEATURE).start()
    camlink.Media().start()
    assert served == ["mic-media", "camera-media"]


# The transport's choice, and the request

class FakeConnection:
    def __init__(self, version, key="microphone"):
        self.features = {key: version} if version is not None else {}

    def devices(self):
        return [{"id": "other", "features": {"microphone": 2}}, {"id": "a1b2" + "0" * 60, "features": self.features}]

    def close(self):
        pass


def channel_link(version, *replies):
    return devices.channels.ChannelLink(FakeConnection(version), "a1b2" + "0" * 60, "microphone",
                                        FakeControl(*replies))


def test_the_microphone_goes_over_the_link_for_a_tablet_that_has_it(monkeypatch):
    monkeypatch.delenv("PLUSONE_MICROPHONE", raising=False)
    assert devices.microphone_over_link(channel_link(2)) and devices.microphone_over_link(channel_link(3))
    assert not devices.microphone_over_link(channel_link(1))  # a tablet of before
    assert not devices.microphone_over_link(channel_link(None))
    # the camera's version is not the microphone's
    tablet = devices.channels.ChannelLink(FakeConnection(2, "camera"), "a1b2" + "0" * 60, "microphone", FakeControl())
    assert not devices.microphone_over_link(tablet) and devices.camera_over_link(tablet)
    broken = channel_link(2)
    broken.connection.devices = lambda: (_ for _ in ()).throw(OSError("gone"))
    assert not devices.microphone_over_link(broken)


def test_the_environment_chooses_the_microphones_transport(monkeypatch):
    monkeypatch.setenv("PLUSONE_MICROPHONE", "webrtc")
    assert not devices.microphone_over_link(channel_link(2))
    monkeypatch.setenv("PLUSONE_MICROPHONE", "link")
    assert devices.microphone_over_link(channel_link(1))
    assert not devices.microphone_over_link(object())  # no link to go over: not a ChannelLink
    monkeypatch.setattr(devices.channels, "plusone_link", None)  # no plusone_link on this PC
    assert not devices.microphone_over_link(channel_link(2))
    # the camera's variable is the camera's
    monkeypatch.setattr(devices.channels, "plusone_link", object())
    monkeypatch.setenv("PLUSONE_MICROPHONE", "webrtc")
    monkeypatch.setenv("PLUSONE_CAMERA", "link")
    assert devices.camera_over_link(channel_link(1))


def test_the_feed_asks_for_the_microphone_over_the_link_as_the_contract_says(monkeypatch):
    monkeypatch.delenv("PLUSONE_MICROPHONE", raising=False)
    tablet = channel_link(2, dict(ANSWER))
    monkeypatch.setattr(devices.channels, "connect", lambda app_id, kind: tablet)
    said, ready, made, webrtc = [], [], [], []
    monkeypatch.setattr(devices, "log", said.append)

    class Session(FakeReceiver):
        offered = ["opus"]

        def use_link(self, t):
            self.tablet = t

        def answer(self, reply):
            self.reply = reply
    feed = devices.Feed({"type": "microphone", "noise_reduction": True}, lambda: ([], "a1b2"),
                        lambda: webrtc.append(FakeReceiver()) or webrtc[-1], lambda: ready.append(1),
                        lambda reason: None, by_link=lambda use: made.append(Session()) or made[-1])
    feed.start()
    assert spin(lambda: ready)
    use = tablet.control.sent[0]["use"]
    assert tablet.control.sent == [{"type": "microphone", "noise_reduction": True, "use": use,
                                    "transport": "link", "codecs": ["opus"]}]  # no sdp
    assert webrtc == [] and made[0].tablet is tablet and made[0].reply["type"] == "microphone-link"
    assert "microphone: from the tablet, over the link" in said
    feed.stop()
    feed._thread.join(5)
    assert made[0].closed


def test_a_reply_that_is_not_microphone_link_makes_the_session_again(monkeypatch):
    monkeypatch.setenv("PLUSONE_MICROPHONE", "link")
    monkeypatch.setattr(devices, "RETRY", 0.05)
    tablets = [channel_link(2, {"type": "camera-link"}), channel_link(2, dict(ANSWER, codec="aac"))]
    monkeypatch.setattr(devices.channels, "connect", lambda app_id, kind: tablets.pop(0) if tablets else None)
    problems, made = [], []

    class Strict(FakeReceiver):
        offered = ["opus"]

        def answer(self, reply):
            miclink.MicReceiver(None, "x", "fakesink", lambda p: None).answer(reply)
    feed = devices.Feed({"type": "microphone"}, lambda: ([], "a1b2"), FakeReceiver, lambda: None,
                        problems.append, by_link=lambda use: made.append(Strict()) or made[-1])
    feed.start()
    assert spin(lambda: len(made) >= 2 and len(problems) >= 2)  # the wrong type, then the wrong codec: both go again
    feed.stop()
    feed._thread.join(5)
    assert all(m.closed for m in made[:2]) and problems[:2] == ["away", "away"]


def test_the_links_loss_line_for_the_microphone_says_its_own_words(monkeypatch):
    monkeypatch.setenv("PLUSONE_MICROPHONE", "link")
    tablet = channel_link(2, dict(ANSWER))
    monkeypatch.setattr(devices.channels, "connect", lambda app_id, kind: tablet)
    said = []
    monkeypatch.setattr(devices, "log", lambda *parts: said.append(" ".join(str(p) for p in parts)))
    session = miclink.MicReceiver(None, "x", "fakesink", lambda p: None)
    session.answer = lambda reply: None
    session.received, session.orderer.lost, session.orderer.late = 120, 2, 1
    feed = devices.Feed({"type": "microphone"}, lambda: ([], "a1b2"), FakeReceiver, lambda: None, lambda r: None,
                        by_link=lambda use: session)
    feed.start()
    assert spin(lambda: "microphone: 120 packets, lost 2, late 1, new numberings 0" in said)
    feed.stop()
    feed._thread.join(5)


def test_the_microphone_chooses_the_link_for_its_feed(monkeypatch):
    requests = []

    class FakeFeed:
        def __init__(self, request, where, receiver, ready, problem, by_link=None):
            requests.append((request, by_link))

        def start(self):
            pass

        def stop(self):
            pass
    monkeypatch.setattr(devices, "Feed", FakeFeed)
    monkeypatch.setattr(devices, "voice", lambda wanted: ("volume", wanted))
    app = FakeApp()
    app.settings = types.SimpleNamespace(microphone_noise="light")
    mic = devices.Microphone(app)
    mic.begin()
    request, by_link = requests[0]
    assert request == {"type": "microphone", "noise_reduction": True} and by_link == mic._by_link


def test_the_microphone_serves_mic_media_once_and_stops_with_the_microphone(monkeypatch):
    started = []

    class Media:
        def __init__(self, feature):
            started.append(self)
            self.feature, self.closed = feature, False

        def start(self):
            pass

        def alive(self):
            return not self.dead

        dead = False

        def register(self, use, session):
            pass

        def forget(self, use, session):
            pass

        def close(self):
            self.closed = True
    monkeypatch.setattr(devices.camlink, "Media", Media)
    mic = devices.Microphone(FakeApp())
    mic.chain, mic.feed = "volume", object()
    first = mic._by_link("ab12cd34")
    second = mic._by_link("00000001")  # the session made again: the same service
    assert len(started) == 1 and started[0].feature == "mic-media" and first.offered == ["opus"]
    # plus-one-link restarted: its serving thread is gone, the media is closed and made again.
    started[0].dead = True
    third = mic._by_link("00000002")
    assert len(started) == 2 and started[0].closed and mic._media is started[1] and third.media is started[1]
    first.close()
    second.close()
    mic.feed = None
    with pytest.raises(RuntimeError):
        mic._by_link("00000002")  # stopped meanwhile: nothing served again
    mic.disable()
    assert started[0].closed and mic._media is None


def test_both_chains_share_what_follows_the_decoder(monkeypatch):
    mic = devices.Microphone(FakeApp())
    mic.chain = "volume"
    name, tail = mic._decode_tail()
    assert name.startswith(devices.MIC_FEED + "-") and f"node.name={name}," in tail
    assert tail.startswith("audioconvert ! audioresample") and "! volume !" in tail and tail.endswith("node.latency=480/48000\"")
    assert devices.MIC_FEED in mic._decode_tail()[0] and mic._decode_tail()[0] != name  # one of its own each time
    # WebRTC's chain: depayloaded, the same decoder, the same tail
    linked = []
    mic.rtc = types.SimpleNamespace(link=lambda pipeline, pad, chain: linked.append(chain))
    streams = []
    mic._link_stream = lambda receiver, stream: streams.append(stream)
    receiver = types.SimpleNamespace(pipeline=object())
    mic._on_pad(receiver, object())
    stream = streams[0]
    numbered = lambda text: re.sub(r"plusone-mic-feed-\d+", "NAME", text)  # noqa: E731
    assert numbered(linked[0]) == numbered(f"rtpopusdepay ! {miclink.DECODER} ! " + mic._decode_tail()[1])
    assert f"node.name={stream}," in linked[0]
    assert miclink.DECODER == "opusdec plc=true use-inband-fec=true"
    # the link's: the receiver is made with the tail and links its stream when its chain is up
    mic.feed = object()
    monkeypatch.setattr(devices.camlink, "Media", lambda feature: types.SimpleNamespace(
        start=lambda: None, register=lambda use, session: None, forget=lambda use, session: None,
        close=lambda: None))
    session = mic._by_link("ab12cd34")
    try:
        assert session.tail.startswith("audioconvert ! audioresample ! audio/x-raw,format=F32LE,rate=48000,channels=1 ! volume")
    finally:
        session.close()


def test_the_stream_is_linked_when_the_link_chain_is_up_and_failure_ends_the_session(monkeypatch):
    monkeypatch.setattr(devices, "link_feed", lambda name: False)
    mic = devices.Microphone(FakeApp())
    receiver = receiver_with()
    mic._link_stream(receiver, "plusone-mic-feed-1")
    assert spin(lambda: receiver.failed() is not None, timeout=2)
    assert receiver.failed() == "could not link Plus One's stream into the source"


# Real GStreamer: an Opus stream cut as the tablet cuts it, a packet lost on the way.

def opus_packets(seconds=1.0):
    Gst.init(None)
    if not (Gst.ElementFactory.find("opusenc") and Gst.ElementFactory.find("opusdec")
            and Gst.ElementFactory.find("audiotestsrc")):
        pytest.skip("no opusenc/opusdec here")
    count = int(seconds * 50)
    encoder = Gst.parse_launch(
        f"audiotestsrc wave=sine freq=440 volume=0.5 num-buffers={count} samplesperbuffer=960 "
        "! audio/x-raw,format=S16LE,rate=48000,channels=1 "
        "! opusenc frame-size=20 audio-type=voice bitrate=32000 inband-fec=true packet-loss-percentage=10 "
        "! appsink name=out sync=false")
    encoder.set_state(Gst.State.PLAYING)
    sink = encoder.get_by_name("out")
    packets = []
    while (sample := sink.emit("pull-sample")) is not None:
        buffer = sample.get_buffer()
        ok, info = buffer.map(Gst.MapFlags.READ)
        packets.append(bytes(info.data))
        buffer.unmap(info)
    encoder.set_state(Gst.State.NULL)
    return packets


def decoded_samples(packets, drop=(), conceal=True):
    """The samples the receiver's chain gives for the packets cut as the tablet cuts them (seq |
    captured | opus), those in drop lost on the way. Returns (count, the receiver)."""
    messages = [HEAD.pack(seq, 7_000_000_000 + seq * FRAME) + data
                for seq, data in enumerate(packets) if seq not in drop]
    receiver = miclink.MicReceiver(None, "ab12cd34", PCM, lambda pipeline: None)
    if not conceal:
        deliver = receiver._deliver
        receiver._deliver = lambda entry: None if isinstance(entry, int) else deliver(entry)
    now = [0.0]
    receiver._clock = lambda: now[0]
    counted = [0]
    receiver.answer(ANSWER)
    try:
        def new_sample(sink):
            buffer = sink.emit("pull-sample").get_buffer()
            counted[0] += buffer.get_size() // 2
            return Gst.FlowReturn.OK
        receiver.pipeline.get_by_name("out").connect("new-sample", new_sample)
        receiver.attach(FakeChannel(messages, clock=now, silent=1))  # then 0.3 s of silence: what is held plays
        receiver._source.emit("end-of-stream")
        bus = receiver.pipeline.get_bus()
        message = bus.timed_pop_filtered(5 * Gst.SECOND, Gst.MessageType.EOS | Gst.MessageType.ERROR)
        assert message is not None and message.type == Gst.MessageType.EOS, message and message.parse_error()
        return counted[0], receiver
    finally:
        receiver.close()


def test_a_lost_packet_is_concealed_by_the_decoder():
    packets = opus_packets(1.0)
    whole, receiver = decoded_samples(packets)
    assert receiver.losses() == (len(packets), 0, 0, 0) and whole >= (len(packets) - 2) * 960
    # one packet lost in the middle: the same duration comes out (the decoder made it up)
    count, receiver = decoded_samples(packets, drop={20})
    assert receiver.losses() == (len(packets) - 1, 1, 0, 0)
    assert count == whole
    # without the gap told to the decoder, the sound is 20 ms short (what the test is about)
    count, _receiver = decoded_samples(packets, drop={20}, conceal=False)
    assert count == whole - 960
    # three lost, one and two apart, and the tail of the stream: the same
    count, receiver = decoded_samples(packets, drop={10, 11, 30, 48})
    assert count == whole and receiver.losses()[1] == 4


def test_the_cut_packets_are_what_the_contract_says():
    head = HEAD.pack(0xFFFFFFFF, -1)
    assert HEAD.size == 12 and head == bytes([0xFF] * 12)  # u32 BE, i64 BE
    assert HEAD.pack(1, 2) == bytes([0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 2])
    assert json.loads(json.dumps(ANSWER))["frame_ms"] == miclink.FRAME_MS
