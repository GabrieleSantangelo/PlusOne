"""Whether the tablet in use ANSWERS (docs/PRESENCE.md): the PC's virtual
devices (webcam, microphone, speakers) exist only while it does.

One probe channel to the tablet: any feature's control channel of the app
answers {"type": "ping"} with {"type": "pong"} whenever no request is running
on it. An ack each ACK_EVERY seconds; PRESENT after the first answer, ABSENT
after ACK_MISSES in a row unanswered for ACK_WAIT seconds each (the display's
own watchdog, appdisplay.py: a stall of a few seconds of the Wi-Fi must not take
the devices away from a program that is using them) or at once when the channel
breaks; then the channel is made again every RETRY seconds while wanted.

Wanted while any of the devices is switched on (want()): nothing runs, no
thread, while none is.
"""
import threading
import time

from gi.repository import GLib

from . import link, log
from .link import channels

ACK_EVERY = 4.0    # seconds between two pings
ACK_WAIT = 4.0     # seconds to wait for each pong
ACK_MISSES = 2     # unanswered pings in a row, and the tablet is gone
RETRY = 3.0        # seconds between attempts to reach the tablet while it is not there
# A tablet away for long (days, on another network) is tried ever more seldom: after RETRY_FAST failed attempts in
# a row the wait doubles each time, to RETRY_MOST seconds. Back to RETRY on any answer, and on nudge() (the PC
# woke, its network changed, the tablet was seen): nothing hammers the radio, and nothing waits long for a tablet
# that came back.
RETRY_FAST = 5
RETRY_MOST = 30.0
# The features whose control channel is asked for the probe, in this order: "camera" is on every
# tablet with this app; the others only if an app of before did not serve it.
FEATURES = ("camera", "microphone", "speakers")

# What the window says of the tablet (docs/CONNECTION.md): answered lately, being looked for (the first
# RETRY_FAST attempts after a start, a nudge or a loss), or not there (the slow attempts of a tablet away).
CONNECTED = "connected"
SEARCHING = "searching"
DISCONNECTED = "disconnected"


class ChannelProbe:
    """The probe over a feature's control channel on the link (channels.ChannelLink)."""

    def __init__(self, channel):
        self.channel = channel

    def ping(self, timeout):
        """True if a pong came within timeout seconds of the ping, False if none did;
        OSError, EOFError or ValueError if the channel is broken."""
        self.channel.send({"type": "ping"})
        deadline = time.monotonic() + timeout
        while True:
            left = deadline - time.monotonic()
            if left <= 0:
                return False
            try:
                message = self.channel.receive(left)
            except TimeoutError:
                return False
            if isinstance(message, dict) and message.get("type") == "pong":
                return True

    def shutdown(self):
        self.channel.shutdown()

    def close(self):
        self.channel.close()


class LinkProbe(ChannelProbe):
    """The probe over the link of before (link.Link), for a tablet whose app has no channels."""

    def ping(self, timeout):
        self.channel.settimeout(timeout)
        try:
            return self.channel.request({"type": "ping"}).get("type") == "pong"
        except TimeoutError:
            return False


class Connector:
    """connect(where) -> a probe, or None: the control channel of the first feature the app
    serves (the one that worked is asked for again; after a break, once more in order: the
    app may have been updated), else the link of before."""

    def __init__(self):
        self.feature = None
        self.sweep = True  # every feature in order, the next time

    def reset(self):
        self.sweep = True

    def __call__(self, where):
        addresses, app_id = where
        features = FEATURES if self.sweep or self.feature is None else (self.feature,)
        for feature in features:
            channel = channels.connect(app_id, feature, quiet=True)  # (nothing in the log every RETRY seconds)
            if channel is not None:
                self.feature, self.sweep = feature, False
                return ChannelProbe(channel)
        if addresses:
            try:
                return LinkProbe(link.connect(addresses, app_id))
            except Exception:  # noqa: BLE001 - not there: ABSENT, and again in RETRY seconds
                pass
        self.sweep = False
        return None


class Presence:
    """present: whether the tablet answered lately. where() -> (addresses, app id) of the
    tablet in use, or None (from the probe's thread). on_change(present) on the GLib main
    loop each time it changes. connect(where) makes the probe (Connector); tests give
    theirs, and the numbers."""

    def __init__(self, where, on_change, connect=None, clock=time.monotonic, every=None, wait=None, misses=None,
                 retry=None, retry_most=None, on_state=None):
        self.where, self.on_change = where, on_change
        self.on_state = on_state  # on_state(state) on the main loop when what state says changes (see below)
        self.failures = 0  # attempts in a row that did not reach the tablet
        self._state_told = None
        self.connect = connect or Connector()
        self.clock = clock
        # (a retry given, as the tests do, is the wait always, unless retry_most says otherwise)
        self._numbers = (every, wait, misses, retry, retry_most if retry_most is not None
                         else (RETRY_MOST if retry is None else retry))
        self.present = False
        self._told = False  # what on_change was last told
        self._wanted = False
        self._epoch = 0  # counts want() and retarget(): what sleeps wakes, what runs ends
        self._probe = None
        self._thread = None
        self._cv = threading.Condition()

    # -- what the caller says -------------------------------------------------------------
    def want(self, wanted):
        """Probe the tablet from now on (True), or no more (False: the thread ends, and what
        was known with it; nobody is told: nothing is left that listens)."""
        with self._cv:
            if wanted == self._wanted:
                return
            self._wanted = wanted
            self._wake()
            self.failures = 0
            if wanted:
                self._thread = threading.Thread(target=self._run, args=(self._epoch,), name="plusone-presence",
                                                daemon=True)
                self._thread.start()
            else:
                self.present = self._told = False
        self._notice()

    @property
    def state(self):
        """CONNECTED while the tablet answers; else SEARCHING for the first RETRY_FAST attempts (a start, a
        nudge, a tablet just lost), DISCONNECTED after (it is still tried, ever more seldom); None while not
        probed: nothing is known."""
        if not self._wanted:
            return None
        if self.present:
            return CONNECTED
        return SEARCHING if self.failures < RETRY_FAST else DISCONNECTED

    def _notice(self):
        """Tells the main loop when state changed (what it is by the time it gets there)."""
        if self.on_state is not None and self.state != self._state_told:
            GLib.idle_add(self._tell_state)

    def _tell_state(self):
        state = self.state
        if state != self._state_told:
            self._state_told = state
            self.on_state(state)
        return False

    def retarget(self):
        """The tablet in use is another: not known to answer until it does."""
        with self._cv:
            if not self._wanted:
                return
            self._wake()
            if self.present:
                self._set(False)  # (the lock is held: _set only tells the main loop)
            self.failures = 0
            self._thread = threading.Thread(target=self._run, args=(self._epoch,), name="plusone-presence",
                                            daemon=True)
            self._thread.start()
        self._notice()

    def nudge(self):
        """The PC woke from suspend, its network changed, or the tablet was seen (resume.py, discovery): the
        probe's channel is of the network before, the wait for the next attempt is over: the tablet is asked
        now, and the waits begin again from RETRY. What is known stays (present) until the attempt says."""
        with self._cv:
            if not self._wanted:
                return
            log("presence: asked again now")
            self._wake()
            self.failures = 0
            self._thread = threading.Thread(target=self._run, args=(self._epoch,), name="plusone-presence",
                                            daemon=True)
            self._thread.start()
        self._notice()

    def stop(self):
        self.want(False)

    def _wake(self):
        """Whatever sleeps or waits on a probe goes on (the lock is held)."""
        self._epoch += 1
        probe, self._probe = self._probe, None
        if probe is not None:
            probe.shutdown()
        self._cv.notify_all()

    # -- the probe's thread ---------------------------------------------------------------
    def _number(self, index, default):
        value = self._numbers[index]
        return default if value is None else value

    def _current(self, epoch):
        return self._wanted and self._epoch == epoch

    def _run(self, epoch):
        reset = getattr(self.connect, "reset", None)
        if reset:
            reset()
        failures = 0
        while True:
            with self._cv:
                if not self._current(epoch):
                    return
            failures = 0 if self._session(epoch) else failures + 1
            with self._cv:
                if self._current(epoch):
                    self.failures = failures
            self._notice()
            if not self._sleep(self.retry_after(failures), epoch):
                return

    def retry_after(self, failures):
        """Seconds to wait after this many attempts in a row that did not reach the tablet."""
        base, most = self._number(3, RETRY), self._number(4, RETRY_MOST)
        return min(most, base * 2 ** max(0, failures - RETRY_FAST))

    def _sleep(self, seconds, epoch):
        """Waits seconds: True if they passed, False if want() or retarget() came meanwhile."""
        deadline = self.clock() + seconds
        with self._cv:
            while self._current(epoch):
                left = deadline - self.clock()
                if left <= 0:
                    return True
                self._cv.wait(left)
        return False

    def _session(self, epoch):
        """One probe channel, until it ends: whether the tablet answered it at all."""
        try:
            where = self.where()
            probe = self.connect(where) if where else None
        except Exception as e:  # noqa: BLE001 - not there
            log("presence: the tablet is not reached:", repr(e))
            probe = None
        if probe is None:
            self._set(False, epoch)
            return False
        with self._cv:
            if not self._current(epoch):
                probe.close()
                return False
            self._probe = probe
        every, wait, misses = self._number(0, ACK_EVERY), self._number(1, ACK_WAIT), self._number(2, ACK_MISSES)
        missed, heard = 0, False
        try:
            while True:
                sent = self.clock()
                try:
                    answered = probe.ping(wait)
                except (OSError, EOFError, ValueError) as e:
                    if self._current_now(epoch):
                        log("presence: the tablet's channel broke:", repr(e))
                        self._set(False, epoch)
                    return heard
                if not self._current_now(epoch):
                    return heard
                if answered:
                    missed, heard = 0, True
                    self._set(True, epoch)
                else:
                    missed += 1
                    if missed >= misses:
                        log(f"presence: the tablet answered no ack in {missed * every:.0f} s")
                        self._set(False, epoch)
                        return heard
                if not self._sleep(sent + every - self.clock(), epoch):
                    return heard
        finally:
            with self._cv:
                if self._probe is probe:
                    self._probe = None
            probe.close()

    def _current_now(self, epoch):
        with self._cv:
            return self._current(epoch)

    def _set(self, present, epoch=None):
        """Tells the main loop if it changed (epoch: not from a probe of before)."""
        if epoch is None:
            changed = present != self.present
            self.present = present
        else:
            with self._cv:
                if not self._current(epoch):
                    return
                changed = present != self.present
                self.present = present
        if changed:
            log("presence: the tablet", "answers" if present else "does not answer")
            GLib.idle_add(self._tell)
        self._notice()

    def _tell(self):
        # What it is by the time the main loop gets to it: a stall that came and went meanwhile is not told.
        present = self.present
        if present != self._told:
            self._told = present
            self.on_change(present)
        return False
