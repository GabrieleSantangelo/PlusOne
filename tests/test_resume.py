"""The PC woke from suspend, or its network changed: one action per burst of signals, none while it sleeps."""
from plusone import resume
from plusone.resume import Resume


class World:
    """Signal sources, a clock that counts suspend, and a timer, all by hand."""

    def __init__(self):
        self.now = 0.0  # the boot clock (suspend counts)
        self.timers = {}  # handle -> (due, callback)
        self.handle = 0
        self.cancelled = []
        self.woke = []
        self.sleep_callback = self.network_callback = None
        self.unsubscribed = []

    def sleep_source(self, callback):
        self.sleep_callback = callback
        return lambda: self.unsubscribed.append("sleep")

    def network_source(self, callback):
        self.network_callback = callback
        return lambda: self.unsubscribed.append("network")

    def later(self, seconds, callback):
        self.handle += 1
        self.timers[self.handle] = (self.now + seconds, callback)
        return self.handle

    def cancel(self, handle):
        self.cancelled.append(handle)
        self.timers.pop(handle, None)

    def advance(self, seconds):
        """Time passes; the timers due run, in order."""
        end = self.now + seconds
        while True:
            due = sorted((when, handle) for handle, (when, _cb) in self.timers.items() if when <= end)
            if not due:
                break
            when, handle = due[0]
            self.now = when
            _when, callback = self.timers.pop(handle)
            callback()
        self.now = end

    def resume(self):
        world = self
        watch = Resume(lambda reasons, slept: world.woke.append((set(reasons), slept)),
                       sources=(self.sleep_source, self.network_source), later=self.later, cancel=self.cancel,
                       clock=lambda: self.now)
        watch.start()
        return watch


def test_waking_is_told_once_after_the_debounce_with_how_long_it_slept():
    world = World()
    watch = world.resume()
    world.sleep_callback(True)
    world.advance(3 * 86400)  # three days
    world.sleep_callback(False)
    world.advance(resume.DEBOUNCE - 0.1)
    assert world.woke == []
    world.advance(0.2)
    assert world.woke == [({"resume"}, 3 * 86400)]
    assert world.timers == {}
    watch.stop()


def test_several_signals_at_once_are_one_action():
    # A wake: logind says so, then the network comes back (maybe twice).
    world = World()
    world.resume()
    world.sleep_callback(True)
    world.advance(600)
    world.sleep_callback(False)
    world.advance(0.5)
    world.network_callback(True)
    world.advance(0.5)
    world.network_callback(True)
    world.advance(10)
    assert world.woke == [({"resume", "network"}, 600)]
    # The next burst is another action, again after the debounce.
    world.network_callback(True)
    world.network_callback(True)
    world.advance(resume.DEBOUNCE + 0.1)
    assert world.woke[1:] == [({"network"}, 0)] and len(world.woke) == 2


def test_a_flapping_network_is_one_action_each_debounce_at_most():
    world = World()
    world.resume()
    for _ in range(50):
        world.network_callback(True)
        world.advance(0.1)
    world.advance(resume.DEBOUNCE)
    assert len(world.woke) <= 3 + 5 // resume.DEBOUNCE  # 5 s of flapping: a few actions, not 50
    assert len(world.woke) < 5


def test_nothing_is_told_while_it_sleeps_and_a_network_going_away_is_no_news():
    world = World()
    world.resume()
    world.sleep_callback(True)
    world.network_callback(True)  # (the interface going down as it sleeps)
    world.advance(100)
    assert world.woke == []
    world.sleep_callback(False)
    world.network_callback(False)  # no network: nothing to look for on it
    world.advance(10)
    assert world.woke == [({"resume"}, 100)]
    world.network_callback(False)
    world.advance(10)
    assert len(world.woke) == 1


def test_going_to_sleep_cancels_a_pending_action():
    world = World()
    world.resume()
    world.network_callback(True)
    world.sleep_callback(True)
    assert world.cancelled
    world.advance(10)
    assert world.woke == []


def test_a_source_that_is_not_there_leaves_the_other_working():
    world = World()

    def missing(callback):
        raise RuntimeError("no network monitor")

    watch = Resume(lambda reasons, slept: world.woke.append(set(reasons)), sources=(world.sleep_source, missing),
                   later=world.later, cancel=world.cancel, clock=lambda: world.now)
    watch.start()
    world.sleep_callback(False)
    world.advance(5)
    assert world.woke == [{"resume"}]
    watch.stop()
    assert world.unsubscribed == ["sleep"]


def test_started_again_does_not_subscribe_twice():
    world = World()
    watch = world.resume()
    watch.start()
    watch.stop()
    assert world.unsubscribed == ["sleep", "network"]


class FakeLink:
    def __init__(self, devices, fail=None):
        self.devices_ = devices
        self.dropped = []
        self.fail = fail

    def __enter__(self):
        if self.fail:
            raise self.fail
        return self

    def __exit__(self, *exc):
        return False

    def devices(self):
        return self.devices_

    def disconnect(self, device):
        self.dropped.append(device)


def test_the_sessions_of_the_network_before_are_dropped_and_only_those_up():
    link = FakeLink([{"id": "aaaa", "connected": True}, {"id": "bbbb", "connected": False}])
    assert resume.drop_sessions(lambda: link) == ["aaaa"] and link.dropped == ["aaaa"]


def test_no_plus_one_link_is_nothing_to_drop():
    assert resume.drop_sessions(lambda: FakeLink([], fail=ConnectionRefusedError("no socket"))) == []
