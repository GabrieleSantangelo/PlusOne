"""Whether the tablet answers: present after a pong, absent after two misses in a row, the devices' say."""
import threading
import time

import gi
import pytest

gi.require_version("GLib", "2.0")
from gi.repository import GLib  # noqa: E402

from plusone import presence  # noqa: E402

FAST = dict(every=0.05, wait=0.05, misses=2, retry=0.05)


def spin(until, timeout=5):
    end = time.monotonic() + timeout
    while time.monotonic() < end and not until():
        GLib.MainContext.default().iteration(False)
        time.sleep(0.003)
    return until()


class FakeProbe:
    """What presence.Presence asks of a probe: ping(timeout), shutdown(), close(). script: what each
    ping does, in turn ("pong", "miss": nothing answers within the timeout, "break": the channel ends);
    the last one repeats."""

    def __init__(self, *script):
        self.script = list(script) or ["pong"]
        self.pings = 0
        self.closed = threading.Event()
        self.stopped = threading.Event()

    def ping(self, timeout):
        action = self.script[min(self.pings, len(self.script) - 1)]
        self.pings += 1
        if action == "pong":
            return True
        if action == "break":
            raise EOFError("the app hung up")
        self.stopped.wait(timeout)  # nothing answers
        return False

    def shutdown(self):
        self.stopped.set()

    def close(self):
        self.closed.set()


class Tablet:
    """A tablet that answers as its probes are scripted: each connect() makes the next one."""

    def __init__(self, *probes):
        self.probes = list(probes)
        self.made = []
        self.wheres = []

    def connect(self, where):
        self.wheres.append(where)
        if not self.probes:
            return None
        probe = self.probes.pop(0) if len(self.probes) > 1 else self.probes[0]
        self.made.append(probe)
        return probe


def make(tablet, where=lambda: ([("10.0.0.2", 1)], "a1b2")):
    told = []
    return presence.Presence(where, lambda present: told.append((present, threading.current_thread())),
                             connect=tablet.connect, **FAST), told


def test_present_after_the_first_pong_told_on_the_main_loop():
    tablet = Tablet(FakeProbe("pong"))
    watch, told = make(tablet)
    try:
        assert not watch.present
        watch.want(True)
        assert spin(lambda: told)
        assert told == [(True, threading.main_thread())] and watch.present
    finally:
        watch.stop()


def test_a_single_miss_is_not_gone():
    probe = FakeProbe("pong", "miss", "pong", "pong")
    watch, told = make(Tablet(probe))
    try:
        watch.want(True)
        assert spin(lambda: probe.pings >= 5)
        spin(lambda: False, timeout=0.1)
        assert [present for present, _thread in told] == [True] and watch.present
    finally:
        watch.stop()


def test_two_misses_in_a_row_are_gone_after_their_wait():
    probe = FakeProbe("pong", "miss")
    watch, told = make(Tablet(probe, FakeProbe("miss")))
    try:
        watch.want(True)
        assert spin(lambda: told)
        began = time.monotonic()
        assert spin(lambda: len(told) == 2)
        # Not before the second ping's wait ended: ACK_MISSES of ACK_WAIT each.
        assert time.monotonic() - began >= FAST["wait"] * 1.5
        assert [present for present, _thread in told] == [True, False] and not watch.present
        assert probe.closed.wait(1)  # its channel is made again, not kept
    finally:
        watch.stop()


def test_a_miss_does_not_count_after_an_answer():
    # miss, pong, miss, pong, ...: never two in a row.
    probe = FakeProbe("pong", "miss", "pong", "miss", "pong", "miss", "pong")
    watch, told = make(Tablet(probe))
    try:
        watch.want(True)
        assert spin(lambda: probe.pings >= 7)
        assert [present for present, _thread in told] == [True]
    finally:
        watch.stop()


def test_a_broken_channel_is_gone_at_once_and_made_again():
    first, second = FakeProbe("pong", "break"), FakeProbe("pong")
    tablet = Tablet(first, second)
    watch, told = make(tablet)
    try:
        watch.want(True)
        assert spin(lambda: len(told) == 3)
        assert [present for present, _thread in told] == [True, False, True]
        assert first.closed.is_set() and tablet.made == [first, second]
    finally:
        watch.stop()


def test_a_tablet_not_reached_is_asked_again_every_retry():
    tablet = Tablet()  # nothing to connect to
    watch, told = make(tablet)
    try:
        watch.want(True)
        assert spin(lambda: len(tablet.wheres) >= 3)
        assert told == [] and not watch.present  # (absent all along: nothing to tell)
        tablet.probes.append(FakeProbe("pong"))  # it comes back
        assert spin(lambda: told)
        assert told[0][0] is True
    finally:
        watch.stop()


def test_no_tablet_in_use_is_absent_and_asked_for_again():
    where = []
    watch, told = make(Tablet(FakeProbe("pong")), where=lambda: where[0] if where else None)
    try:
        watch.want(True)
        spin(lambda: False, timeout=0.2)
        assert not told
        where.append(([], "a1b2"))
        assert spin(lambda: told)
    finally:
        watch.stop()


def test_nothing_runs_while_nothing_is_wanted():
    tablet = Tablet(FakeProbe("pong"))
    watch, told = make(tablet)
    spin(lambda: False, timeout=0.2)
    assert tablet.wheres == [] and not told and watch._thread is None
    watch.want(True)
    assert spin(lambda: told)
    probe = tablet.made[0]
    watch.want(False)
    assert probe.closed.wait(1)  # the channel closed with it
    assert not watch.present
    count = len(tablet.wheres)
    spin(lambda: False, timeout=0.2)
    assert len(tablet.wheres) == count  # no more attempts
    assert watch._thread.join(1) is None and not watch._thread.is_alive()
    watch.want(True)  # wanted again: asked again, and told again
    assert spin(lambda: len(told) == 2)
    assert [present for present, _thread in told] == [True, True]
    watch.stop()


def test_a_session_stopped_while_it_connects_is_closed():
    release = threading.Event()
    probe = FakeProbe("pong")

    def slow(where):
        release.wait(5)
        return probe
    watch = presence.Presence(lambda: ([], "a1b2"), lambda present: None, connect=slow, **FAST)
    watch.want(True)
    time.sleep(0.05)
    watch.want(False)
    release.set()
    assert probe.closed.wait(2) and probe.pings == 0


def test_another_tablet_in_use_is_not_known_to_answer_until_it_does():
    one, other = FakeProbe("pong"), FakeProbe("pong")
    tablet = Tablet(one, other)
    current = {"app": "a1b2"}
    watch, told = make(tablet, where=lambda: ([], current["app"]))
    try:
        watch.want(True)
        assert spin(lambda: told)
        current["app"] = "c3d4"
        watch.retarget()
        assert not watch.present  # at once
        assert one.closed.wait(1)
        assert spin(lambda: other.pings and watch.present)  # the new one's first pong
        assert tablet.wheres[-1] == ([], "c3d4")
        assert spin(lambda: told[-1][0] is True)
        # (the main loop, if it looked in between, was told of the gap; if not, nothing changed to tell)
        assert [present for present, _thread in told] in ([True], [True, False, True])
    finally:
        watch.stop()


def test_what_changed_back_before_the_main_loop_looked_is_not_told_twice():
    told = []
    watch = presence.Presence(lambda: None, told.append, connect=lambda where: None, **FAST)
    watch._set(True)
    watch._set(False)
    watch._set(True)
    spin(lambda: False, timeout=0.05)
    assert told == [True]


# -- the probe over the link's channel, and what is connected to ------------------------------

class FakeChannel:
    def __init__(self, *replies):
        self.replies = list(replies)
        self.sent = []

    def send(self, header, payload=None):
        self.sent.append(header)

    def receive(self, timeout=10.0, limit=0):
        if not self.replies:
            raise TimeoutError("no answer")
        reply = self.replies.pop(0)
        if isinstance(reply, Exception):
            raise reply
        return reply

    def shutdown(self):
        pass

    def close(self):
        pass


def test_the_channel_probe_waits_for_the_pong():
    channel = FakeChannel({"type": "something else"}, {"type": "pong"})
    assert presence.ChannelProbe(channel).ping(1.0)
    assert channel.sent == [{"type": "ping"}]
    assert not presence.ChannelProbe(FakeChannel()).ping(0.05)  # nothing comes
    with pytest.raises(EOFError):
        presence.ChannelProbe(FakeChannel(EOFError("hung up"))).ping(1.0)


def test_the_connector_asks_for_the_feature_the_app_serves_and_remembers_it(monkeypatch):
    asked = []

    def connect(app_id, feature, quiet=False):
        asked.append((app_id, feature, quiet))
        return FakeChannel({"type": "pong"}) if feature == "microphone" else None
    monkeypatch.setattr(presence.channels, "connect", connect)
    connector = presence.Connector()
    assert isinstance(connector(([], "a1b2")), presence.ChannelProbe)
    assert [feature for _app, feature, _quiet in asked] == ["camera", "microphone"] and all(q for *_x, q in asked)
    asked.clear()
    connector(([], "a1b2"))  # the one that worked, only
    assert [feature for _app, feature, _quiet in asked] == ["microphone"]


def test_the_connector_falls_back_on_the_link_of_before(monkeypatch):
    monkeypatch.setattr(presence.channels, "connect", lambda app_id, feature, quiet=False: None)
    answers = FakeChannel()
    answers.settimeout = lambda seconds: None
    answers.request = lambda header: {"type": "pong"}
    made = []
    monkeypatch.setattr(presence.link, "connect", lambda addresses, app_id: made.append((addresses, app_id)) or answers)
    probe = presence.Connector()(([("10.0.0.2", 1)], "a1b2"))
    assert isinstance(probe, presence.LinkProbe) and probe.ping(1.0)
    assert made == [([("10.0.0.2", 1)], "a1b2")]
    assert presence.Connector()(([], "a1b2")) is None  # no address: nothing to try


def test_a_tablet_away_for_long_is_asked_ever_more_seldom_and_a_nudge_asks_at_once():
    # Days on another network: every RETRY seconds for ever kept the radio busy; the waits grow to RETRY_MOST.
    watch = presence.Presence(lambda: None, lambda present: None)
    waits = [watch.retry_after(n) for n in range(0, 12)]
    assert waits[:6] == [presence.RETRY] * 6 and waits[6] == 2 * presence.RETRY
    assert waits == sorted(waits) and max(waits) == presence.RETRY_MOST
    # (a retry given, as the tests do, stays the wait)
    assert presence.Presence(lambda: None, lambda present: None, retry=0.05).retry_after(40) == 0.05

    tablet = Tablet()  # nothing to connect to
    slow = presence.Presence(lambda: ([("10.0.0.2", 1)], "a1b2"), lambda present: None, connect=tablet.connect,
                             every=0.05, wait=0.05, misses=2, retry=30)
    try:
        slow.want(True)
        assert spin(lambda: len(tablet.wheres) == 1)
        spin(lambda: False, timeout=0.2)
        assert len(tablet.wheres) == 1  # it waits its 30 s
        slow.nudge()  # the PC woke, or the tablet was seen
        assert spin(lambda: len(tablet.wheres) == 2)
    finally:
        slow.stop()


def test_a_nudge_drops_the_probe_of_the_network_before_and_asks_again_without_a_gap_in_between():
    first, second = FakeProbe("pong"), FakeProbe("pong")
    tablet = Tablet(first, second)
    watch, told = make(tablet)
    try:
        watch.want(True)
        assert spin(lambda: told)
        watch.nudge()
        assert first.closed.wait(1)
        assert spin(lambda: second.pings)
        spin(lambda: False, timeout=0.1)
        assert tablet.made == [first, second]
        assert [present for present, _thread in told] == [True] and watch.present  # not flickered off and on
    finally:
        watch.stop()


def test_a_nudge_before_anything_is_wanted_starts_nothing():
    tablet = Tablet(FakeProbe("pong"))
    watch, told = make(tablet)
    watch.nudge()
    spin(lambda: False, timeout=0.1)
    assert tablet.wheres == [] and watch._thread is None


def test_a_session_that_never_got_a_pong_counts_as_away_for_the_waits():
    # Connected to the daemon's stale session of the network before, but no pong: not "reached".
    for script, reached in ((("miss",), False), (("pong", "break"), True), (("break",), False)):
        tablet = Tablet(FakeProbe(*script))
        watch = presence.Presence(lambda: ([], "a1b2"), lambda present: None, connect=tablet.connect, **FAST)
        watch._wanted = True  # (what want(True) does, without the thread)
        assert watch._session(watch._epoch) is reached


# -- what the window says: connected, searching, disconnected (docs/CONNECTION.md) --------------------

def make_states(tablet, **numbers):
    states = []
    watch = presence.Presence(lambda: ([("10.0.0.2", 1)], "a1b2"), lambda present: None, connect=tablet.connect,
                              on_state=lambda state: states.append((state, threading.current_thread())),
                              **{**FAST, **numbers})
    return watch, states


def test_state_is_none_while_nothing_is_probed():
    watch, states = make_states(Tablet(FakeProbe("pong")))
    assert watch.state is None
    spin(lambda: False, timeout=0.1)
    assert states == []


def test_state_goes_from_searching_to_connected_on_the_main_loop():
    watch, states = make_states(Tablet(FakeProbe("pong")))
    try:
        watch.want(True)
        assert spin(lambda: [s for s, _t in states][-1:] == [presence.CONNECTED])
        # (searching, if the main loop got there before the first pong: not told otherwise)
        assert [s for s, _t in states] in ([presence.CONNECTED], [presence.SEARCHING, presence.CONNECTED])
        assert {t for _s, t in states} == {threading.main_thread()}
    finally:
        watch.stop()
    assert spin(lambda: states[-1][0] is None)  # no longer probed: nothing known


def test_a_tablet_not_reached_is_searched_for_then_disconnected_not_forever_searching():
    tablet = Tablet()  # nothing to connect to
    watch, states = make_states(tablet)
    try:
        watch.want(True)
        assert spin(lambda: [s for s, _t in states][-1:] == [presence.DISCONNECTED])
        assert [s for s, _t in states] == [presence.SEARCHING, presence.DISCONNECTED]
        assert watch.failures >= presence.RETRY_FAST
    finally:
        watch.stop()


def test_a_tablet_lost_is_searched_for_again_and_a_nudge_begins_the_search_anew():
    first = FakeProbe("pong", "miss")
    tablet = Tablet(first)
    watch, states = make_states(tablet, retry=0.3)  # (the fast attempts take a while: searching shows)
    try:
        watch.want(True)
        assert spin(lambda: watch.state == presence.CONNECTED)
        assert spin(lambda: watch.state == presence.SEARCHING)  # lost: looked for again, not "not there" yet
        tablet.probes[:] = []  # (nothing answers the next tries)
        assert spin(lambda: watch.state == presence.DISCONNECTED, timeout=10)
        tablet.probes[:] = [FakeProbe("pong")]
        watch.nudge()
        assert watch.state == presence.SEARCHING  # a nudge begins the search anew
        assert spin(lambda: watch.state == presence.CONNECTED)
        assert spin(lambda: states[-1][0] == presence.CONNECTED)
    finally:
        watch.stop()


def test_a_state_that_came_and_went_before_the_main_loop_looked_is_not_told():
    watch, states = make_states(Tablet(FakeProbe("pong")))
    watch.want(True)
    watch.want(False)  # before the main loop ran
    spin(lambda: False, timeout=0.2)
    assert [s for s, _t in states if s is not None] == []
