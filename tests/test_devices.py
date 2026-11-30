"""The tablet's camera and microphone as the PC's: who uses them, and the tablet asked only then."""
import collections
import json
import threading
import time
import types

import gi
import pytest

gi.require_version("Gst", "1.0")
from gi.repository import GLib  # noqa: E402

from plusone import camlink, devices, link  # noqa: E402


def spin(until, timeout=5):
    end = time.monotonic() + timeout
    while time.monotonic() < end and not until():
        GLib.MainContext.default().iteration(False)
        time.sleep(0.005)
    return until()


def test_links_from_pw_link():
    parse = devices.LinkParser()
    assert parse("= plusone_mic:capture_MONO") is None
    # One there already, under its port; then one made and removed.
    assert parse("=   |-> pw-record:input_MONO") == ("=", ("plusone_mic:capture_MONO", "pw-record:input_MONO"))
    assert parse("+ plusone_mic:capture_MONO -> Chrome:input_MONO") == \
        ("+", ("plusone_mic:capture_MONO", "Chrome:input_MONO"))
    assert parse("- plusone_mic:capture_MONO -> Chrome:input_MONO")[0] == "-"
    assert parse("garbage") is None


def test_two_streams_of_one_program_are_two_links():
    # Chrome's new stream linked before its old one goes: the same ports' names.
    links = collections.Counter()
    chrome = ("Google Chrome:output_FL", devices.SPEAKERS_NAME + ":playback_FL")
    devices.counted(links, "=", chrome)
    devices.counted(links, "+", chrome)
    devices.counted(links, "-", chrome)
    assert links  # the new one's, still playing
    devices.counted(links, "-", chrome)
    devices.counted(links, "-", chrome)  # one never seen made: none, not less
    assert not links
    devices.counted(links, "+", chrome)
    assert links


def test_level_meters_do_not_record():
    def node(id, **props):
        return {"id": id, "type": "PipeWire:Interface:Node", "info": {"props": props}}

    def link(out, into):
        return {"type": "PipeWire:Interface:Link", "info": {"output-node-id": out, "input-node-id": into}}
    objects = [node(1, **{"node.name": devices.MIC_NAME}), node(2, **{"node.name": "plusone-mic-feed-1"}),
               node(3, **{"node.name": "GNOME Settings", "media.name": "Peak detect", "stream.monitor": True}),
               node(4, **{"node.name": "Google Chrome input"}), link(2, 1), link(1, 3)]
    assert devices.recorders(objects) == []  # Plus One's own stream in, a level meter out
    chrome = node(5, **{"node.name": "Chrome input", "application.name": "Google Chrome"})
    assert devices.recorders(objects + [link(1, 4)]) == ["Google Chrome input"]
    assert devices.recorders(objects + [chrome, link(1, 5)]) == ["Google Chrome"]


def test_opening_a_device_is_counted(tmp_path):
    path = tmp_path / "video9"
    path.write_bytes(b"")
    counts = []
    opened = devices.Opened(str(path), counts.append)
    try:
        first = open(path)
        assert spin(lambda: counts and counts[-1] == 1)
        second = open(path, "rb")
        assert spin(lambda: counts[-1] == 2)
        first.close()
        assert spin(lambda: counts[-1] == 1)
        second.close()
        assert spin(lambda: counts[-1] == 0)
    finally:
        opened.close()


def test_a_program_with_it_open_before_is_counted(tmp_path, monkeypatch):
    path = tmp_path / "video9"
    path.write_bytes(b"")
    before = open(path)  # a program's, before Plus One watched
    monkeypatch.setattr(devices, "holders", lambda p: 1 if p == str(path) else 0)
    counts = []
    opened = devices.Opened(str(path), counts.append)
    try:
        ours = open(path)  # Plus One's writer
        assert spin(lambda: counts and counts[-1] == 1)
        opened.started()
        assert (opened.baseline, opened.count) == (1, 2)
        before.close()
        assert spin(lambda: counts[-1] == 1)
        # Its closing seen; the next program's opening shows.
        after = open(path)
        assert spin(lambda: counts[-1] == 2)
        after.close()
        ours.close()
        assert spin(lambda: counts[-1] == 1)  # never below Plus One's own
    finally:
        opened.close()


def test_holders_are_other_processes(tmp_path):
    path = tmp_path / "video9"
    path.write_bytes(b"")
    with open(path):
        assert devices.holders(str(path)) == 0  # this process's own: not counted


class FakeApp:
    def __init__(self):
        self.changes = 0
        tablet = types.SimpleNamespace(app_id="a1b2" + "0" * 12)
        self.tablets = types.SimpleNamespace(active=lambda: tablet, addresses=lambda t: [("10.0.0.2", 47236)],
                                             targets=lambda t: [("10.0.0.2", 47236)])

    def devices_changed(self):
        self.changes += 1

    def notify(self, key, title, body, button=None, **args):
        self.notes = getattr(self, "notes", []) + [title]


class Probe(devices.Device):
    def __init__(self, app):
        super().__init__(app, "camera")
        self.calls = []

    def begin(self):
        self.calls.append("begin")

    def end(self):
        self.calls.append("end")


def test_the_tablet_only_while_a_program_uses_it(monkeypatch):
    monkeypatch.setattr(devices, "IN_USE_AFTER", 0.01)
    monkeypatch.setattr(devices, "IDLE_AFTER", 0.05)
    device = Probe(FakeApp())
    device.state = "ready"
    device._used(True)
    assert spin(lambda: device.calls == ["begin"]) and device.state == "in use"
    # A program that opens it to look at it and closes it at once: nothing.
    device._used(False)
    device._used(True)
    spin(lambda: False, timeout=0.15)
    assert device.calls == ["begin"]
    device._used(False)
    assert spin(lambda: device.calls == ["begin", "end"]) and device.state == "ready"


def test_nothing_while_switched_off(monkeypatch):
    monkeypatch.setattr(devices, "IN_USE_AFTER", 0.01)
    device = Probe(FakeApp())
    device._used(True)
    spin(lambda: False, timeout=0.1)
    assert device.calls == [] and device.state == "off"


class FakeWire:
    """The paired link as the feed uses it: what it sends, the app's answer."""

    def __init__(self, reply):
        self.sent, self.reply, self.hung_up = [], reply, threading.Event()

    def send(self, message, payload=None):
        self.sent.append(message)

    def receive(self, *args):
        if self.reply is not None:
            reply, self.reply = self.reply, None
            return reply
        raise EOFError

    def readable(self, timeout):
        return self.hung_up.wait(timeout)


class FakeSock:
    def __init__(self, wire):
        self.wire = wire

    def getpeername(self):
        return ("10.0.0.2", 47236)

    def shutdown(self, how):
        self.wire.hung_up.set()

    def close(self):
        pass


def fake_link(wire):
    """A Link over a scripted wire: what link.connect() gives."""
    return link.Link(FakeSock(wire), wire, "Tab", "a1b2" + "0" * 60, {"version": link.PROTOCOL})


class FakeReceiver:
    def __init__(self):
        self.answered, self.closed, self.broken = None, False, None

    def offer(self):
        return "v=0 offer"

    def answer(self, sdp):
        self.answered = sdp

    def failed(self):
        return self.broken

    def losses(self):
        self.received = getattr(self, "received", 0) + 50
        return self.received, 0, 0, 0

    def close(self):
        self.closed = True


def test_the_feed_offers_and_hangs_up(monkeypatch):
    wire = FakeWire({"type": "answer", "sdp": "v=0 answer"})
    opened = []
    monkeypatch.setattr(link, "connect", lambda targets, expect: opened.append((targets, expect))
                        or fake_link(wire))
    receivers, ready = [], []
    feed = devices.Feed({"type": "microphone"}, lambda: ([("10.0.0.2", 47236)], "a1b2"),
                        lambda: receivers.append(FakeReceiver()) or receivers[-1], lambda: ready.append(1),
                        lambda reason: None)
    feed.start()
    assert spin(lambda: ready)
    use = wire.sent[0]["use"]  # one use: what the tablet's Stop holds until the next
    assert len(use) == 8 and use != devices.Feed({"type": "microphone"}, None, None, None, None).request["use"]
    assert wire.sent == [{"type": "microphone", "use": use, "sdp": "v=0 offer"}] and receivers[0].answered == "v=0 answer"
    assert opened == [([("10.0.0.2", 47236)], "a1b2")]
    feed.stop()
    feed._thread.join(5)
    assert receivers[0].closed and len(receivers) == 1


def test_a_session_that_breaks_is_made_again_and_pings_meanwhile(monkeypatch):
    monkeypatch.setattr(devices, "RETRY", 0.05)
    monkeypatch.setattr(link.link, "KEEPALIVE", 0.1)
    wires = []

    def connect(targets, expect):
        wires.append(FakeWire({"type": "answer", "sdp": "v=0 answer"}))
        return fake_link(wires[-1])
    monkeypatch.setattr(link, "connect", connect)
    receivers = []
    feed = devices.Feed({"type": "microphone"}, lambda: ([("10.0.0.2", 47236)], "a1b2"),
                        lambda: receivers.append(FakeReceiver()) or receivers[-1], lambda: None, lambda reason: None)
    feed.start()
    assert spin(lambda: {"type": "ping"} in (wires[0].sent if wires else []))
    receivers[0].broken = "pipewiresink: no stream"
    assert spin(lambda: len(receivers) == 2)
    feed.stop()
    feed._thread.join(5)
    assert receivers[0].closed and receivers[1].closed


def test_pipewire_going_away_makes_the_source_again(monkeypatch):
    later = []
    monkeypatch.setattr(devices.GLib, "timeout_add_seconds", lambda seconds, call: later.append(call))
    app = FakeApp()
    applied = []
    app.devices = types.SimpleNamespace(apply=lambda: applied.append(1))
    mic = devices.Microphone(app)
    watch = types.SimpleNamespace(force_exit=lambda: None)
    mic.module, mic.watch, mic.state = "536870913", watch, "ready"
    unloaded = []
    monkeypatch.setattr(devices.subprocess, "run", lambda *args, **kwargs: unloaded.append(args))
    ended = types.SimpleNamespace(read_line_finish_utf8=lambda result: (None, 0))
    mic._line(ended, None, watch)
    # Not unloaded by its number: after PipeWire's restart it may be another module's.
    assert mic.state == "off" and mic.module is None and unloaded == []
    later.pop()()
    assert applied == [1]


def test_a_refusal_is_said_and_asked_again_later(monkeypatch):
    monkeypatch.setattr(devices, "REFUSED_RETRY", 0.05)
    tries, problems = [], []

    def connect(targets, expect):
        tries.append(1)
        return fake_link(FakeWire({"type": "refused", "reason": "permission"}))
    monkeypatch.setattr(link, "connect", connect)
    feed = devices.Feed({"type": "camera"}, lambda: ([("10.0.0.2", 47236)], "a1b2"),
                        FakeReceiver, lambda: None, problems.append)
    feed.start()
    assert spin(lambda: len(tries) >= 2)
    feed.stop()
    feed._thread.join(5)
    assert problems[0] == "permission"


def test_by_cable_alone_the_feed_goes_over_the_link(monkeypatch):
    # No address for the tablet (never on the network, the Wi-Fi off): its
    # session with plus-one-link is what reaches it.
    wire = FakeWire({"type": "answer", "sdp": "v=0 answer"})
    monkeypatch.setattr(devices.channels, "connect", lambda app_id, kind: app_id == "a1b2" and fake_link(wire))
    monkeypatch.setattr(link, "connect", lambda targets, expect: (_ for _ in ()).throw(AssertionError("no address")))
    ready, problems = [], []
    feed = devices.Feed({"type": "speakers"}, lambda: ([], "a1b2"), FakeReceiver, lambda: ready.append(1),
                        problems.append)
    feed.start()
    assert spin(lambda: ready or problems)
    feed.stop()
    feed._thread.join(5)
    assert ready and problems == [] and wire.sent[0]["type"] == "speakers"


def test_no_tablet_on_the_network(monkeypatch):
    monkeypatch.setattr(devices, "RETRY", 0.05)
    problems = []
    feed = devices.Feed({"type": "camera"}, lambda: ([], "a1b2"), FakeReceiver, None, problems.append)
    feed.start()
    assert spin(lambda: problems)
    feed.stop()
    feed._thread.join(5)
    assert problems[0] == "away"


def test_a_new_size_waits_until_no_program_uses_the_camera(monkeypatch):
    later = []
    monkeypatch.setattr(devices.GLib, "idle_add", lambda call: later.append(call))
    calls = []
    manager = devices.Devices.__new__(devices.Devices)
    manager.app = types.SimpleNamespace(devices=manager)
    camera = devices.Camera(FakeApp())
    camera.app = manager.app
    camera.disable = lambda: calls.append("disable")
    manager.camera = camera
    manager.apply = lambda: calls.append("apply")
    camera._in_use = True
    manager.restart_camera()
    assert calls == [] and camera.restart_when_idle  # the call goes on as it is
    camera._in_use = False
    camera.end()  # the program let go
    later.pop()()
    assert calls == ["disable", "apply"] and not camera.restart_when_idle


def test_the_voice_chain_by_what_is_there(monkeypatch):
    every = {devices.DEEP_FILTER: "ladspa-x-deep-filter-mono", devices.COMPRESSOR: "ladspa-x-sc4m",
             devices.LIMITER: "ladspa-x-fastlookaheadlimiter"}
    monkeypatch.setattr(devices, "ladspa", every.get)
    chain, noise = devices.voice("neural")
    assert noise == "neural" and "leaky=downstream ! ladspa-x-deep-filter-mono min-processing-threshold" in chain
    assert "ladspa-x-sc4m" in chain and "ladspa-x-fastlookaheadlimiter limit=-1" in chain
    chain, noise = devices.voice("light")
    assert noise == "light" and "deep-filter" not in chain and "sc4m" in chain
    # No DeepFilterNet: the tablet's noise reduction instead.
    monkeypatch.setattr(devices, "ladspa", {devices.COMPRESSOR: "c", devices.LIMITER: "l"}.get)
    assert devices.voice("neural")[1] == "light"
    # No swh-plugins: only a gain, no compressor that bends samples.
    monkeypatch.setattr(devices, "ladspa", lambda suffix: None)
    assert devices.voice("off") == (devices.PLAIN_LEVEL, "off")


def test_the_tablet_is_told_whether_to_take_the_noise_out(monkeypatch):
    requests = []

    class FakeFeed:
        def __init__(self, request, *args, **kwargs):
            requests.append(request)

        def start(self):
            pass

        def stop(self):
            pass
    monkeypatch.setattr(devices, "Feed", FakeFeed)
    app = FakeApp()
    app.settings = types.SimpleNamespace(microphone_noise="light")
    mic = devices.Microphone(app)
    for noise, told in (("light", True), ("neural", False), ("off", False)):
        monkeypatch.setattr(devices, "voice", lambda wanted, noise=noise: ("volume", noise))
        mic.begin()
        mic.end()
    assert [r["noise_reduction"] for r in requests] == [True, False, False]
    assert all(r["type"] == "microphone" for r in requests)


def test_the_voice_chain_parses():
    gi.require_version("Gst", "1.0")
    from gi.repository import Gst
    Gst.init(None)
    if not (devices.ladspa(devices.COMPRESSOR) and devices.ladspa(devices.LIMITER)):
        import pytest
        pytest.skip("no swh-plugins here")
    for noise in devices.NOISE:
        chain, _noise = devices.voice(noise)
        # As Microphone._on_pad has it: caps either side.
        Gst.parse_bin_from_description(f"audioconvert ! audio/x-raw,format=F32LE,rate=48000,channels=1 ! {chain} "
                                       "! audioconvert", True)


def test_switched_on_only_with_a_tablet(monkeypatch):
    calls = []
    app = types.SimpleNamespace(settings=types.SimpleNamespace(camera=True, microphone=False, speakers=False),
                                tablets=types.SimpleNamespace(active=lambda: None, addresses=lambda t: []),
                                paths=types.SimpleNamespace(path=lambda device: None))
    manager = devices.Devices.__new__(devices.Devices)
    manager.app, manager.tablet = app, None
    manager.camera = types.SimpleNamespace(enable=lambda: calls.append("camera on"),
                                           disable=lambda: calls.append("camera off"),
                                           renew=lambda: calls.append("camera renewed"))
    manager.microphone = types.SimpleNamespace(enable=lambda: calls.append("mic on"),
                                               disable=lambda: calls.append("mic off"))
    manager.speakers = types.SimpleNamespace(disable=lambda: None)
    manager.apply()
    assert calls == ["camera off", "mic off"]  # no tablet paired: neither
    one, other = types.SimpleNamespace(fingerprint="aa" * 32), types.SimpleNamespace(fingerprint="bb" * 32)
    app.tablets.active = lambda: one
    calls.clear()
    manager.apply()
    assert calls == ["camera on", "camera renewed", "mic off"]
    calls.clear()
    manager.apply()  # the same tablet: a session in progress goes on
    assert calls == ["camera on", "mic off"]
    app.tablets.active = lambda: other  # another tablet in use: not one more moment from the first
    calls.clear()
    manager.apply()
    assert calls == ["camera on", "camera renewed", "mic off"]


def test_the_speakers_by_cable_alone(monkeypatch):
    # Not on the network (the Wi-Fi off), but plus-one-link has a session
    # with the tablet: the speakers are there; with neither, they go.
    tablet = types.SimpleNamespace(fingerprint="aa" * 32)
    sessions = {}
    app = types.SimpleNamespace(settings=types.SimpleNamespace(camera=False, microphone=False, speakers=True),
                                tablets=types.SimpleNamespace(active=lambda: tablet, addresses=lambda t: []),
                                paths=types.SimpleNamespace(path=lambda device: sessions.get(device)))
    manager = devices.Devices.__new__(devices.Devices)
    manager.app, manager.tablet = app, None
    calls = []
    manager.camera = manager.microphone = types.SimpleNamespace(disable=lambda: None)
    manager.speakers = types.SimpleNamespace(enable=lambda: calls.append("on"), disable=lambda: calls.append("off"),
                                             renew=lambda: None)
    manager.apply()
    assert calls == ["off"]
    sessions[tablet.fingerprint] = "cable"
    manager.apply()
    sessions[tablet.fingerprint] = "reconnecting…"  # its session waits for another path: a moment
    manager.apply()
    assert calls == ["off", "on", "on"]
    del sessions[tablet.fingerprint]
    manager.apply()
    assert calls[-1] == "off"


def test_the_speakers_follow_the_tablets_session(monkeypatch):
    # A session coming or going (the cable plugged in, say) is applied as
    # the network's comings and goings are; not by a second Plus One of a
    # moment (Sign with Plus One).
    from plusone import app
    applied = []
    fake = types.SimpleNamespace(started=True, devices=types.SimpleNamespace(apply=lambda: applied.append(1)),
                                 _emit_properties=lambda: None, listeners=[], busy=lambda: True)
    app.PlusOneApp._path_changed(fake)
    assert applied == [1]
    fake.started = False
    app.PlusOneApp._path_changed(fake)
    assert applied == [1]


def test_a_dropped_session_shows_black_not_the_last_picture(monkeypatch):
    # Black is written whenever the tablet's picture has not come for a moment.
    import time as clock
    camera = devices.Camera(FakeApp())
    pushed = []
    camera.frames = [types.SimpleNamespace(emit=lambda signal, buffer: pushed.append(buffer))]
    camera._black_frame = bytes((16, 128)) * 4
    camera._live_at = clock.monotonic()  # a frame just came: no black over it
    camera._black()
    assert pushed == []
    camera._live_at = clock.monotonic() - 2 * devices.LIVE_GAP  # the session dropped
    camera._black()
    assert len(pushed) == 1 and pushed[0].get_size() == 8
    camera._live_at = clock.monotonic()
    camera.end()  # the program let go: black at the next tick
    camera._black()
    assert len(pushed) == 2


def test_a_program_opening_the_camera_keeps_black_coming():
    # Black's timer and the in-use one are two: a program opening the
    # device (which starts the in-use one) must not stop black.
    camera = devices.Camera(FakeApp())
    camera.frames = [types.SimpleNamespace(emit=lambda signal, buffer: None)]
    camera.opened = [types.SimpleNamespace(path="/dev/video9", count=2, baseline=1)]
    camera._black_frame = bytes((16, 128)) * 4
    try:
        camera._pace(False)
        black = camera._black_timer
        camera._opened(None)  # a program reads: black 30 times a second
        assert camera._black_timer and camera._black_timer != black and camera._timer
        assert GLib.MainContext.default().find_source_by_id(camera._black_timer)
    finally:
        for timer in (camera._black_timer, camera._timer):
            if timer:
                GLib.source_remove(timer)


def test_a_stale_microphone_is_removed(monkeypatch):
    ran = []

    def run(args, **kwargs):
        ran.append(args)
        out = "536870913\tmodule-null-sink\tsink_name=plusone_mic media.class=Audio/Source/Virtual\n7\tmodule-x\t\n"
        return types.SimpleNamespace(stdout=out if args[1] == "list" else "")
    monkeypatch.setattr(devices.subprocess, "run", run)
    devices.unload_stale()
    assert ran[-1] == ["pactl", "unload-module", "536870913"]




def test_who_has_the_webcam_open_by_name(tmp_path):
    import subprocess
    import sys
    path = tmp_path / "video9"
    path.write_bytes(b"")
    with open(path):  # this process's own: not counted
        assert devices.holder_names([str(path)]) == []
        other = subprocess.Popen([sys.executable, "-c", f"import time; f = open({str(path)!r}); time.sleep(30)"])
        try:
            assert spin(lambda: devices.holder_names([str(path)]) != [], timeout=10)
            assert devices.holder_names([str(path)])[0].startswith("python")
        finally:
            other.kill()


def test_the_programs_playing_on_the_speakers():
    objects = [
        {"id": 40, "type": "PipeWire:Interface:Node", "info": {"props": {"node.name": devices.SPEAKERS_NAME}}},
        {"id": 41, "type": "PipeWire:Interface:Node", "info": {"props": {"application.name": "Firefox"}}},
        {"id": 42, "type": "PipeWire:Interface:Node", "info": {"props": {"node.name": "plusone-speakers-feed"}}},
        {"id": 43, "type": "PipeWire:Interface:Node", "info": {"props": {"node.name": "alsa_output.pci"}}},
        {"type": "PipeWire:Interface:Link", "info": {"output-node-id": 41, "input-node-id": 40}},
        {"type": "PipeWire:Interface:Link", "info": {"output-node-id": 41, "input-node-id": 40}},
        {"type": "PipeWire:Interface:Link", "info": {"output-node-id": 40, "input-node-id": 42}},  # its monitor, ours
        {"type": "PipeWire:Interface:Link", "info": {"output-node-id": 41, "input-node-id": 43}},  # another output
    ]
    assert devices.players(objects) == ["Firefox", "Firefox"]


def test_a_program_playing_is_a_link_into_the_speakers():
    speakers = devices.Speakers.__new__(devices.Speakers)
    assert speakers.ours(("Firefox:output_FL", devices.SPEAKERS_NAME + ":playback_FL"))
    assert not speakers.ours((devices.SPEAKERS_NAME + ":monitor_FL", "plusone-speakers-feed:input_FL"))
    microphone = devices.Microphone.__new__(devices.Microphone)
    assert microphone.ours((devices.MIC_NAME + ":capture_MONO", "Meet:input_MONO"))


def test_pw_dump_s_arrays_after_the_first_are_what_changed():
    first = '[{"id": 1, "type": "PipeWire:Interface:Node", "info": {"props": {}}}, {"id": 2, "info": {}}]'
    then = '[{"id": 2, "info": null}, {"id": 3, "type": "PipeWire:Interface:Link", "info": {}}]'
    objects = devices.pw_objects(first + "\n" + then + "\n")
    assert sorted(o["id"] for o in objects) == [1, 3]
    assert devices.pw_objects("") == []


def test_a_paused_stream_is_no_program_playing():
    # A video paused in a tab still open: its stream stays linked, "idle".
    objects = [
        {"id": 40, "type": "PipeWire:Interface:Node", "info": {"props": {"node.name": devices.SPEAKERS_NAME}}},
        {"id": 41, "type": "PipeWire:Interface:Node",
         "info": {"state": "idle", "props": {"application.name": "Firefox"}}},
        {"id": 44, "type": "PipeWire:Interface:Node",
         "info": {"state": "running", "props": {"application.name": "Chrome"}}},
        {"type": "PipeWire:Interface:Link", "info": {"output-node-id": 41, "input-node-id": 40}},
        {"type": "PipeWire:Interface:Link", "info": {"output-node-id": 44, "input-node-id": 40}},
    ]
    assert devices.players(objects) == ["Chrome"]
    objects[3]["info"]["output-node-id"] = 41  # only Firefox, paused
    objects[4]["info"]["output-node-id"] = 41
    assert devices.players(objects) == []


def test_the_tablets_own_bluetooth_audio_is_off_while_it_is_the_speakers_and_back_after(tmp_path, monkeypatch):
    tablet, earbuds = "/org/bluez/hci0/dev_54_DD", "/org/bluez/hci0/dev_88_8E"
    objects = {tablet: {"org.bluez.Device1": {"Name": "Tab", "Connected": True}},
               tablet + "/sep1/fd0": {"org.bluez.MediaTransport1": {}},
               earbuds: {"org.bluez.Device1": {"Name": "Earbuds", "Connected": True}},
               earbuds + "/sep1/fd0": {"org.bluez.MediaTransport1": {}}}
    calls = []
    monkeypatch.setattr(devices.BluetoothAudio, "STATE", str(tmp_path / "bluetooth-audio.json"))
    monkeypatch.setattr(devices, "_bluez_objects", lambda: objects)
    monkeypatch.setattr(devices, "_bluez_call", lambda path, method, uuid: calls.append((path, method, uuid)))
    audio = devices.BluetoothAudio(lambda: "Tab")
    audio._check()
    assert calls == [(tablet, "DisconnectProfile", devices.BluetoothAudio.A2DP_SOURCE)]  # the tablet's only
    del objects[tablet + "/sep1/fd0"]  # its A2DP gone
    audio._check()
    assert len(calls) == 1
    # Plus One gone without a word: the next one connects it again.
    devices.BluetoothAudio.restore()
    assert calls[-1] == (tablet, "ConnectProfile", devices.BluetoothAudio.A2DP_SOURCE)
    assert not (tmp_path / "bluetooth-audio.json").exists()


def test_a_stream_played_again_is_looked_at_again_a_moment_later():
    # pactl tells the change before PipeWire runs the node (still "idle"):
    # looked at at once, and again AGAIN_AFTER_EVENT later.
    looked = []
    pauses = object()
    lines = ["Event 'change' on sink-input #3483"]
    stream = types.SimpleNamespace(read_line_finish_utf8=lambda result: (lines.pop(0) if lines else None, 0),
                                   read_line_async=lambda *args: None)
    device = types.SimpleNamespace(pauses=pauses, links={("Chrome:output_FL", "plusone_speakers:playback_FL")},
                                   _who_records=lambda: looked.append(time.monotonic()), _event=None)
    device._look_again = lambda: devices.AudioDevice._look_again(device)
    devices.AudioDevice._event(device, stream, None, pauses)
    assert len(looked) == 1
    assert spin(lambda: len(looked) == 3)
    assert looked[1] - looked[0] >= devices.AGAIN_AFTER_EVENT / 1000 - 0.05


def test_a_second_plus_one_of_a_moment_turns_no_bluetooth_audio_back(monkeypatch):
    # Sign with Plus One starts a second one, which makes its Devices: the
    # tablet's A2DP, off under the first one's speakers, stays off.
    restored = []
    monkeypatch.setattr(devices.BluetoothAudio, "restore", classmethod(lambda cls: restored.append(cls)))
    devices.Devices(FakeApp())
    assert restored == []


def test_the_tablets_speakers_stay_the_output_across_a_restart(tmp_path, monkeypatch):
    made, default = [], ["plusone_speakers"]
    monkeypatch.setattr(devices.Speakers, "WAS_OUTPUT", str(tmp_path / "speakers-were-the-output"))
    monkeypatch.setattr(devices, "default_sink", lambda: default[0])
    monkeypatch.setattr(devices, "make_default_sink", made.append)
    monkeypatch.setattr(devices.AudioDevice, "enable", lambda self: setattr(self, "module", "42"))
    monkeypatch.setattr(devices.AudioDevice, "disable", lambda self: setattr(self, "module", None))
    monkeypatch.setattr(devices.BluetoothAudio, "hold", lambda self: None)
    monkeypatch.setattr(devices.BluetoothAudio, "release", lambda self: None)
    speakers = devices.Speakers(FakeApp())
    speakers.enable()
    assert made == []  # nothing remembered: the user's choice stands
    speakers.disable()  # Plus One goes (an update), its output the tablet's
    default[0] = "bluez_output.earbuds"  # the PC's sound moved meanwhile
    speakers.enable()
    assert made == ["plusone_speakers"]
    speakers.disable()
    speakers.enable()
    assert made == ["plusone_speakers"]  # not the output when it went: left alone


def test_underruns_are_counted_within_their_window():
    underruns = devices.Underruns(lines=3, window=10.0)
    assert [underruns.note(t) for t in (0.0, 1.0)] == [False, False]
    assert underruns.note(2.0)  # three within ten seconds
    underruns.clear()
    # Spread out, they never come to three in a window.
    assert not any(underruns.note(t) for t in (100.0, 111.0, 122.0, 133.0))


def test_a_noise_reduction_that_cannot_keep_up_gives_way_to_the_tablets(monkeypatch):
    """DeepFilterNet's plugin panics (the process aborts, the webcam with it) once
    it stays late: the microphone goes on with the tablet's noise reduction."""
    requests = []
    watching = []

    class FakeFeed:
        def __init__(self, request, *args, **kwargs):
            requests.append(request)

        def start(self):
            pass

        def stop(self):
            pass
    monkeypatch.setattr(devices, "Feed", FakeFeed)
    monkeypatch.setattr(devices, "watch_stderr", watching.append)
    monkeypatch.setattr(devices, "voice", lambda wanted: ("volume", wanted))
    monkeypatch.setattr(devices.GLib, "idle_add", lambda call: call())
    app = FakeApp()
    app.settings = types.SimpleNamespace(microphone_noise="neural")
    mic = devices.Microphone(app)
    mic.begin()
    assert mic.noise == "neural" and len(watching) == 1
    # A line that is not an underrun counts for nothing; so many that are, do.
    for _ in range(devices.UNDERRUN_LINES * 2):
        watching[0](b"some other line")
    assert mic.noise == "neural"
    for _ in range(devices.UNDERRUN_LINES):
        watching[0](b"2026 | WARN | deep_filter_ladspa | Underrun detected (RTF: 1.2). Processing too slow!")
    assert mic.noise == "light" and mic._light
    assert [r["noise_reduction"] for r in requests] == [False, True]
    # Light stays, and it is not watched again.
    mic.end()
    mic.begin()
    assert mic.noise == "light" and len(watching) == 1


def test_a_stderr_watcher_asked_for_again_is_not_added_again(monkeypatch):
    monkeypatch.setattr(devices, "_stderr_tee", True)  # the process's stderr is not taken over here
    monkeypatch.setattr(devices, "_stderr_watchers", [])
    app = FakeApp()
    app.settings = types.SimpleNamespace(microphone_noise="neural")
    mic = devices.Microphone(app)
    for _ in range(5):  # a session each time a program takes the microphone
        mic._watch_underruns()
    assert devices._stderr_watchers == [mic._stderr_line]


def test_a_key_frame_request_goes_upstream_from_the_chains_sink():
    """What the camera asks the tablet with when the picture is missing: the event
    reaches what is upstream of the chain, as a GstForceKeyUnit with its headers."""
    Gst = devices.Gst
    Gst.init(None)
    pipeline = Gst.Pipeline.new("t")
    source = Gst.ElementFactory.make("appsrc", "s")
    chain = Gst.parse_bin_from_description("identity", True)
    sink = Gst.ElementFactory.make("fakesink", "k")
    for element in (source, chain, sink):
        pipeline.add(element)
    assert source.link(chain) and chain.link(sink)
    seen = []

    def probe(pad, info):
        event = info.get_event()
        if event.type == Gst.EventType.CUSTOM_UPSTREAM:
            seen.append(event.get_structure().get_name())
            seen.append(event.get_structure().get_value("all-headers"))
        return Gst.PadProbeReturn.OK
    source.get_static_pad("src").add_probe(Gst.PadProbeType.EVENT_UPSTREAM, probe)
    pipeline.set_state(Gst.State.PLAYING)  # pads take events only once active
    pipeline.get_state(2 * Gst.SECOND)
    camera = devices.Camera.__new__(devices.Camera)
    camera._chain = chain
    try:
        camera._key_frame()
    finally:
        pipeline.set_state(Gst.State.NULL)
    assert seen == ["GstForceKeyUnit", True]
    camera._chain = None
    camera._key_frame()  # no session: nothing


def test_the_camera_asks_again_while_the_picture_is_missing(monkeypatch):
    now = [100.0]
    monkeypatch.setattr(devices.time, "monotonic", lambda: now[0])
    camera = devices.Camera.__new__(devices.Camera)
    asked, said = [], []
    monkeypatch.setattr(devices, "log", said.append)
    camera._key_frame = lambda: asked.append(now[0])
    camera._chain, camera._chain_at, camera._live_at = object(), 100.0, 0.0
    camera._stalled_at, camera._asked_at, camera._stall_timer, camera._asks = None, 0.0, 1, 0
    # The first second is the session's start: no asking yet.
    now[0] = 100.6
    assert camera._watch_picture() and not asked
    # Past STALL_AFTER: asked at once; then each wait twice the one before (3 s, 6 s), to ASK_MOST: not more often.
    for t in (101.2, 101.7, 102.5, 102.8, 103.3, 104.0, 105.7, 108.0, 111.8, 112.0, 118.0, 124.2):
        now[0] = t
        camera._watch_picture()
    assert asked == [101.2, 105.7, 111.8, 118.0, 124.2]
    assert any("no picture" in line for line in said)
    # A picture comes: said once, no more asking, and the next stall starts again at the short wait.
    camera._live_at = 124.3
    now[0] = 124.5
    camera._watch_picture()
    assert any("picture is back after" in line for line in said) and camera._asks == 0
    now[0] = 130.0
    camera._live_at = 129.9
    camera._watch_picture()
    assert asked == [101.2, 105.7, 111.8, 118.0, 124.2]
    # No session: the timer ends.
    camera._chain = None
    assert camera._watch_picture() is False and camera._stall_timer is None


def test_a_stalled_picture_stays_on_screen_and_then_goes_black(monkeypatch):
    """A session's stall is a frozen picture (as the display's), not a black one; black
    after FREEZE_MAX seconds, and at once when there is no session."""
    now = [100.0]
    monkeypatch.setattr(devices.time, "monotonic", lambda: now[0])
    pushed = []

    class Writer:
        def emit(self, name, buffer):
            pushed.append(bytes(buffer.extract_dup(0, buffer.get_size()))[:2])
    camera = devices.Camera.__new__(devices.Camera)
    camera.frames = [Writer(), Writer()]
    camera._black_frame = bytes((16, 128)) * 8
    picture = devices.Gst.Buffer.new_wrapped(bytes((200, 99)) * 8)
    camera._last, camera._live_at, camera.feed = picture, 100.0, object()
    # Within LIVE_GAP: nothing written (the tablet's picture is coming).
    now[0] = 100.3
    camera._black()
    assert pushed == []
    # Stalled, in a session: the last picture, to both devices.
    now[0] = 103.0
    camera._black()
    assert pushed == [bytes((200, 99))] * 2
    # Past FREEZE_MAX: black, and the picture let go.
    pushed.clear()
    now[0] = 100.0 + devices.FREEZE_MAX + 1
    camera._black()
    assert pushed == [bytes((16, 128))] * 2 and camera._last is None
    # No session: black at once, whatever was kept.
    pushed.clear()
    camera._last, camera.feed = picture, None
    now[0] += 1
    camera._black()
    assert pushed == [bytes((16, 128))] * 2


class FakeControl:
    """The control channel of a channels.ChannelLink: what is sent, the app's replies, then
    silence until the session is shut down."""

    def __init__(self, *replies):
        self.sent, self.replies, self.hung_up = [], [json.dumps(r).encode() for r in replies], threading.Event()
        self.sock = types.SimpleNamespace(settimeout=lambda t: None, shutdown=lambda how: self.hung_up.set())

    def send(self, data):
        self.sent.append(json.loads(data))

    def recv(self, timeout=None):
        if self.replies:
            return self.replies.pop(0)
        return b"" if self.hung_up.wait(timeout) else None

    def close(self):
        pass


class FakeConnection:
    def __init__(self, camera_version):
        self.features = {"camera": camera_version} if camera_version is not None else {}

    def devices(self):
        return [{"id": "other", "features": {"camera": 2}}, {"id": "a1b2" + "0" * 60, "features": self.features}]

    def close(self):
        pass


def channel_link(camera_version, *replies):
    return devices.channels.ChannelLink(FakeConnection(camera_version), "a1b2" + "0" * 60, "camera",
                                        FakeControl(*replies))


def test_the_camera_goes_over_the_link_for_a_tablet_that_has_it(monkeypatch):
    monkeypatch.delenv("PLUSONE_CAMERA", raising=False)
    assert devices.camera_over_link(channel_link(2)) and devices.camera_over_link(channel_link(3))
    assert not devices.camera_over_link(channel_link(1))  # a tablet of before
    assert not devices.camera_over_link(channel_link(None))  # it says nothing of the camera
    assert not devices.camera_over_link(fake_link(FakeWire(None)))  # the link of before: no channels
    broken = channel_link(2)
    broken.connection.devices = lambda: (_ for _ in ()).throw(OSError("gone"))
    assert not devices.camera_over_link(broken)


def test_the_environment_chooses_the_cameras_transport(monkeypatch):
    monkeypatch.setenv("PLUSONE_CAMERA", "webrtc")
    assert not devices.camera_over_link(channel_link(2))
    monkeypatch.setenv("PLUSONE_CAMERA", "link")
    assert devices.camera_over_link(channel_link(1))
    assert not devices.camera_over_link(fake_link(FakeWire(None)))  # no link to go over, whatever it says
    monkeypatch.setattr(devices.channels, "plusone_link", None)  # no plusone_link on this PC
    assert not devices.camera_over_link(channel_link(2))


class FakeLinkReceiver(FakeReceiver):
    def __init__(self):
        super().__init__()
        self.tablet = self.reply = None

    def use_link(self, tablet):
        self.tablet = tablet

    def answer(self, reply):
        self.reply = reply


def test_the_feed_asks_for_the_camera_over_the_link_without_an_offer(monkeypatch):
    monkeypatch.delenv("PLUSONE_CAMERA", raising=False)
    tablet = channel_link(2, {"type": "camera-link", "codec": "h264", "width": 1280, "height": 720, "fps": 30})
    monkeypatch.setattr(devices.channels, "connect", lambda app_id, kind: tablet)
    said, ready, made, webrtc = [], [], [], []
    monkeypatch.setattr(devices, "log", said.append)
    feed = devices.Feed({"type": "camera", "width": 1280}, lambda: ([], "a1b2"),
                        lambda: webrtc.append(FakeReceiver()) or webrtc[-1], lambda: ready.append(1),
                        lambda reason: None, by_link=lambda use: made.append(FakeLinkReceiver()) or made[-1])
    feed.start()
    assert spin(lambda: ready)
    use = tablet.control.sent[0]["use"]
    assert tablet.control.sent == [{"type": "camera", "width": 1280, "use": use, "transport": "link"}]  # no sdp
    assert webrtc == [] and len(made) == 1 and made[0].tablet is tablet
    assert made[0].reply["type"] == "camera-link" and "camera: from the tablet, over the link" in said
    feed.stop()
    feed._thread.join(5)
    assert made[0].closed


def test_the_feed_keeps_webrtc_for_a_tablet_of_before(monkeypatch):
    monkeypatch.delenv("PLUSONE_CAMERA", raising=False)
    tablet = channel_link(1, {"type": "answer", "sdp": "v=0 answer"})
    monkeypatch.setattr(devices.channels, "connect", lambda app_id, kind: tablet)
    ready, made, webrtc = [], [], []
    feed = devices.Feed({"type": "camera"}, lambda: ([], "a1b2"),
                        lambda: webrtc.append(FakeReceiver()) or webrtc[-1], lambda: ready.append(1),
                        lambda reason: None, by_link=lambda use: made.append(1))
    feed.start()
    assert spin(lambda: ready)
    assert tablet.control.sent[0]["sdp"] == "v=0 offer" and "transport" not in tablet.control.sent[0]
    assert made == [] and webrtc[0].answered == "v=0 answer"
    feed.stop()
    feed._thread.join(5)


def test_a_link_that_cannot_be_served_falls_back_to_webrtc(monkeypatch):
    monkeypatch.setenv("PLUSONE_CAMERA", "link")
    tablet = channel_link(2, {"type": "answer", "sdp": "v=0 answer"})
    monkeypatch.setattr(devices.channels, "connect", lambda app_id, kind: tablet)
    said, ready, webrtc = [], [], []
    monkeypatch.setattr(devices, "log", said.append)

    def refused(use):
        raise RuntimeError("no plus-one-link")
    feed = devices.Feed({"type": "camera"}, lambda: ([], "a1b2"),
                        lambda: webrtc.append(FakeReceiver()) or webrtc[-1], lambda: ready.append(1),
                        lambda reason: None, by_link=refused)
    feed.start()
    assert spin(lambda: ready)
    assert tablet.control.sent[0]["sdp"] == "v=0 offer" and any("not over the link" in line for line in said)
    feed.stop()
    feed._thread.join(5)


def test_a_tablet_that_refuses_the_link_as_unavailable_gets_webrtc_from_the_next_session(monkeypatch):
    monkeypatch.delenv("PLUSONE_CAMERA", raising=False)
    monkeypatch.setattr(devices, "RETRY", 0.05)
    tablets, said = [], []
    monkeypatch.setattr(devices, "log", lambda *parts: said.append(" ".join(str(p) for p in parts)))

    def connect(app_id, kind):
        # The tablet says it has the link (version 2), refuses it "unavailable", and answers the offer.
        tablets.append(channel_link(2, {"type": "refused", "reason": "unavailable"}) if len(tablets) == 0
                       else channel_link(2, {"type": "answer", "sdp": "v=0 answer"}))
        return tablets[-1]
    monkeypatch.setattr(devices.channels, "connect", connect)
    ready, made, webrtc, problems = [], [], [], []
    feed = devices.Feed({"type": "camera"}, lambda: ([], "a1b2"),
                        lambda: webrtc.append(FakeReceiver()) or webrtc[-1], lambda: ready.append(1),
                        problems.append, by_link=lambda use: made.append(FakeLinkReceiver()) or made[-1])
    feed.start()
    assert spin(lambda: ready)
    assert len(made) == 1 and problems == ["unavailable"]  # the first went over the link, and was refused
    assert tablets[0].control.sent[0]["transport"] == "link"
    assert "sdp" in tablets[1].control.sent[0] and "transport" not in tablets[1].control.sent[0]  # the next: WebRTC
    assert len(webrtc) == 1 and feed._webrtc_for == "a1b2"
    assert any("over WebRTC from now on" in line for line in said)
    feed.stop()
    feed._thread.join(5)
    # The feed started again: the link is tried anew.
    feed.start()
    assert feed._webrtc_for is None
    feed.stop()
    feed._thread.join(5)


def test_the_webrtc_flag_is_for_the_tablet_that_refused_and_not_for_another(monkeypatch):
    monkeypatch.delenv("PLUSONE_CAMERA", raising=False)
    made = []
    feed = devices.Feed({"type": "camera"}, None, None, None, lambda reason: None,
                        by_link=lambda use: made.append(1) or object())
    tablet = channel_link(2)
    assert feed._by_link(tablet) is not None  # no flag: the link
    feed._webrtc_for = "a1b2"
    assert feed._by_link(tablet) is None  # flagged: WebRTC, by_link not even asked
    assert len(made) == 1
    # The tablet in use changed: the session's start forgets it.
    tablets = []
    monkeypatch.setattr(devices.channels, "connect", lambda app_id, kind: tablets.append(app_id) or None)
    monkeypatch.setattr(link, "connect", lambda targets, expect: (_ for _ in ()).throw(OSError("away")))
    feed.where = lambda: ([("10.0.0.9", 1)], "other-tablet")
    feed._wanted.set()
    feed._session("camera")
    assert feed._webrtc_for is None
    feed._wanted.clear()


def test_a_refusal_that_is_not_unavailable_or_not_over_the_link_sets_no_flag(monkeypatch):
    monkeypatch.delenv("PLUSONE_CAMERA", raising=False)
    monkeypatch.setattr(devices, "RETRY", 0.05)
    monkeypatch.setattr(devices, "REFUSED_RETRY", 0.05)
    tablets = []

    def connect(app_id, kind):
        reason = "permission" if not tablets else "unavailable"
        tablets.append(channel_link(2 if len(tablets) == 0 else 1, {"type": "refused", "reason": reason}))
        return tablets[-1]
    monkeypatch.setattr(devices.channels, "connect", connect)
    feed = devices.Feed({"type": "camera"}, lambda: ([], "a1b2"), FakeReceiver, lambda: None, lambda reason: None,
                        by_link=lambda use: FakeLinkReceiver())
    feed.start()
    assert spin(lambda: len(tablets) >= 3)
    feed.stop()
    feed._thread.join(5)
    # "permission" over the link, and "unavailable" over WebRTC (the tablet of before): neither flags.
    assert feed._webrtc_for is None


def test_the_link_session_is_held_like_webrtcs_and_logs_its_counters(monkeypatch):
    # packets = pieces received, lost = frames given up, nacks 0, key frames asked.
    monkeypatch.setenv("PLUSONE_CAMERA", "link")
    tablet = channel_link(2, {"type": "camera-link"})
    monkeypatch.setattr(devices.channels, "connect", lambda app_id, kind: tablet)
    said = []
    monkeypatch.setattr(devices, "log", lambda *parts: said.append(" ".join(str(p) for p in parts)))
    receiver = FakeLinkReceiver()
    receiver.losses = lambda: (120, 2, 0, 3)
    feed = devices.Feed({"type": "camera"}, lambda: ([], "a1b2"), FakeReceiver, lambda: None, lambda reason: None,
                        by_link=lambda use: receiver)
    feed.start()
    assert spin(lambda: "camera: 120 packets, lost 2, asked again for 0, asked for 3 key frames" in said)
    receiver.broken = "the media channel ended"  # a session that ends is made again
    assert spin(lambda: any("the media channel ended" in str(line) for line in said))
    feed.stop()
    feed._thread.join(5)


def test_the_camera_asks_for_the_key_frame_through_the_link_session():
    camera = devices.Camera.__new__(devices.Camera)
    asked = []
    camera._chain = object()  # no GStreamer chain to push an event up
    camera._link_session = types.SimpleNamespace(request_key_frame=lambda: asked.append(1))
    camera._key_frame()
    assert asked == [1]


def test_the_cameras_decode_chain_is_the_one_for_both_transports(monkeypatch):
    monkeypatch.setattr(devices, "gpu_decoding", lambda: False)
    camera = devices.Camera.__new__(devices.Camera)
    camera.decoder, camera.out = "avdec_h264", "video/x-raw,format=YUY2"
    assert camera._decode_tail() == ("h264parse ! avdec_h264 output-corrupt=false ! videoconvert "
                                     "! videoscale add-borders=true ! videorate drop-only=true "
                                     "! video/x-raw,format=YUY2 ! appsink name=decoded emit-signals=true "
                                     "sync=false max-buffers=2 drop=true")
    camera.decoder = "vah264dec"
    assert "h264parse ! vah264dec ! videoconvert" in camera._decode_tail()


def test_the_camera_serves_the_media_channel_once_and_stops_with_the_camera(monkeypatch):
    started = []

    class Media:
        def __init__(self):
            started.append(self)
            self.closed = False

        dead = False

        def start(self):
            pass

        def alive(self):
            return not self.dead

        def register(self, use, session):
            pass

        def forget(self, use, session):
            pass

        def close(self):
            self.closed = True
    monkeypatch.setattr(devices.camlink, "Media", Media)
    camera = devices.Camera(FakeApp())
    camera.decoder, camera.out, camera.feed = "avdec_h264", "video/x-raw,format=YUY2", object()
    first = camera._by_link("ab12cd34")
    second = camera._by_link("00000001")  # the session made again: the same service
    assert len(started) == 1 and camera._link_session is second
    # plus-one-link restarted: its serving thread is gone, the media is closed and made again.
    started[0].dead = True
    third = camera._by_link("00000003")
    assert len(started) == 2 and started[0].closed and camera._media is started[1]
    assert third.media is started[1]
    first.close()
    second.close()
    third.close()
    camera.feed = None
    with pytest.raises(RuntimeError):
        camera._by_link("00000002")  # stopped meanwhile: nothing served again
    camera.disable()
    assert started[1].closed and camera._media is None


def test_the_decode_chain_is_the_gpus_where_there_is_one(monkeypatch):
    monkeypatch.setattr(devices, "gpu_decoding", lambda: True)
    camera = devices.Camera.__new__(devices.Camera)
    camera.decoder, camera.out = "avdec_h264", "video/x-raw,format=YUY2"
    tail = camera._decode_tail()
    assert tail.startswith("h264parse ! vah264dec ! vapostproc add-borders=true ! videorate drop-only=true ! video/x-raw")
    assert "avdec" not in tail and "videoconvert" not in tail
    assert "vapostproc name=rotate add-borders=true" in camera._decode_tail(rotate=True)


def test_gpu_decoding_is_off_when_asked_and_when_the_elements_are_not_there(monkeypatch):
    devices.gpu_decoding.cache_clear()
    try:
        monkeypatch.setenv("PLUSONE_DECODER", "software")
        assert devices.gpu_decoding() is False
        devices.gpu_decoding.cache_clear()
        monkeypatch.delenv("PLUSONE_DECODER")
        monkeypatch.setattr(devices.Gst.ElementFactory, "find", lambda name: None)
        assert devices.gpu_decoding() is False
    finally:
        devices.gpu_decoding.cache_clear()


def present(monkeypatch, *names, gpu=False):
    """Only these GStreamer elements are there, and the GPU decoding is (or not)."""
    monkeypatch.setattr(devices, "Gst", types.SimpleNamespace(
        init=lambda argv: None, ElementFactory=types.SimpleNamespace(find=lambda name: name in names or None)))
    monkeypatch.setattr(devices, "gpu_decoding", lambda: gpu)


def test_the_decode_chain_by_codec_and_decoder(monkeypatch):
    camera = devices.Camera.__new__(devices.Camera)
    camera.decoder, camera.out = "avdec_h264", "video/x-raw,format=YUY2"
    end = ("! videorate drop-only=true ! video/x-raw,format=YUY2 ! appsink name=decoded emit-signals=true "
           "sync=false max-buffers=2 drop=true")
    present(monkeypatch, "vah265dec", gpu=True)
    assert camera._decode_tail(rotate=True) == f"h264parse ! vah264dec ! vapostproc name=rotate add-borders=true {end}"
    assert camera._decode_tail(codec="h264") == f"h264parse ! vah264dec ! vapostproc add-borders=true {end}"
    assert camera._decode_tail(rotate=True, codec="hevc") == \
        f"h265parse ! vah265dec ! vapostproc name=rotate add-borders=true {end}"
    # The GPU decodes H.264 only: H.265 goes in software if it can.
    present(monkeypatch, "avdec_h265", gpu=True)
    assert camera._decode_tail(rotate=True, codec="hevc") == (
        f"h265parse ! avdec_h265 output-corrupt=false ! videoflip name=rotate method=none ! videoconvert "
        f"! videoscale add-borders=true {end}")
    present(monkeypatch, "avdec_h265", gpu=False)
    assert camera._decode_tail(codec="hevc") == (
        f"h265parse ! avdec_h265 output-corrupt=false ! videoconvert ! videoscale add-borders=true {end}")
    assert camera._decode_tail(rotate=True) == (
        f"h264parse ! avdec_h264 output-corrupt=false ! videoflip name=rotate method=none ! videoconvert "
        f"! videoscale add-borders=true {end}")
    camera.decoder = "openh264dec"
    assert camera._decode_tail().startswith("h264parse ! openh264dec ! videoconvert")


def test_the_pc_offers_the_codecs_it_can_decode(monkeypatch):
    monkeypatch.delenv("PLUSONE_CODEC", raising=False)
    present(monkeypatch, "vah265dec", gpu=True)
    assert devices.camera_codecs() == ["hevc", "h264"]
    present(monkeypatch, "vah265dec", gpu=False)  # no VA-API H.264 here: not the GPU's H.265 either
    assert devices.camera_codecs() == ["h264"]
    present(monkeypatch, "avdec_h265", gpu=False)
    assert devices.camera_codecs() == ["hevc", "h264"]
    present(monkeypatch, "avdec_h265", gpu=True)
    assert devices.camera_codecs() == ["hevc", "h264"]
    present(monkeypatch, "avdec_h264")
    assert devices.camera_codecs() == ["h264"]
    present(monkeypatch)
    assert devices.camera_codecs() == ["h264"]  # H.264 always
    present(monkeypatch, "vah265dec", "avdec_h265", gpu=True)
    monkeypatch.setenv("PLUSONE_CODEC", "h264")
    assert devices.camera_codecs() == ["h264"]
    monkeypatch.setenv("PLUSONE_CODEC", " H264 ")
    assert devices.camera_codecs() == ["h264"]
    monkeypatch.setenv("PLUSONE_CODEC", "hevc")
    assert devices.camera_codecs() == ["hevc", "h264"]


def test_the_request_over_the_link_carries_the_codecs_offered(monkeypatch):
    monkeypatch.delenv("PLUSONE_CAMERA", raising=False)
    tablet = channel_link(2, {"type": "camera-link", "codec": "hevc"})
    monkeypatch.setattr(devices.channels, "connect", lambda app_id, kind: tablet)
    ready = []
    receiver = FakeLinkReceiver()
    receiver.offered = ["hevc", "h264"]
    feed = devices.Feed({"type": "camera"}, lambda: ([], "a1b2"), FakeReceiver, lambda: ready.append(1),
                        lambda reason: None, by_link=lambda use: receiver)
    feed.start()
    assert spin(lambda: ready)
    sent = tablet.control.sent[0]
    assert sent["codecs"] == ["hevc", "h264"] and sent["transport"] == "link" and "sdp" not in sent
    assert receiver.reply["codec"] == "hevc"
    feed.stop()
    feed._thread.join(5)


def test_a_session_whose_answer_names_a_codec_not_offered_fails_and_is_made_again(monkeypatch):
    monkeypatch.setattr(devices, "RETRY", 0.05)
    monkeypatch.setenv("PLUSONE_CAMERA", "link")
    tries = []

    def connect(app_id, kind):
        tries.append(1)
        return channel_link(2, {"type": "camera-link", "codec": "vp8"})
    monkeypatch.setattr(devices.channels, "connect", connect)
    problems, receivers = [], []

    def by_link(use):
        receivers.append(camlink.LinkReceiver(None, use, "fakesink", lambda chain: None, offered=["hevc", "h264"]))
        return receivers[-1]
    feed = devices.Feed({"type": "camera"}, lambda: ([], "a1b2"), FakeReceiver, lambda: None, problems.append,
                        by_link=by_link)
    feed.start()
    assert spin(lambda: len(tries) >= 2)
    assert problems and problems[0] == "away"  # as any session that could not be made
    feed.stop()
    feed._thread.join(5)
    assert len(receivers) >= 2 and all(r.pipeline is None for r in receivers)


# -- the devices exist only while the tablet answers (presence.py, docs/PRESENCE.md) ---------------

class FakePresence:
    def __init__(self, present=False):
        self.present = present
        self.calls = []

    def want(self, wanted):
        self.calls.append(("want", wanted))

    def retarget(self):
        self.calls.append(("retarget",))

    def stop(self):
        self.calls.append(("stop",))


class FakeWriter:
    """Gst.parse_launch's pipeline, as the camera uses it."""

    def __init__(self, description):
        self.description = description
        self.state = None
        self.frames = types.SimpleNamespace(emit=lambda signal, buffer: None)
        self.bus = types.SimpleNamespace(add_signal_watch=lambda: None, remove_signal_watch=lambda: None,
                                         connect=lambda *args: None)

    def get_bus(self):
        return self.bus

    def set_state(self, state):
        self.state = state
        return devices.Gst.StateChangeReturn.SUCCESS

    def get_state(self, timeout):
        return None

    def get_by_name(self, name):
        return self.frames


class FakeOpened:
    def __init__(self, path, on_change):
        self.path, self.on_change = path, on_change
        self.count = self.baseline = 0
        self.closed = False

    def started(self):
        self.baseline = self.count

    def drain(self):
        pass

    def close(self):
        self.closed = True


class FakeLoopback:
    """loopback.Loopback, its control node in a fake module."""

    control = "/dev/v4l2loopback"

    def __init__(self, usable=True, first=7):
        self._usable, self.next = usable, first
        self.calls, self.busy = [], set()
        self.old = False  # a module older than 0.15: the control answers ENOTTY
        self.fail_add = 0  # the next adds fail, as a transient error

    def usable(self):
        return self._usable

    def add(self, label, exclusive_caps=True):
        self.calls.append(("add", label))
        if self.old:
            raise devices.loopback.Unsupported(25, "old")
        if self.fail_add:
            self.fail_add -= 1
            raise OSError(5, "transient")
        number, self.next = self.next, self.next + 1
        return number

    def remove(self, number):
        self.calls.append(("remove", number))
        if self.old:
            raise devices.loopback.Unsupported(25, "old")
        if number in self.busy:
            raise OSError(16, "busy")


@pytest.fixture
def camera_world(monkeypatch):
    """A camera whose GStreamer, v4l2 devices and control node are fakes."""
    world = types.SimpleNamespace(existing=[], writers=[], opened=[], logged=[])
    monkeypatch.setattr(devices, "webrtc", lambda: object())
    monkeypatch.setattr(devices, "h264_decoder", lambda: "avdec_h264")
    monkeypatch.setattr(devices, "camera_devices", lambda: list(world.existing))
    monkeypatch.setattr(devices, "holders", lambda path: 0)
    monkeypatch.setattr(devices, "holder_names", lambda paths: ["Chrome"])
    monkeypatch.setattr(devices.loopback, "wait_for_node", lambda path, timeout=1.5: True)
    monkeypatch.setattr(devices, "_said", set())
    monkeypatch.setattr(devices, "log", lambda *parts: world.logged.append(" ".join(str(p) for p in parts)))

    def launch(description):
        world.writers.append(FakeWriter(description))
        return world.writers[-1]
    monkeypatch.setattr(devices.Gst, "parse_launch", launch)

    def opened(path, on_change):
        world.opened.append(FakeOpened(path, on_change))
        return world.opened[-1]
    monkeypatch.setattr(devices, "Opened", opened)
    app = FakeApp()
    app.settings = types.SimpleNamespace(camera_quality="720p", camera_facing="front")
    camera = devices.Camera(app)
    camera.loopback = FakeLoopback()
    camera.presence = FakePresence()
    world.camera, world.control, world.presence = camera, camera.loopback, camera.presence
    yield world
    camera.disable()


def test_the_camera_makes_its_device_only_once_the_tablet_answers(camera_world):
    camera, control = camera_world.camera, camera_world.control
    camera.enable()
    assert camera.state == "waiting" and control.calls == [] and camera.writers == []  # on, and nothing made
    camera_world.presence.present = True
    camera.presence_changed(True)
    assert control.calls == [("add", devices.CAMERA_LABEL)]  # one device, with the label programs list
    assert len(camera.writers) == 1 and "device=/dev/video7" in camera_world.writers[0].description
    assert camera.state == "ready" and camera.paths == ["/dev/video7"]
    camera.enable()  # asked again with every change of the app: nothing more is made
    assert control.calls == [("add", devices.CAMERA_LABEL)]


def test_the_camera_goes_with_the_tablet_when_no_program_reads_it(camera_world):
    camera, control = camera_world.camera, camera_world.control
    camera_world.presence.present = True
    camera.enable()
    assert camera.state == "ready"
    camera_world.presence.present = False
    camera.presence_changed(False)
    assert control.calls[-1] == ("remove", 7) and camera.writers == [] and camera.state == "waiting"
    assert camera_world.writers[0].state == devices.Gst.State.NULL  # closed before it is removed
    camera_world.presence.present = True
    camera.presence_changed(True)  # back: a device again
    assert control.calls[-1] == ("add", devices.CAMERA_LABEL) and camera.state == "ready"


def test_the_device_stays_while_a_program_reads_it_and_goes_when_it_lets_go(camera_world):
    camera, control = camera_world.camera, camera_world.control
    camera_world.presence.present = True
    camera.enable()
    reader = camera_world.opened[0]
    reader.count = reader.baseline + 1  # a program opened it
    camera_world.presence.present = False
    camera.presence_changed(False)
    assert ("remove", 7) not in control.calls and len(camera.writers) == 1  # still fed: frozen, then black
    assert camera._down_pending
    reader.count = reader.baseline  # it let go
    camera._opened(0)
    assert spin(lambda: camera.writers == [])
    assert control.calls[-1] == ("remove", 7) and camera.state == "waiting"


def test_the_tablet_back_while_the_device_stayed_keeps_it(camera_world):
    camera, control = camera_world.camera, camera_world.control
    camera_world.presence.present = True
    camera.enable()
    reader = camera_world.opened[0]
    reader.count = reader.baseline + 1
    camera_world.presence.present = False
    camera.presence_changed(False)
    camera_world.presence.present = True
    camera.presence_changed(True)
    assert not camera._down_pending
    reader.count = reader.baseline
    camera._opened(0)
    spin(lambda: False, timeout=0.05)
    assert control.calls == [("add", devices.CAMERA_LABEL)] and len(camera.writers) == 1


def test_switching_it_off_removes_the_device(camera_world):
    camera, control = camera_world.camera, camera_world.control
    camera_world.presence.present = True
    camera.enable()
    camera.disable()
    assert control.calls[-1] == ("remove", 7) and camera.state == "off" and camera.paths == []
    camera.presence_changed(True)  # off: a late word of the tablet's makes nothing
    assert control.calls.count(("add", devices.CAMERA_LABEL)) == 1


def test_a_device_a_program_still_has_open_when_switched_off_goes_when_it_lets_go(camera_world):
    camera, control = camera_world.camera, camera_world.control
    camera_world.presence.present = True
    camera.enable()
    control.busy.add(7)
    camera.disable()  # nothing writes to it any more, and a program has it open
    assert "/dev/video7" in camera._orphans
    watch = camera_world.opened[-1]
    control.busy.clear()
    watch.on_change(0)  # its last reader closed
    assert spin(lambda: control.calls[-1] == ("remove", 7) and not camera._orphans)
    assert watch.closed


def test_a_device_left_by_a_crashed_run_is_removed_and_one_made(camera_world):
    camera, control = camera_world.camera, camera_world.control
    camera_world.existing = ["/dev/video4"]
    camera_world.presence.present = True
    camera.enable()
    assert control.calls == [("remove", 4), ("add", devices.CAMERA_LABEL)]  # one device, not two


def test_a_left_device_a_program_has_open_is_written_to_not_doubled(camera_world):
    camera, control = camera_world.camera, camera_world.control
    camera_world.existing = ["/dev/video4", "/dev/video5"]
    control.busy.update({4, 5})
    camera_world.presence.present = True
    camera.enable()
    assert ("add", devices.CAMERA_LABEL) not in control.calls and camera.paths == ["/dev/video4"]
    assert "/dev/video5" in camera._orphans  # the other goes when its readers do


def test_without_the_control_node_the_devices_of_the_modules_options_are_written_to(camera_world, monkeypatch):
    camera, control = camera_world.camera, camera_world.control
    control._usable = False
    monkeypatch.setattr(devices.os.path, "exists", lambda path: True)
    camera_world.existing = ["/dev/video4", "/dev/video5"]
    camera.enable()
    assert camera.state == "waiting" and camera.writers == []  # (only while the tablet answers)
    camera_world.presence.present = True
    camera.presence_changed(True)
    assert len(camera.writers) == 2 and control.calls == []  # both fed, none made
    camera_world.presence.present = False
    camera.presence_changed(False)
    assert camera.writers == [] and control.calls == []  # their writers close; the devices are the module's
    said = [line for line in camera_world.logged if "control is not available" in line]
    camera.enable()
    camera.enable()
    assert len(said) == 1 and len([line for line in camera_world.logged if "control is not available" in line]) == 1
    assert "udev rule is missing" in said[0] and "sudo" not in said[0] and "modprobe" not in said[0]


def test_no_control_and_no_device_says_what_is_missing(camera_world, monkeypatch):
    camera, control = camera_world.camera, camera_world.control
    control._usable = False
    monkeypatch.setattr(devices.os.path, "isdir", lambda path: True)
    camera.enable()
    assert camera.state == "reload"  # the module is loaded with other settings
    monkeypatch.setattr(devices.os.path, "isdir", lambda path: False)
    camera.enable()
    assert camera.state == "setup"


def test_an_old_module_with_no_device_says_so_without_a_command_and_does_not_retry(camera_world, monkeypatch):
    camera, control = camera_world.camera, camera_world.control
    later = []
    monkeypatch.setattr(devices.GLib, "timeout_add_seconds", lambda seconds, call: later.append(call) or 1)
    control.old = True
    camera_world.presence.present = True
    camera.enable()
    camera.enable()
    assert camera.state == "setup" and camera.module_old and camera.writers == [] and camera.paths == []
    said = [line for line in camera_world.logged if "older than 0.15" in line]
    assert said == ["camera: this v4l2loopback is older than 0.15: no webcam device can be made"]  # once
    assert later == [] and camera._retry_timer is None  # it stays so: nothing to try again
    from plusone import gui
    text = gui.device_status("camera", camera.state, camera.users, camera.module_old)
    assert "0.15" in text and "sudo" not in text and "modprobe" not in text
    assert gui.device_status("camera", "setup") != text  # (the other setup state keeps its own words)
    assert "The webcam needs v4l2loopback 0.15 or newer" in i18n_keys()
    camera.disable()
    assert not camera.module_old


def i18n_keys():
    from plusone import i18n
    return i18n._IT


def test_an_old_module_with_its_static_device_writes_to_that_one_only(camera_world):
    camera, control = camera_world.camera, camera_world.control
    control.old = True
    camera_world.existing = ["/dev/video4", "/dev/video5"]  # (never two: only one is written to)
    camera_world.presence.present = True
    camera.enable()
    assert camera.state == "ready" and camera.paths == ["/dev/video4"] and len(camera.writers) == 1
    assert not camera._dynamic and not camera.module_old
    camera.disable()
    # The module's own devices are not Plus One's to remove: only the first attempt, through the control, was made.
    assert control.calls == [("remove", 4)]


def test_a_device_that_could_not_be_made_is_tried_again_while_the_tablet_answers(camera_world, monkeypatch):
    camera, control = camera_world.camera, camera_world.control
    later = []
    monkeypatch.setattr(devices.GLib, "timeout_add_seconds", lambda seconds, call: later.append((seconds, call)) or 99)
    removed = []
    monkeypatch.setattr(devices.GLib, "source_remove", removed.append)
    control.fail_add = 2
    camera_world.presence.present = True
    camera.enable()
    assert camera.state == "setup" and not camera.module_old and camera.writers == []
    assert [seconds for seconds, _ in later] == [devices.UP_RETRY] == [5]
    later.pop()[1]()  # the timer: fails again
    assert camera.state == "setup" and len(later) == 1
    later.pop()[1]()  # and then it is made
    assert camera.state == "ready" and camera.paths == ["/dev/video7"] and later == []
    assert camera._tries == 0 and camera._retry_timer is None


def test_the_retry_is_bounded_and_ends_with_the_tablet_or_the_switch(camera_world, monkeypatch):
    camera, control = camera_world.camera, camera_world.control
    later = []
    monkeypatch.setattr(devices.GLib, "timeout_add_seconds", lambda seconds, call: later.append(call) or 99)
    removed = []
    monkeypatch.setattr(devices.GLib, "source_remove", removed.append)
    control.fail_add = 1000
    camera_world.presence.present = True
    camera.enable()
    for _ in range(devices.UP_TRIES + 3):
        if later:
            later.pop()()
    assert control.calls.count(("add", devices.CAMERA_LABEL)) == 1 + devices.UP_TRIES  # the first, and five more
    assert later == [] and camera.state == "setup"
    # The tablet answers anew: a fresh set of tries.
    camera.presence_changed(True)
    assert len(later) == 1
    # Switched off while one is waiting: cancelled.
    camera.disable()
    assert removed == [99] and camera._retry_timer is None and camera._tries == 0
    later.clear()
    # The tablet gone while one is waiting: the retry does nothing, and nothing is scheduled by it.
    camera_world.presence.present = True
    camera.enable()
    assert camera._retry_timer == 99
    camera_world.presence.present = False
    timer = later.pop()
    adds = control.calls.count(("add", devices.CAMERA_LABEL))
    timer()
    assert control.calls.count(("add", devices.CAMERA_LABEL)) == adds and later == []


def test_the_retry_decision():
    camera = devices.Camera.__new__(devices.Camera)
    camera._on, camera.writers, camera._tries = True, [], 0
    camera.presence = types.SimpleNamespace(present=True)
    assert camera._may_retry()
    camera._tries = devices.UP_TRIES
    assert not camera._may_retry()
    camera._tries = 0
    camera.presence.present = False
    assert not camera._may_retry()
    camera.presence.present, camera._on = True, False
    assert not camera._may_retry()
    camera._on, camera.writers = True, [object()]
    assert not camera._may_retry()


def test_the_key_frame_reads_the_session_once():
    camera = devices.Camera.__new__(devices.Camera)
    asked = []

    class Racy:
        """_link_session, set to None by another thread between two reads."""
        reads = 0

        @property
        def value(self):
            Racy.reads += 1
            return types.SimpleNamespace(request_key_frame=lambda: asked.append(1)) if Racy.reads == 1 else None
    racy = Racy()
    devices.Camera._link_session = property(lambda self: racy.value)
    try:
        camera._chain = None
        camera._key_frame()  # a second read would give None, and then fall through to the chain
    finally:
        del devices.Camera._link_session
        devices.Camera._link_session = None
    assert asked == [1] and Racy.reads == 1


def test_no_text_tells_the_user_to_run_a_command():
    from plusone import gui, i18n
    for kind in ("camera", "microphone", "speakers"):
        for state in ("setup", "reload", "waiting", "away", "ready"):
            assert "sudo" not in gui.device_status(kind, state) and "modprobe" not in gui.device_status(kind, state)
    assert not any("sudo" in key or "modprobe" in key for key in i18n._IT)
    assert gui.device_status("camera", "waiting") and gui.device_status("microphone", "waiting")
    assert gui.device_status("speakers", "waiting")


class Node(devices.AudioDevice):
    """An audio device with PipeWire's tools faked."""
    NAME, CLASS, DESCRIPTION = "plusone_test", "Audio/Source/Virtual", "Test"
    NEEDS = "cryptography"

    def ours(self, link):
        return link[0].startswith("plusone_test:")

    def users_of(self, objects):
        return []

    def begin(self):
        pass

    def end(self):
        pass


@pytest.fixture
def audio_world(monkeypatch):
    world = types.SimpleNamespace(ran=[], watched=0)
    monkeypatch.setattr(devices.importlib.util, "find_spec", lambda name: object())
    monkeypatch.setattr(devices.shutil, "which", lambda tool: "/usr/bin/" + tool)
    monkeypatch.setattr(devices, "unload_stale", lambda name: None)

    def run(args, **kwargs):
        world.ran.append(args[1:3])
        return types.SimpleNamespace(stdout="42\n")
    monkeypatch.setattr(devices.subprocess, "run", run)

    def watch_links(self):
        world.watched += 1
        self.watch = types.SimpleNamespace(force_exit=lambda: None)
    monkeypatch.setattr(devices.AudioDevice, "_watch_links", watch_links)
    node = Node(FakeApp(), "microphone")
    node.presence = FakePresence()
    world.node = node
    return world


def test_the_node_is_made_only_once_the_tablet_answers(audio_world):
    node = audio_world.node
    node.enable()
    assert node.state == "waiting" and node.module is None and audio_world.ran == []  # on, and no node
    node.presence.present = True
    node.presence_changed(True)
    assert audio_world.ran == [["load-module", "module-null-sink"]] and node.module == "42"
    assert node.state == "ready"
    node.enable()
    assert len(audio_world.ran) == 1  # (not made twice)


def test_the_node_is_unloaded_when_the_tablet_stops_answering(audio_world):
    node = audio_world.node
    node.presence.present = True
    node.enable()
    node.presence.present = False
    node.presence_changed(False)
    assert audio_world.ran[-1] == ["unload-module", "42"] and node.module is None and node.state == "waiting"
    assert node._on  # the switch is still on: it comes back with the tablet
    node.presence.present = True
    node.presence_changed(True)
    assert node.module == "42" and node.state == "ready"


def test_the_node_stays_while_a_program_is_linked_to_it(audio_world):
    node = audio_world.node
    node.presence.present = True
    node.enable()
    devices.counted(node.links, "+", ("plusone_test:capture_MONO", "app:input_MONO"))
    node.presence.present = False
    node.presence_changed(False)
    assert node.module == "42" and node._leave_pending  # nothing unloaded under the program
    # The program lets go: pw-link says so, and the node goes.
    node._parser = devices.LinkParser()
    stream = types.SimpleNamespace(read_line_finish_utf8=lambda result: ("-   plusone_test:capture_MONO -> app:input_MONO", 0),
                                   read_line_async=lambda *args: None)
    node._line(stream, None, node.watch)
    assert audio_world.ran[-1] == ["unload-module", "42"] and node.module is None and node.state == "waiting"


def test_the_links_reader_goes_on_when_the_node_stays_after_the_last_link(audio_world):
    node = audio_world.node
    node.presence.present = True
    node.enable()
    devices.counted(node.links, "+", ("plusone_test:capture_MONO", "app:input_MONO"))
    node._leave_pending = True  # (the tablet answers again, and nothing has told the device yet)
    node._parser = devices.LinkParser()
    armed = []
    stream = types.SimpleNamespace(read_line_finish_utf8=lambda result: ("-   plusone_test:capture_MONO -> app:input_MONO", 0),
                                   read_line_async=lambda *args: armed.append(args))
    node._line(stream, None, node.watch)
    assert node.module == "42" and armed  # not unloaded, and the next line is waited for
    # And when the node does go, the reader ends with it.
    node.presence.present = False
    devices.counted(node.links, "+", ("plusone_test:capture_MONO", "app:input_MONO"))
    node._leave_pending = True
    armed.clear()
    node._line(stream, None, node.watch)
    assert node.module is None and armed == []


def test_the_node_stays_when_the_tablet_is_back_before_the_program_lets_go(audio_world):
    node = audio_world.node
    node.presence.present = True
    node.enable()
    devices.counted(node.links, "+", ("plusone_test:capture_MONO", "app:input_MONO"))
    node.presence.present = False
    node.presence_changed(False)
    node.presence.present = True
    node.presence_changed(True)
    assert not node._leave_pending and node.module == "42"
    assert [call for call in audio_world.ran if call[0] == "unload-module"] == []


def test_the_speakers_are_the_output_again_when_the_tablet_comes_back(audio_world, tmp_path, monkeypatch):
    monkeypatch.setattr(devices.Speakers, "WAS_OUTPUT", str(tmp_path / "speakers-were-the-output"))
    default, made = ["plusone_speakers"], []
    monkeypatch.setattr(devices, "default_sink", lambda: default[0])
    monkeypatch.setattr(devices, "make_default_sink", made.append)
    monkeypatch.setattr(devices.BluetoothAudio, "hold", lambda self: None)
    monkeypatch.setattr(devices.BluetoothAudio, "release", lambda self: None)
    speakers = devices.Speakers(FakeApp())
    speakers.presence = FakePresence(True)
    speakers.enable()
    assert speakers.module == "42"
    speakers.presence.present = False
    speakers.presence_changed(False)  # gone with the tablet: the PC's sound is its own again
    assert speakers.module is None and speakers.state == "waiting"
    default[0] = "alsa_output.pci"
    speakers.presence.present = True
    speakers.presence_changed(True)
    assert speakers.module == "42" and made == ["plusone_speakers"]  # and the tablet's again


def test_devices_probe_the_tablet_while_any_of_them_is_on():
    one = types.SimpleNamespace(fingerprint="aa" * 32)
    app = types.SimpleNamespace(settings=types.SimpleNamespace(camera=False, microphone=False, speakers=False),
                                tablets=types.SimpleNamespace(active=lambda: one, addresses=lambda t: [("10.0.0.2", 1)]),
                                paths=types.SimpleNamespace(path=lambda device: None))
    manager = devices.Devices.__new__(devices.Devices)
    manager.app, manager.tablet = app, None
    manager.presence = FakePresence()
    gone = types.SimpleNamespace(enable=lambda: None, disable=lambda: None, renew=lambda: None)
    manager.camera = manager.microphone = manager.speakers = gone
    manager.apply()
    assert manager.presence.calls == [("retarget",), ("want", False)]  # nothing on: nothing asked
    manager.presence.calls.clear()
    app.settings.microphone = True
    manager.apply()
    assert manager.presence.calls == [("want", True)]
    manager.presence.calls.clear()
    app.tablets.active = lambda: types.SimpleNamespace(fingerprint="bb" * 32)  # another tablet in use
    manager.apply()
    assert manager.presence.calls == [("retarget",), ("want", True)]
    app.settings.microphone = False
    manager.apply()
    assert manager.presence.calls[-1] == ("want", False)
    manager.shutdown()
    assert manager.presence.calls[-1] == ("stop",)


def test_the_tablets_word_reaches_the_three_devices():
    told = []
    manager = devices.Devices.__new__(devices.Devices)
    for name in ("camera", "microphone", "speakers"):
        setattr(manager, name, types.SimpleNamespace(presence_changed=lambda present, name=name: told.append((name, present))))
    manager._presence_changed(True)
    assert told == [("camera", True), ("microphone", True), ("speakers", True)]


def test_a_resume_or_a_sighting_asks_the_tablet_at_once_not_at_the_probes_turn():
    asked = []
    group = devices.Devices(FakeApp())
    group.presence = types.SimpleNamespace(present=False, nudge=lambda: asked.append("nudge"))
    group.nudge()
    group.sighted()  # (the tablet did not answer: asked)
    assert asked == ["nudge", "nudge"]
    group.presence.present = True
    group.sighted()  # (it answers: nothing to hurry)
    group.nudge()    # (a resume: its probe is of the network before, whatever it says)
    assert asked == ["nudge", "nudge", "nudge"]
    group.presence = None
    group.nudge()
    group.sighted()


def test_no_tablet_in_use_disconnects_no_bluetooth_audio(tmp_path, monkeypatch):
    # None would match a device that has no name at all.
    device = "/org/bluez/hci0/dev_AA"
    objects = {device: {"org.bluez.Device1": {"Connected": True}}, device + "/sep1/fd0": {"org.bluez.MediaTransport1": {}}}
    calls = []
    monkeypatch.setattr(devices.BluetoothAudio, "STATE", str(tmp_path / "bluetooth-audio.json"))
    monkeypatch.setattr(devices, "_bluez_objects", lambda: objects)
    monkeypatch.setattr(devices, "_bluez_call", lambda path, method, uuid: calls.append((path, method, uuid)))
    devices.BluetoothAudio(lambda: None)._check()
    assert calls == []


def test_bluetooth_audio_is_looked_at_on_bluez_events_not_on_a_timer(tmp_path, monkeypatch):
    monkeypatch.setattr(devices.BluetoothAudio, "STATE", str(tmp_path / "bluetooth-audio.json"))
    audio = devices.BluetoothAudio(lambda: "Tab")
    looked = []
    monkeypatch.setattr(audio, "_check", lambda: looked.append(1))
    # A device's RSSI moving during a scan is nothing; its connection is.
    audio._changed(None, None, None, None, None, GLib.Variant("(sa{sv}as)", ("org.bluez.Device1", {"RSSI": GLib.Variant("n", -60)}, [])))
    audio._added(None, None, None, None, None, GLib.Variant("(oa{sa{sv}})", ("/org/bluez/hci0/dev_AA", {"org.bluez.Battery1": {}})))
    assert audio._soon is None
    audio._changed(None, None, None, None, None, GLib.Variant("(sa{sv}as)", ("org.bluez.Device1", {"Connected": GLib.Variant("b", True)}, [])))
    audio._added(None, None, None, None, None, GLib.Variant("(oa{sa{sv}})", ("/org/bluez/hci0/dev_AA/sep1/fd0", {"org.bluez.MediaTransport1": {}})))
    assert audio._soon is not None  # one look for both, a moment later
    assert looked == []
    audio._looked()
    assert looked == [1] and audio._soon is None
    audio.release()
