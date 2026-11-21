"""The controller: the desktop in Plus One's app, and what is said when it
cannot show, or ends."""
import types

import pytest

from plusone import engine, link
from plusone.engine import Controller, Settings, State


class FakeTablets:
    """The tablet in use (tablets.py), and where its app is."""

    def __init__(self, active=True, app_at=()):
        self.tablet = types.SimpleNamespace(name="Tab", app_id="0123456789abcdef") if active else None
        self.app_at = list(app_at)

    def targets(self, tablet):
        return self.app_at

    def screen_seen(self, screen):
        self.screen = screen

    def active(self):
        return self.tablet


class FakeAppDisplay:
    made = []

    def __init__(self, targets, app_id, mode, bitrate, encoder, **callbacks):
        self.targets, self.mode, self.callbacks, self.stopped = targets, mode, callbacks, False
        self.gated = None
        FakeAppDisplay.made.append(self)

    def gate(self, closed, active=True):
        self.gated = (closed, active)

    def start(self):
        pass

    def stop(self):
        self.stopped = True


def app_controller(monkeypatch, settings=None, app_at=(("10.0.0.7", 47236),), active=True):
    from plusone import appdisplay
    FakeAppDisplay.made = []
    monkeypatch.setattr(appdisplay, "AppDisplay", FakeAppDisplay)
    monkeypatch.setattr(engine.media, "pick_encoder", lambda preferred: "x264")
    monkeypatch.setattr(engine.media, "warm_up", lambda name: None)
    return Controller(settings or Settings(), tablets=FakeTablets(active=active, app_at=app_at))


def test_no_screen_without_a_paired_tablet(monkeypatch):
    controller = app_controller(monkeypatch, active=False)
    controller.start()
    assert controller.state == State.ERROR and controller.detail[0] == "Pair a tablet first"
    assert not controller.running and FakeAppDisplay.made == []


def test_an_app_not_found_yet_is_looked_for_then_said_not_there(monkeypatch):
    # Not given up at once: the network may have just changed, the tablet's
    # Wi-Fi may sleep. The app display looks (find) and says NotFound.
    controller = app_controller(monkeypatch, app_at=())
    controller.start()
    shown = FakeAppDisplay.made[0]
    assert controller.state == State.CONNECTING and shown.targets == []
    controller.tablets.app_at = [("192.168.1.112", 47236)]
    assert shown.callbacks["find"]() == [("192.168.1.112", 47236)]
    shown.callbacks["on_ended"](link.NotFound("not found on this network"), False)
    assert controller.state == State.ERROR and controller.detail == (
        "{name} is not on the network: open Plus One on it", {"name": "Tab"})
    assert not controller.running


def test_the_app_shows_the_desktop(monkeypatch):
    controller = app_controller(monkeypatch)
    controller.start()
    assert len(FakeAppDisplay.made) == 1
    shown = FakeAppDisplay.made[0]
    # The size once the tablet says its screen (about 1920x1200 at its proportions).
    assert shown.targets == [("10.0.0.7", 47236)] and shown.mode == (None, None, 60)
    assert controller.state == State.CONNECTING
    shown.callbacks["on_started"]((1920, 1200, 60), (2880, 1800))
    assert controller.state == State.STREAMING and controller.tablets.screen == (2880, 1800)
    shown.callbacks["on_paused"](True)
    assert "paused" in controller.detail[0] and controller.state == State.STREAMING
    controller.stop()
    assert shown.stopped and controller.state == State.IDLE and not controller.running


@pytest.mark.parametrize("error, said", [
    (link.Refused("background"), "On {name}, let Plus One display over other apps, or open it"),
    (link.PairingRefused("Tab"), "{name} no longer knows this PC: pair it again"),
    (link.Incompatible("v2"), "Plus One on {name} and on this PC are different versions: update them"),
    (ConnectionRefusedError(), "{name} did not answer: is Plus One open on it?"),
])
def test_why_the_app_did_not_show_it_is_said(monkeypatch, error, said):
    controller = app_controller(monkeypatch)
    controller.start()
    FakeAppDisplay.made[0].callbacks["on_ended"](error, False)
    assert controller.state == State.ERROR and controller.detail[0] == said and not controller.running


def test_the_tablet_ending_it_ends_it(monkeypatch):
    controller = app_controller(monkeypatch)
    controller.start()
    shown = FakeAppDisplay.made[0]
    shown.callbacks["on_started"]((1920, 1200, 60))
    shown.callbacks["on_ended"](EOFError(), True)
    assert controller.state == State.IDLE and not controller.running
    assert controller.detail[0] == "The tablet closed the desktop"


def test_why_the_desktop_in_the_app_ended_is_said(monkeypatch):
    monkeypatch.setattr(engine, "RECONNECTS", 0)  # (looked for again: the tests below)
    for error, said in ((TimeoutError(110, "timed out"), "The tablet is no longer reachable"),
                        (RuntimeError("enc: failed"), "The desktop stopped: {error}")):
        controller = app_controller(monkeypatch)
        controller.start()
        shown = FakeAppDisplay.made[0]
        shown.callbacks["on_started"]((1920, 1200, 60))
        shown.callbacks["on_ended"](error, True)
        assert controller.state == State.IDLE and controller.detail[0] == said


def test_a_late_callback_of_an_ended_session_changes_nothing(monkeypatch):
    controller = app_controller(monkeypatch)
    controller.start()
    old = FakeAppDisplay.made[0]
    controller.stop()
    old.callbacks["on_started"]((1920, 1200, 60))
    old.callbacks["on_ended"](OSError(), False)
    assert controller.state == State.IDLE and controller.detail[0] == ""


def test_a_size_chosen_is_asked_for(monkeypatch):
    settings = Settings()
    settings.app_size = "2880x1800"
    controller = app_controller(monkeypatch, settings=settings)
    controller.start()
    assert FakeAppDisplay.made[0].mode == (2880, 1800, 60)


def test_sizes_are_read_with_care():
    assert engine.parse_size("2880x1800") == (2880, 1800)
    for nonsense in ("auto", None, "", "12x9", "axb", "99999x2"):
        assert engine.parse_size(nonsense) is None


def test_the_desktop_locked_is_told_to_the_display_now_and_to_one_started_later(monkeypatch):
    controller = app_controller(monkeypatch)
    controller.gate(True, True)
    controller.start()
    display = FakeAppDisplay.made[-1]
    assert display.gated == (True, True)  # started while locked: gated from the first frame
    controller.gate(False, True)
    assert display.gated == (False, True)


def test_a_tablet_lost_while_it_streamed_is_looked_for_again(monkeypatch):
    waiting = []
    monkeypatch.setattr(engine.GLib, "timeout_add_seconds", lambda seconds, callback: waiting.append(callback))
    controller = app_controller(monkeypatch)
    controller.start()
    shown = FakeAppDisplay.made[0]
    shown.callbacks["on_started"]((1920, 1200, 60))
    shown.callbacks["on_ended"](OSError("no ack"), True)
    assert controller.state == State.CONNECTING and controller.detail[0] == "Looking for {name} again…"
    assert not controller.running and len(FakeAppDisplay.made) == 1
    waiting.pop()()  # its turn: a session again (its search is appdisplay's)
    assert len(FakeAppDisplay.made) == 2 and controller.running
    # It streams again: counted from none.
    FakeAppDisplay.made[1].callbacks["on_started"]((1920, 1200, 60))
    assert controller._reconnects == 0 and controller.state == State.STREAMING
    # The search for it finds nothing: said, as a session that never showed.
    FakeAppDisplay.made[1].callbacks["on_ended"](OSError("no ack"), True)
    waiting.pop()()
    FakeAppDisplay.made[2].callbacks["on_ended"](TimeoutError("nothing"), False)
    assert controller.state == State.ERROR and not controller.running


def test_the_tablet_lost_again_and_again_is_given_up_at_last(monkeypatch):
    monkeypatch.setattr(engine.GLib, "timeout_add_seconds", lambda seconds, callback: None)
    monkeypatch.setattr(engine, "RECONNECTS", 1)
    controller = app_controller(monkeypatch)
    controller.start()
    controller.app_display.callbacks["on_started"]((1920, 1200, 60))
    controller._reconnects = 1  # (looked for once already, with no stream between)
    controller.app_display.callbacks["on_ended"](OSError("no ack"), True)
    assert controller.state == State.IDLE and controller.detail[0] == "The tablet is no longer reachable"


def test_stopping_while_the_tablet_is_looked_for_again_cancels_it(monkeypatch):
    waiting = []
    monkeypatch.setattr(engine.GLib, "timeout_add_seconds", lambda seconds, callback: waiting.append(callback))
    controller = app_controller(monkeypatch)
    controller.start()
    shown = FakeAppDisplay.made[0]
    shown.callbacks["on_started"]((1920, 1200, 60))
    shown.callbacks["on_ended"](OSError("no ack"), True)
    assert controller.state == State.CONNECTING
    controller.stop()
    assert controller.state == State.IDLE
    waiting.pop()()  # its turn comes: nothing starts
    assert len(FakeAppDisplay.made) == 1 and not controller.running
