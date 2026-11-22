"""The camera over the link (plusone/camlink.py, docs/CAMERA-LINK.md): pieces
into frames, and frames into a decoder."""
import json
import threading
import types

import gi
import pytest

gi.require_version("Gst", "1.0")
from gi.repository import Gst  # noqa: E402

from plusone import camlink, devices  # noqa: E402
from plusone.camlink import FrameAssembler, PIECE  # noqa: E402

from conftest import wait_for  # noqa: E402

DATA = 1200 - PIECE.size  # what a piece of 1200 bytes (its header with it) carries


def piece(frame, index, count, data=b"x", key=False, captured=0):
    return PIECE.pack(1 if key else 0, frame, index, count, captured) + data


def whole(frame, data=b"d", key=False, captured=0):
    return piece(frame, 0, 1, data, key, captured)


def numbers(frames):
    return [f.number for f in frames]


def test_the_header_is_17_bytes_big_endian():
    assert PIECE.size == 17
    assert PIECE.pack(1, 2, 3, 4, 5) == bytes([1, 0, 0, 0, 2, 0, 3, 0, 4]) + (5).to_bytes(8, "big")


def test_frames_in_order_come_whole_from_their_pieces():
    assembler = FrameAssembler()
    assert assembler.push(piece(0, 0, 3, b"aa", key=True, captured=77)) == []
    assert assembler.push(piece(0, 1, 3, b"bb", key=True, captured=77)) == []
    [frame] = assembler.push(piece(0, 2, 3, b"cc", key=True, captured=77))
    assert (frame.number, frame.key, frame.captured, frame.data) == (0, True, 77, b"aabbcc")
    [frame] = assembler.push(whole(1, b"p"))
    assert (frame.number, frame.key, frame.data) == (1, False, b"p")
    assert (assembler.pieces, assembler.frames, assembler.given_up) == (4, 2, 0)
    assert assembler.synced and not assembler.needs_keyframe


def test_the_pieces_of_a_frame_may_come_in_any_order():
    assembler = FrameAssembler()
    assert assembler.push(piece(0, 2, 3, b"cc", key=True)) == []
    assert assembler.push(piece(0, 0, 3, b"aa", key=True)) == []
    [frame] = assembler.push(piece(0, 1, 3, b"bb", key=True))
    assert frame.data == b"aabbcc" and frame.key  # the key flag, from any piece


def test_nothing_is_decoded_until_a_key_frame():
    assembler = FrameAssembler()
    assert assembler.push(whole(5)) == [] and assembler.needs_keyframe  # a P frame first: asked for
    assert assembler.push(whole(6)) == [] and assembler.skipped == 2
    assert numbers(assembler.push(whole(7, key=True))) == [7]
    assert not assembler.needs_keyframe
    assert numbers(assembler.push(whole(8))) == [8]
    assert assembler.given_up == 0  # not seeing the frames before the first is no loss of this one


def test_a_frame_whose_last_piece_comes_after_the_next_frame_is_whole_is_decoded_in_order():
    # QUIC sends the lost packet again while the next frame's stream is delivered.
    assembler = FrameAssembler()
    assembler.push(whole(0, key=True), 0.0)
    assert assembler.push(piece(1, 0, 2, b"a"), 0.1) == []
    assert assembler.push(whole(2, b"two"), 0.11) == []  # held, not dropped
    assert assembler.push(whole(3, b"three"), 0.12) == [] and assembler.holding
    assert assembler.tick(0.2) == []  # within GRACE: waiting
    frames = assembler.push(piece(1, 1, 2, b"b"), 0.3)  # the retransmission
    assert [(f.number, f.data) for f in frames] == [(1, b"ab"), (2, b"two"), (3, b"three")]
    assert assembler.given_up == 0 and assembler.late == 0 and assembler.synced and not assembler.needs_keyframe
    assert not assembler.holding


def test_a_frame_that_never_completes_is_given_up_after_the_grace():
    assembler = FrameAssembler()
    assembler.push(whole(0, key=True), 0.0)
    assembler.push(piece(1, 0, 2), 0.05)
    assert assembler.push(whole(2), 0.1) == [] and assembler.push(whole(3), 0.2) == []
    assert not assembler.needs_keyframe and assembler.tick(0.1 + camlink.GRACE - 0.01) == []
    assert assembler.tick(0.1 + camlink.GRACE + 0.01) == []  # 2 and 3 are not decoded: sync is lost
    assert assembler.given_up == 1 and assembler.needs_keyframe and assembler.skipped == 2
    assert assembler.push(piece(1, 1, 2), 1.0) == [] and assembler.late == 1  # too late now
    assert assembler.push(whole(4), 1.0) == []
    assert numbers(assembler.push(whole(5, key=True), 1.1)) == [5]
    assert not assembler.needs_keyframe and numbers(assembler.push(whole(6), 1.2)) == [6]


def test_more_than_max_held_frames_pending_gives_up_the_missing_one():
    assembler = FrameAssembler()
    assembler.push(whole(0, key=True), 0.0)
    assembler.push(piece(1, 0, 2), 0.0)  # 1 never completes
    for number in range(2, 1 + camlink.MAX_HELD):
        assert assembler.push(whole(number), 0.0) == []
    assert assembler.given_up == 0 and len(assembler._pending) == camlink.MAX_HELD
    assert assembler.push(whole(1 + camlink.MAX_HELD), 0.0) == []  # one more than it holds: no waiting for the grace
    assert assembler.given_up == 1 and assembler.needs_keyframe and not assembler._pending
    assert assembler.skipped == camlink.MAX_HELD  # 2 to 9: whole, of no use


def test_pieces_of_frames_that_never_complete_do_not_pile_up():
    assembler = FrameAssembler()
    assembler.push(whole(0, key=True), 0.0)
    for number in range(1, 40):
        assembler.push(piece(number, 0, 2), 0.0)  # every frame loses its second piece
        assert len(assembler._pending) <= camlink.MAX_HELD + 1
    assert assembler.given_up >= 24 and assembler.needs_keyframe


def test_a_number_that_jumps_far_ahead_gives_up_what_is_between():
    assembler = FrameAssembler()
    assembler.push(whole(0, key=True), 0.0)
    assembler.push(whole(1), 0.0)
    far = 2 + camlink.MAX_HELD + 5
    assert assembler.push(whole(far), 0.0) == []  # the link gave up groups 2 to far - 1
    assert assembler.given_up == far - 2 and assembler.needs_keyframe
    assert numbers(assembler.push(whole(far + 1, key=True), 0.0)) == [far + 1]
    assert numbers(assembler.push(whole(far + 2), 0.0)) == [far + 2]


def test_a_whole_key_frame_resyncs_at_once_whatever_is_incomplete_before_it():
    assembler = FrameAssembler()
    assembler.push(whole(0, key=True), 0.0)
    assembler.push(piece(1, 0, 2), 0.0)  # incomplete
    assert assembler.push(whole(2), 0.0) == []  # whole, held
    assert numbers(assembler.push(whole(3, key=True), 0.0)) == [3]  # no waiting for the grace
    assert assembler.given_up == 1 and assembler.skipped == 1  # 1 was not whole; 2 was, and is of no use
    assert assembler.synced and not assembler.needs_keyframe
    assert numbers(assembler.push(whole(4), 0.0)) == [4]


def test_an_incomplete_key_frame_is_given_up_and_the_next_is_waited_for():
    assembler = FrameAssembler()
    assembler.push(whole(0, key=True), 0.0)
    assembler.push(piece(1, 0, 2, key=True), 0.0)  # a key frame with a piece lost
    assert assembler.push(whole(2), 0.0) == []
    assert assembler.tick(1.0) == [] and assembler.needs_keyframe and assembler.given_up == 1
    assert numbers(assembler.push(whole(3, key=True), 1.0)) == [3]
    assert not assembler.needs_keyframe


def test_a_piece_sent_twice_counts_once():
    assembler = FrameAssembler()
    assert assembler.push(piece(0, 0, 2, b"a", key=True)) == []
    assert assembler.push(piece(0, 0, 2, b"a", key=True)) == []
    [frame] = assembler.push(piece(0, 1, 2, b"b", key=True))
    assert frame.data == b"ab"
    assert assembler.push(piece(0, 1, 2, b"b", key=True)) == []  # after the frame was decoded: late
    assert assembler.duplicates == 1 and assembler.late == 1 and assembler.pieces == 2 and assembler.frames == 1
    assembler.push(piece(2, 0, 2))
    assert assembler.push(piece(2, 0, 2)) == [] and assembler.duplicates == 2  # a held frame's
    assert assembler.pieces == 3


def test_a_message_that_is_no_piece_is_left_out():
    assembler = FrameAssembler()
    assert assembler.push(b"short") == []
    assert assembler.push(piece(0, 3, 3)) == []  # index past the count
    assert assembler.push(piece(0, 0, 0)) == []
    assembler.push(piece(0, 0, 2, key=True))
    assert assembler.push(piece(0, 1, 3, key=True)) == []  # another count for the same frame
    assert assembler.malformed == 4 and assembler.pieces == 1


def test_the_frame_numbers_wrap():
    assembler = FrameAssembler()
    assembler.push(whole(0xFFFFFFFE, key=True))
    assert numbers(assembler.push(whole(0xFFFFFFFF))) == [0xFFFFFFFF]
    assert numbers(assembler.push(whole(0))) == [0] and assembler.given_up == 0
    assert assembler.push(whole(0xFFFFFFFF)) == [] and assembler.late == 1  # an old one, across the wrap
    # Held across the wrap too: 1 after 0xFFFFFFFF... in order when the older one comes.
    assembler.push(whole(2), 0.0)
    assert assembler.push(whole(3), 0.0) == []
    assert numbers(assembler.push(whole(1), 0.0)) == [1, 2, 3]
    other = FrameAssembler()
    other.push(whole(0xFFFFFFFE, key=True))
    assert other.push(whole(0)) == []  # 0xFFFFFFFF missing
    assert numbers(other.push(whole(0xFFFFFFFF))) == [0xFFFFFFFF, 0] and other.given_up == 0


def test_a_new_channel_starts_the_numbering_again():
    assembler = FrameAssembler()
    assembler.push(whole(900, key=True))
    assembler.reset()
    assert numbers(assembler.push(whole(0, key=True))) == [0]
    assert assembler.pieces == 2 and assembler.given_up == 0  # the counters go on


# The receiver, with a fake channel.

class FakeChannel:
    """recv() gives the messages; then, `silent` times, nothing (moving clock on by
    0.3 s each); then b"" (the channel's end)."""

    def __init__(self, messages, name="ab12cd34", device="a1b2", clock=None, silent=0):
        self.messages = list(messages)
        self.name, self.device, self.closed = name, device, False
        self.clock, self.silent = clock, silent

    def recv(self, timeout=None):
        if self.messages:
            return self.messages.pop(0)
        if self.silent:
            self.silent -= 1
            self.clock[0] += 0.3
            return None
        return b""

    def close(self):
        self.closed = True


class FakeTablet:
    device = "a1b2"

    def __init__(self):
        self.sent = []

    def send(self, message):
        self.sent.append(message)


def receiver_with(tail, media=None, chains=None):
    receiver = camlink.LinkReceiver(media, "ab12cd34", tail, (chains if chains is not None else []).append)
    receiver.use_link(FakeTablet())
    return receiver


def test_the_receiver_asks_for_a_key_frame_at_a_loss_not_more_often_than_it_may():
    receiver = receiver_with("fakesink")
    now = [100.0]
    receiver._clock = lambda: now[0]
    try:
        assert receiver.request_key_frame() and not receiver.request_key_frame()  # within ASK_MIN
        assert wait_for(lambda: receiver._tablet.sent == [{"type": "keyframe"}])
        now[0] += camlink.ASK_MIN + 0.01
        assert receiver.request_key_frame()
        assert wait_for(lambda: len(receiver._tablet.sent) == 2)
        # Frame 2 after 0: held for the grace (QUIC may send 1 again), nothing asked; then
        # given up, and asked at once, and again only after ASK_AGAIN.
        receiver.assembler.push(whole(0, key=True), now[0])
        now[0] += 1.0
        receiver._piece(whole(2))
        assert receiver.asked == 2
        now[0] += camlink.GRACE + 0.01
        receiver._after(receiver.assembler.tick(now[0]))
        assert receiver.asked == 3 and receiver.losses() == (2, 1, 0, 3)
        for number in (3, 4, 5):
            now[0] += 0.2
            receiver._piece(whole(number))
        assert receiver.asked == 3
        now[0] += camlink.ASK_AGAIN
        receiver._piece(whole(6))
        assert receiver.asked == 4
        receiver._piece(whole(7, key=True))  # the key frame came: sync again, no more asking
        now[0] += 5
        receiver._piece(whole(8))
        assert receiver.asked == 4
    finally:
        receiver.close()


def test_a_closed_channel_ends_the_session_and_a_closed_session_asks_nothing():
    receiver = receiver_with("fakesink")
    assert receiver.failed() is None
    channel = FakeChannel([whole(0, key=True)])
    receiver.attach(channel)
    assert channel.closed and receiver.failed() == "the media channel ended"
    receiver.close()
    assert not receiver.request_key_frame()


def test_the_answer_must_be_h264_and_starts_the_chain():
    chains = []
    receiver = receiver_with("fakesink", chains=chains)
    try:
        with pytest.raises(ValueError):
            receiver.answer({"type": "camera-link", "codec": "vp8"})
        assert chains == []
        receiver.answer({"type": "camera-link", "codec": "h264", "width": 1280, "height": 720, "fps": 30})
        assert chains == [receiver.pipeline] and receiver.offer() is None
    finally:
        receiver.close()


def test_the_media_gives_a_channel_to_the_session_of_its_use_and_closes_others():
    media = camlink.Media()
    receiver = receiver_with("fakesink", media)
    try:
        stranger = FakeChannel([], name="00000000")
        media._incoming(stranger)
        assert stranger.closed
        other = FakeChannel([], device="another tablet")
        media._incoming(other)
        assert other.closed and receiver.failed() is None  # a tablet that is not the session's
        mine = FakeChannel([whole(0, key=True)])
        media._incoming(mine)  # runs until the channel ends
        assert mine.closed and receiver.assembler.frames == 1
    finally:
        receiver.close()
    late = FakeChannel([])
    media._incoming(late)  # the session is gone
    assert late.closed


# Real GStreamer: an encoded stream cut as the tablet cuts it.

def decoder_name():
    Gst.init(None)
    return devices.h264_decoder() if Gst.ElementFactory.find("x264enc") else None


def encoded_frames(count):
    """H.264 Annex B access units [(key, bytes)] of a test picture, key frames each 15."""
    pipeline = Gst.parse_launch(
        f"videotestsrc num-buffers={count} ! video/x-raw,width=320,height=240,framerate=30/1 "
        f"! x264enc tune=zerolatency key-int-max=15 bframes=0 ! h264parse "
        f"! video/x-h264,stream-format=byte-stream,alignment=au ! appsink name=out sync=false")
    sink = pipeline.get_by_name("out")
    pipeline.set_state(Gst.State.PLAYING)
    frames = []
    while (sample := sink.emit("try-pull-sample", 5 * Gst.SECOND)) is not None:
        buffer = sample.get_buffer()
        ok, info = buffer.map(Gst.MapFlags.READ)
        frames.append((not buffer.has_flags(Gst.BufferFlags.DELTA_UNIT), bytes(info.data)))
        buffer.unmap(info)
    pipeline.set_state(Gst.State.NULL)
    return frames


def cut(frames, lost=()):
    """The messages the tablet sends: each frame in pieces of 1200 bytes at most (the
    head is the link's), captured at 30 fps; (frame, piece) in lost left out."""
    messages = []
    for number, (key, data) in enumerate(frames):
        chunks = [data[i:i + DATA] for i in range(0, len(data), DATA)]
        for index, chunk in enumerate(chunks):
            if (number, index) not in lost:
                messages.append(piece(number, index, len(chunks), chunk, key, number * 33_333_333))
    assert all(len(m) <= 1200 for m in messages)
    return messages


def test_encoded_frames_cut_into_pieces_are_decoded():
    decoder = decoder_name()
    if decoder is None:
        pytest.skip("no x264enc or H.264 decoder")
    frames = encoded_frames(45)
    assert [key for key, _ in frames][::15] == [True] * 3 and sum(key for key, _ in frames) == 3
    assert any(len(data) > DATA for _, data in frames)  # a frame in more than one piece (the key ones)
    picture, chains = [], []
    receiver = None
    tail = (f"h264parse ! {decoder} ! videoconvert ! video/x-raw,format=I420 "
            f"! appsink name=decoded emit-signals=true sync=false max-buffers=100")

    def decoded(sink):
        buffer = sink.emit("pull-sample").get_buffer()
        picture.append(round(buffer.pts / 33_333_333))
        return Gst.FlowReturn.OK

    now = [0.0]

    def run(messages, silent=0):
        nonlocal receiver
        now[0] = 0.0
        receiver = receiver_with(tail, chains=chains)
        receiver._clock = lambda: now[0]
        receiver.answer({"type": "camera-link", "codec": "h264"})
        receiver.pipeline.get_by_name("decoded").connect("new-sample", decoded)
        receiver.run(FakeChannel(messages, clock=now, silent=silent))
        receiver._source.emit("end-of-stream")  # what the decoder holds comes out
        return receiver

    # Nothing lost: every frame is decoded, and no key frame asked for.
    run(cut(frames))
    try:
        assert wait_for(lambda: len(picture) == 45)
        assert picture == list(range(45)) and receiver.asked == 0
        assert receiver.losses()[0] == len(cut(frames)) and receiver.losses()[1] == 0
    finally:
        receiver.close()

    # A piece of frame 17 lost for good: the frames after it are held until MAX_HELD are, then it is
    # given up, a key frame asked for once, and nothing decoded until frame 30 (the next key one).
    picture.clear()
    run(cut(frames, lost={(17, 0)}))
    try:
        assert wait_for(lambda: len(picture) >= 32)
        assert picture == list(range(17)) + list(range(30, 45))
        assert receiver.asked == 1 and receiver._tablet.sent == [{"type": "keyframe"}]
        assert receiver.losses()[1] == 1 and receiver.assembler.skipped == 12
    finally:
        receiver.close()

    # A piece of frame 40 lost, and the link goes quiet: after GRACE it is given up, a key frame asked for
    # once, and the four frames behind it are not decoded.
    picture.clear()
    run(cut(frames, lost={(40, 0)}), silent=2)
    try:
        assert wait_for(lambda: len(picture) >= 40)
        assert picture == list(range(40)) and wait_for(lambda: receiver._tablet.sent == [{"type": "keyframe"}])
        assert receiver.asked == 1 and receiver.losses()[1] == 1 and receiver.assembler.skipped == 4
    finally:
        receiver.close()


def test_the_answers_rotation_turns_the_decoded_picture():
    Gst.init(None)
    decoder = decoder_name()
    if decoder is None:
        pytest.skip("no x264enc or H.264 decoder")
    # A 64x32 picture with the tail the camera builds (a videoflip after the decoder).
    camera = devices.Camera.__new__(devices.Camera)
    camera.decoder, camera.out = decoder, "video/x-raw,format=I420"
    flipped = camera._decode_tail(rotate=True)
    assert "videoflip name=rotate" in flipped and "videoflip" not in camera._decode_tail()  # WebRTC's has none
    tail = flipped  # the output caps have no size here, so what videoscale gets is what comes out
    stream = Gst.parse_launch("videotestsrc num-buffers=1 ! video/x-raw,width=64,height=32,framerate=30/1 "
                              "! x264enc tune=zerolatency ! h264parse "
                              "! video/x-h264,stream-format=byte-stream,alignment=au ! appsink name=out sync=false")
    stream.set_state(Gst.State.PLAYING)
    sample = stream.get_by_name("out").emit("try-pull-sample", 5 * Gst.SECOND)
    stream.set_state(Gst.State.NULL)
    buffer = sample.get_buffer()
    ok, info = buffer.map(Gst.MapFlags.READ)
    data = bytes(info.data)
    buffer.unmap(info)
    for rotation, method, size in ((None, "none", (64, 32)), (0, "none", (64, 32)), (90, "clockwise", (32, 64)),
                                   (180, "rotate-180", (64, 32)), (270, "counterclockwise", (32, 64)),
                                   (45, "none", (64, 32))):
        sizes = []
        receiver = camlink.LinkReceiver(None, "ab12cd34", tail, lambda chain: None)
        try:
            def decoded(sink):
                structure = sink.emit("pull-sample").get_caps().get_structure(0)
                sizes.append((structure.get_value("width"), structure.get_value("height")))
                return Gst.FlowReturn.OK
            receiver.pipeline.get_by_name("decoded").connect("new-sample", decoded)
            receiver.answer({"type": "camera-link"} if rotation is None else {"type": "camera-link", "rotation": rotation})
            assert receiver._rotate.get_property("method").value_nick == method
            receiver._decode(camlink.Frame(0, True, 0, data))
            receiver._source.emit("end-of-stream")
            assert wait_for(lambda: sizes) and sizes[0] == size
        finally:
            receiver.close()


def test_a_reader_thread_ends_with_the_session():
    receiver = receiver_with("fakesink")
    never = types.SimpleNamespace(recv=lambda timeout=None: None, close=lambda: None, name="ab12cd34", device="a1b2")
    thread = threading.Thread(target=receiver.attach, args=(never,))
    thread.start()
    receiver.close()
    thread.join(5)
    assert not thread.is_alive()
    assert json.dumps(receiver.losses())  # still answers after the end
