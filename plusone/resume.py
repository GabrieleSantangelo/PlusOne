"""The PC woke from suspend, or its network changed: what was known of the tablet (its session, where it was,
what discovery listed) may be of another place, and everything that looks for it again does so now, once.

A laptop and a tablet suspended for days, then woken on another Wi-Fi: no timer of ours ran meanwhile (the
monotonic clock does not count suspend), the sessions are dead, the addresses are of the network before. Two
signals tell: systemd-logind's PrepareForSleep (true as it sleeps, false as it wakes) and GNetworkMonitor's
network-changed. Several of them at once (a wake brings the Wi-Fi back a moment later, a roam says it twice) are
one action: Resume tells on_wake(reasons, slept) DEBOUNCE seconds after the first signal of a burst, with every
reason that came meanwhile. Nothing is told while the PC sleeps or has no network to tell about (unavailable
networks are told by their return).

Sources are functions subscribe(callback) -> unsubscribe, made here for the real ones (logind(), network()) and
given by the tests; the clock and the timer too. Nothing here runs until start().
"""
import time

from gi.repository import Gio, GLib

from . import log

DEBOUNCE = 2.0  # seconds from a signal to the action: those that come meanwhile are the same action
# How long the PC slept at least for what it knew to be no longer true (its sessions, where the tablet was): a
# lid closed for a minute leaves them. (on_wake is told how long, whatever it was.)
LONG_SLEEP = 60.0

LOGIN1 = "org.freedesktop.login1"


def logind(on_sleep):
    """subscribe for the real PrepareForSleep: on_sleep(True) as the PC goes to sleep, on_sleep(False) as it
    wakes; returns what unsubscribes (None: no system bus here, a Flatpak without it)."""
    try:
        bus = Gio.bus_get_sync(Gio.BusType.SYSTEM, None)
    except GLib.Error as e:
        log("resume: no system bus:", e.message)
        return None

    def signal(_bus, _sender, _path, _interface, _name, params):
        try:
            on_sleep(bool(params.unpack()[0]))
        except (TypeError, IndexError):
            pass

    subscription = bus.signal_subscribe(LOGIN1, LOGIN1 + ".Manager", "PrepareForSleep", "/org/freedesktop/login1",
                                        None, Gio.DBusSignalFlags.NONE, signal)
    return lambda: bus.signal_unsubscribe(subscription)


def network(on_changed):
    """subscribe for the real GNetworkMonitor's network-changed: on_changed(available); returns what
    unsubscribes."""
    monitor = Gio.NetworkMonitor.get_default()
    handler = monitor.connect("network-changed", lambda _monitor, available: on_changed(bool(available)))
    return lambda: monitor.disconnect(handler)


def boottime():
    """Seconds since boot, counting suspend (the monotonic clock does not)."""
    return time.clock_gettime(time.CLOCK_BOOTTIME)


def _later(seconds, callback):
    """(handle) callback() on the main loop in seconds; once."""
    return GLib.timeout_add(int(seconds * 1000), lambda: callback() and False)


class Resume:
    """on_wake(reasons, slept): reasons is a frozenset of "resume" and "network"; slept the seconds the PC was
    asleep (0 if it did not, or is not known): called on the main loop, once per burst of signals.
    sources: functions subscribe(callback) -> unsubscribe or None; the first is the sleep's (callback(sleeping)),
    the second the network's (callback(available))."""

    def __init__(self, on_wake, sources=None, later=_later, cancel=GLib.source_remove, clock=boottime,
                 debounce=DEBOUNCE):
        self.on_wake = on_wake
        self._sleep_source, self._network_source = sources or (logind, network)
        self._later, self._cancel, self._clock, self.debounce = later, cancel, clock, debounce
        self._unsubscribe = []
        self._asleep_since = None  # the clock's, while the PC sleeps
        self._slept = 0.0  # how long it did, the last time
        self._reasons = set()
        self._timer = None

    def start(self):
        if self._unsubscribe:
            return
        for source, callback in ((self._sleep_source, self.sleeping), (self._network_source, self.network_changed)):
            try:
                unsubscribe = source(callback)
            except Exception as e:  # noqa: BLE001 - no such signal here (no GLib network monitor, say): the other still works
                log("resume: a signal is not watched:", repr(e))
                continue
            if unsubscribe:
                self._unsubscribe.append(unsubscribe)

    def stop(self):
        for unsubscribe in self._unsubscribe:
            unsubscribe()
        self._unsubscribe = []
        self._drop()
        self._asleep_since = None

    # -- the signals ----------------------------------------------------------------
    def sleeping(self, sleeping):
        """logind's PrepareForSleep."""
        if sleeping:
            self._asleep_since = self._clock()
            self._drop()  # nothing to do while it sleeps
        else:
            if self._asleep_since is not None:
                self._slept = max(0.0, self._clock() - self._asleep_since)
            self._asleep_since = None
            self._signal("resume")

    def network_changed(self, available=True):
        """GNetworkMonitor's network-changed."""
        if self._asleep_since is None and available:
            self._signal("network")

    # -- one action per burst -------------------------------------------------------
    def _signal(self, reason):
        self._reasons.add(reason)
        if self._timer is None:
            self._timer = self._later(self.debounce, self._fire)

    def _drop(self):
        timer, self._timer = self._timer, None
        self._reasons.clear()
        if timer is not None:
            self._cancel(timer)

    def _fire(self):
        reasons, slept = frozenset(self._reasons), self._slept
        self._timer = None
        self._reasons.clear()
        self._slept = 0.0
        if reasons:
            log(f"resume: {'+'.join(sorted(reasons))}" + (f", asleep for {slept:.0f} s" if slept else ""))
            self.on_wake(reasons, slept)
        return False


def drop_sessions(link=None):
    """plus-one-link's sessions with the tablets ended (it makes new ones, where the tablet is found, as a
    channel is asked for): after a long sleep they are of the network before, and a dead one is kept until its
    own timeouts say so. link() makes the client (plusone_link.Link); returns the devices dropped, [] if
    plus-one-link is not there."""
    if link is None:
        try:
            import plusone_link
        except ImportError:
            return []
        link = plusone_link.Link
    dropped = []
    try:
        with link() as connection:
            try:
                reply = connection.rediscover()  # the daemon's own: a plus-one-link of before has none
                return [None] * reply.get("dropped", 0)
            except Exception:  # noqa: BLE001 - "no such request" (LinkError) or not there: the old way below
                pass
            for device in connection.devices():
                if device.get("connected"):
                    connection.disconnect(device["id"])
                    dropped.append(device["id"])
    except Exception as e:  # noqa: BLE001 - not there, or hung up: nothing to drop, and the rest goes on
        log("resume: plus-one-link's sessions not dropped:", repr(e))
    return dropped
