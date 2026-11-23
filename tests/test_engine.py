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
    for error, said in ((RuntimeError("enc: failed"), "The desktop stopped: {error}"),):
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


class Timers:
    """GLib's timeout_add_seconds, by hand: the waits asked for, in order, and what is cancelled."""

    def __init__(self, monkeypatch):
        self.waiting = {}  # id -> (seconds, callback)
        self.delays = []   # every wait asked for
        self.removed = []
        self.count = 0
        monkeypatch.setattr(engine.GLib, "timeout_add_seconds", self.add)
        monkeypatch.setattr(engine.GLib, "source_remove", self.remove)

    def add(self, seconds, callback):
        self.count += 1
        self.waiting[self.count] = (seconds, callback)
        self.delays.append(seconds)
        return self.count

    def remove(self, id_):
        self.removed.append(id_)
        self.waiting.pop(id_, None)

    def fire(self):
        """The wait that was asked for last is over."""
        id_ = max(self.waiting)
        seconds, callback = self.waiting.pop(id_)
        callback()


def streaming(monkeypatch, **kwargs):
    controller = app_controller(monkeypatch, **kwargs)
    controller.start()
    FakeAppDisplay.made[-1].callbacks["on_started"]((1920, 1200, 60))
    return controller


def test_a_tablet_lost_while_it_streamed_is_looked_for_again(monkeypatch):
    timers = Timers(monkeypatch)
    controller = streaming(monkeypatch)
    shown = FakeAppDisplay.made[0]
    shown.callbacks["on_ended"](OSError("no ack"), True)
    assert controller.state == State.CONNECTING and controller.detail[0] == "Looking for {name} again…"
    assert not controller.running and len(FakeAppDisplay.made) == 1
    timers.fire()  # its turn: a session again (its search is appdisplay's)
    assert len(FakeAppDisplay.made) == 2 and controller.running
    # It streams again: counted from none.
    FakeAppDisplay.made[1].callbacks["on_started"]((1920, 1200, 60))
    assert controller._reconnects == 0 and controller.state == State.STREAMING


def test_a_tablet_that_stays_away_for_days_is_never_given_up_but_looked_for_ever_more_slowly(monkeypatch):
    # The PC and the tablet slept for days, and woke on another network: each search finds nothing (NotFound, a
    # timeout...), and used to end as "not on the network" for good, the user restarting everything.
    timers = Timers(monkeypatch)
    controller = streaming(monkeypatch)
    FakeAppDisplay.made[-1].callbacks["on_ended"](OSError("no ack"), True)
    for _ in range(12):
        timers.fire()
        assert controller.running
        FakeAppDisplay.made[-1].callbacks["on_ended"](link.NotFound("not found on this network"), False)
        assert controller.state == State.CONNECTING and controller.detail[0] == "Looking for {name} again…"
        assert not controller.running
    assert timers.delays[:7] == [2, 5, 10, 20, 40, 60, 60] and max(timers.delays) == engine.RECONNECT_MOST
    assert len(FakeAppDisplay.made) == 13
    # And it is found at last.
    timers.fire()
    FakeAppDisplay.made[-1].callbacks["on_started"]((1920, 1200, 60))
    assert controller.state == State.STREAMING and controller._reconnects == 0
    FakeAppDisplay.made[-1].callbacks["on_ended"](OSError("lost again"), True)
    assert timers.delays[-1] == 2  # (from the quick waits again)


def test_only_the_first_searches_for_a_lost_tablet_are_patient(monkeypatch):
    timers = Timers(monkeypatch)
    controller = streaming(monkeypatch)
    assert FakeAppDisplay.made[-1].callbacks["patient"]  # (the user's own connect)
    FakeAppDisplay.made[-1].callbacks["on_ended"](OSError("no ack"), True)
    patient = []
    for _ in range(4):
        timers.fire()
        patient.append(FakeAppDisplay.made[-1].callbacks["patient"])
        FakeAppDisplay.made[-1].callbacks["on_ended"](TimeoutError("nothing"), False)
    assert patient == [True, False, False, False]


@pytest.mark.parametrize("error", [link.Refused("background"), link.PairingRefused("Tab"), link.Incompatible("v2"),
                                   RuntimeError("encoder")])
def test_a_tablet_that_says_no_while_it_is_looked_for_ends_the_search(monkeypatch, error):
    # What a new try cannot change is the user's to act on.
    timers = Timers(monkeypatch)
    controller = streaming(monkeypatch)
    FakeAppDisplay.made[-1].callbacks["on_ended"](OSError("no ack"), True)
    timers.fire()
    FakeAppDisplay.made[-1].callbacks["on_ended"](error, False)
    assert controller.state == State.ERROR and not controller.running and not timers.waiting
    controller.nudge("the network changed")
    assert len(FakeAppDisplay.made) == 2  # nothing wakes it again


def test_the_user_connecting_while_it_waits_is_a_try_now_and_not_a_search_for_ever(monkeypatch):
    timers = Timers(monkeypatch)
    controller = streaming(monkeypatch)
    FakeAppDisplay.made[-1].callbacks["on_ended"](OSError("no ack"), True)
    controller.start()
    assert controller.running and len(FakeAppDisplay.made) == 2 and timers.removed
    FakeAppDisplay.made[-1].callbacks["on_ended"](link.NotFound("not found"), False)
    assert controller.state == State.ERROR  # as a connect of the user's always was


def test_the_tablet_is_looked_for_at_once_when_the_pc_woke_or_the_network_changed(monkeypatch):
    timers = Timers(monkeypatch)
    controller = streaming(monkeypatch)
    FakeAppDisplay.made[-1].callbacks["on_ended"](OSError("no ack"), True)
    for _ in range(4):
        timers.fire()
        FakeAppDisplay.made[-1].callbacks["on_ended"](link.NotFound("not found"), False)
    assert timers.delays[-1] == 40 and controller._reconnects == 5
    waiting = len(timers.waiting)
    controller.nudge("the PC woke")
    assert controller.running and len(FakeAppDisplay.made) == 6 and controller._reconnects == 0
    assert waiting == 1 and not timers.waiting  # the wait for its turn is gone
    FakeAppDisplay.made[-1].callbacks["on_ended"](link.NotFound("not found"), False)
    assert timers.delays[-1] == 2  # the waits begin again


def test_a_search_in_progress_begins_anew_when_the_network_changes(monkeypatch):
    timers = Timers(monkeypatch)
    controller = streaming(monkeypatch)
    FakeAppDisplay.made[-1].callbacks["on_ended"](OSError("no ack"), True)
    timers.fire()
    old = FakeAppDisplay.made[-1]
    assert controller.running and controller.state == State.CONNECTING
    controller.nudge("the network changed")
    assert old.stopped and len(FakeAppDisplay.made) == 3 and controller.running
    old.callbacks["on_ended"](OSError("late"), False)  # (the old one's end changes nothing)
    assert controller.running and controller.state == State.CONNECTING
    # A session that streams is left alone.
    FakeAppDisplay.made[-1].callbacks["on_started"]((1920, 1200, 60))
    controller.nudge("the network changed")
    assert len(FakeAppDisplay.made) == 3 and controller.state == State.STREAMING


def test_a_tablet_seen_on_the_network_cuts_the_wait_short_but_not_a_search_just_begun(monkeypatch):
    timers = Timers(monkeypatch)
    now = [100.0]
    monkeypatch.setattr(engine.time, "monotonic", lambda: now[0])
    controller = streaming(monkeypatch)
    FakeAppDisplay.made[-1].callbacks["on_ended"](OSError("no ack"), True)
    timers.fire()
    FakeAppDisplay.made[-1].callbacks["on_ended"](link.NotFound("not found"), False)
    controller.sighted()  # (the search ended at once: a moment ago it began)
    assert len(FakeAppDisplay.made) == 2 and timers.waiting
    now[0] += 3
    controller.sighted()
    assert len(FakeAppDisplay.made) == 3 and not timers.waiting
    controller.sighted()  # (not waiting: nothing to cut short)
    assert len(FakeAppDisplay.made) == 3


def test_a_session_that_ends_just_after_a_resume_is_lost_to_it_not_closed_by_the_tablet(monkeypatch):
    # Over the link the daemon closes the channels of a dead session: the app display sees the end of the
    # control channel (None / EOF), as it does when the user presses Back on the tablet.
    now = [1000.0]
    monkeypatch.setattr(engine.time, "monotonic", lambda: now[0])
    for error in (None, EOFError("hung up"), RuntimeError("the screen sharing was stopped")):
        timers = Timers(monkeypatch)
        controller = streaming(monkeypatch)
        controller.nudge("the PC woke")
        now[0] += 5
        FakeAppDisplay.made[-1].callbacks["on_ended"](error, True)
        assert controller.state == State.CONNECTING and controller.detail[0] == "Looking for {name} again…"
        assert timers.delays[-1] == 2
        controller.stop()
        now[0] += engine.LOST_TO_NUDGE + 1
    # Long after it, it is what it says.
    controller = streaming(monkeypatch)
    now[0] += engine.LOST_TO_NUDGE + 1
    FakeAppDisplay.made[-1].callbacks["on_ended"](EOFError(), True)
    assert controller.state == State.IDLE and controller.detail[0] == "The tablet closed the desktop"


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
