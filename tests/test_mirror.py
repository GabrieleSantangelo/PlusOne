"""The tablet asks to look at this PC's screen: who may, and what the PC answers (docs/MIRROR.md)."""
import json
import threading
import types

import gi
import pytest

gi.require_version("GLib", "2.0")
from gi.repository import GLib  # noqa: E402

from plusone import mirror  # noqa: E402


@pytest.mark.parametrize("allowed, in_use, tablet, screen, why", [
    (False, False, True, True, "off"),       # the user did not allow it
    (True, False, False, True, "other"),     # a tablet that is not the one in use
    (True, True, True, True, "busy"),        # a second screen (or a mirror) runs
    (True, False, True, False, "unavailable"),
    (True, False, True, True, None),
])
def test_who_may_look(allowed, in_use, tablet, screen, why):
    assert mirror.decide(allowed, in_use, tablet, screen) == why


def test_off_wins_over_everything():
    assert mirror.decide(False, True, False, False) == "off"


class Channel:
    def __init__(self, ask):
        self.ask, self.sent, self.closed, self.device = ask, [], threading.Event(), "aa" * 32

    def recv(self, timeout=None):
        return self.ask

    def send(self, data):
        self.sent.append(json.loads(data))

    def close(self):
        self.closed.set()


def run(channel, answer):
    """The channel handled with the main loop answering `answer` to start_mirror."""
    app = types.SimpleNamespace(settings=types.SimpleNamespace(allow_mirror=True),
                                start_mirror=lambda device: answer)
    service = mirror.Mirror(app)
    thread = threading.Thread(target=service._handle, args=(channel,))
    thread.start()
    context = GLib.MainContext.default()
    while thread.is_alive():
        context.iteration(False)
        thread.join(0.003)
    return channel


def test_a_request_allowed_is_acked_and_the_channel_closed():
    channel = run(Channel(b'{"type": "mirror"}'), None)
    assert channel.sent == [{"type": "mirror-ack"}] and channel.closed.is_set()


def test_a_request_refused_says_why():
    channel = run(Channel(b'{"type": "mirror"}'), "busy")
    assert channel.sent == [{"type": "refused", "reason": "busy"}] and channel.closed.is_set()


@pytest.mark.parametrize("ask", [b"", b"not json", b'{"type": "other"}', b"[1]"])
def test_anything_else_is_closed_without_an_answer(ask):
    channel = run(Channel(ask), None)
    assert channel.sent == [] and channel.closed.is_set()


def test_not_served_while_not_allowed():
    app = types.SimpleNamespace(settings=types.SimpleNamespace(allow_mirror=False))
    service = mirror.Mirror(app)
    service.apply()
    assert not service.serving


# -- the size of a mirror's pictures: the tablet's proportions ----------------------------------------

from plusone import appdisplay  # noqa: E402


@pytest.mark.parametrize("tablet, frame", [
    ((2800, 1752), (2560, 1602)),   # the Tab S10 FE+: its proportions, 2560 on the long side
    ((1752, 2800), (2560, 1602)),   # held either way
    ((1920, 1200), (2560, 1600)),
])
def test_the_pictures_have_the_tablets_proportions(tablet, frame):
    got = appdisplay.mirror_frame(tablet)
    assert got == frame and got[0] % 2 == 0 and got[1] % 2 == 0


def test_a_viewport_maps_touches_into_the_monitor_and_not_past_it():
    view = appdisplay.Viewport()
    view.set(0.25, -0.2, 0.5, 1.2)
    fingers = []
    monitor = types.SimpleNamespace(touch_down=lambda *a: fingers.append(a), touch_motion=lambda *a: None,
                                    touch_up=lambda *a: None, pointer_move=lambda *a: None,
                                    pointer_button=lambda *a: None, pointer_axis=lambda *a: None)
    touch = appdisplay.Input(monitor, (3440, 1440), lambda: None, scale=1, view=view)
    body = bytes([appdisplay.INPUT, 1]) + appdisplay.FINGER.pack(1, 32768, 0) + bytes([0])
    touch.packet(body)
    assert touch.gesture.start[1][0] == pytest.approx((0.25 + 0.5 * 32768 / 65535) * 3440)
    assert touch.gesture.start[1][1] == 0.0  # the border above the monitor is the monitor's top
