"""The second screen's lifecycle, shared by the command line and the GUI:
the desktop in Plus One's app on the tablet in use (appdisplay.py).

Runs on the GLib main loop of whoever owns it (GLib.MainLoop for the CLI,
the GTK application for the GUI); the session reports back on it.
"""
import importlib.util
import threading
import time
from dataclasses import dataclass

from gi.repository import GLib

from . import link, log, media
from .link import Tablets


@dataclass
class Settings:
    bitrate: int = 20000  # kbit/s at 1920x1200, the most: less while the network does not take it
    encoder: str = "auto"
    touch: bool = True
    test_pattern: bool = False  # the command line's --test: a test pattern, no virtual monitor
    # The app (not the engine): keep running without a window and start at
    # login, so the Quick Settings toggle connects at once.
    background: bool = True
    # "Sign on Tablet" in Files and Open With.
    sign_on_tablet: bool = True
    # The tablet's app brought to this PC's version (updates.py).
    update_tablet: bool = True
    # The paired tablet in use (its app's certificate fingerprint, link/tablets.py):
    # the only one that gets the desktop and the PDFs.
    tablet: str | None = None
    # Its camera and microphone as the PC's own (devices.py).
    camera: bool = False
    camera_facing: str = "front"   # or "back"
    camera_quality: str = "720p"   # or "1080p"
    microphone: bool = False
    # Its speakers as one of the PC's sound outputs.
    speakers: bool = False
    # Its noise taken out: "off", "light" (the tablet's libwebrtc) or "neural"
    # (DeepFilterNet's plugin, on this PC: devices.py).
    microphone_noise: str = "neural"
    # The tablet by cable when it is plugged in (docs/LINK.md): plus-one-link
    # asks it to be Plus One's accessory (its file transfer off meanwhile).
    cable: bool = True
    # The saved signatures shared with the tablet's app, both ways (the app
    # chooses too, for each PC). Off: each side keeps its own.
    share_signatures: bool = False
    # The Quick Settings toggle offered once, after the first pairing (gui.py).
    toggle_offered: bool = False
    wifi_latency_asked: bool = False  # told once that the Wi-Fi's power saving delays the tablet (wifi.py)
    # The desktop's size: "auto" (about 1920x1200) or "WxH" at the tablet's
    # proportions; and the tablet's screen, as its app last said.
    app_size: str = "auto"
    app_screen: str | None = None
    # The tablet may ask to look at this PC's screen (docs/MIRROR.md). Off until the user says so here: it
    # shows what is on the PC to whoever holds the tablet.
    allow_mirror: bool = False
    # And to use it from there (touch and the pen onto this PC's screen): a second say, off too.
    mirror_control: bool = False


class State:
    IDLE = "idle"
    CONNECTING = "connecting"  # the app asked to show the desktop
    STREAMING = "streaming"
    ERROR = "error"


def parse_size(text):
    """(width, height) of "WxH", or None ("auto", nothing, nonsense)."""
    try:
        width, height = (int(v) for v in str(text).split("x"))
    except ValueError:
        return None
    return (width, height) if 320 <= width <= 7680 and 240 <= height <= 4320 else None


def why_not(error, name):
    """Why the app did not show the desktop: (English template, args)."""
    if isinstance(error, link.Refused):
        if str(error) == "background":
            return "On {name}, let Plus One display over other apps, or open it", {"name": name}
        return "{name} did not let the desktop show: {reason}", {"name": name, "reason": str(error)}
    if isinstance(error, link.PairingRefused):
        return "{name} no longer knows this PC: pair it again", {"name": name}
    if isinstance(error, link.Incompatible):
        return "Plus One on {name} and on this PC are different versions: update them", {"name": name}
    if isinstance(error, link.NotFound):
        return "{name} is not on the network: open Plus One on it", {"name": name}
    if isinstance(error, OSError):
        return "{name} did not answer: is Plus One open on it?", {"name": name}
    return "{error}", {"error": str(error)}


# A session that was up and lost (the tablet no longer answers its acks, the PC slept, the network changed) is looked
# for again for as long as the user has not stopped it: the tablet may be off for days and come back on another
# network. Each search is one of appdisplay.py (the addresses it had, mDNS, Bluetooth LE); between two, the waits of
# RECONNECT_AFTER: quick at first (a Wi-Fi that is just waking), then ever slower, to RECONNECT_MOST seconds (nothing
# hammers the radio, and a sleeping tablet's days cost one search a minute). A tablet seen on the network, a resume
# from suspend or a change of network (nudge(), resume.py) cut the wait short and begin the waits again. One that
# streams again counts from none. Only what a new try cannot change (the tablet refused, forgot this PC, speaks
# another version) ends it.
RECONNECT_AFTER = (2, 5, 10, 20, 40, 60)  # seconds before the 1st, 2nd... search; the last again and again
RECONNECT_MOST = RECONNECT_AFTER[-1]
# A session that ends this soon after a resume or a change of network (nudge()) was lost to it, whatever the app
# display says (the link's channel closed: "the tablet closed the desktop", the screen sharing ended): looked for
# again, not taken for the user's Back or Stop.
LOST_TO_NUDGE = 30  # seconds
AGAIN_NOT_SOONER = 2  # seconds: a sighting of the tablet while a search began less ago than this changes nothing


def reconnect_after(attempt):
    """Seconds to wait before search number attempt (1, 2...) for a tablet that was lost."""
    return RECONNECT_AFTER[min(max(attempt, 1), len(RECONNECT_AFTER)) - 1]


def transient(error):
    """Whether a try again may succeed where this one failed: the tablet not there, not answering (an OSError:
    NotFound, a timeout, a refused connection), as against one that answered no (Refused, PairingRefused,
    Incompatible: the user has to act)."""
    return isinstance(error, OSError)


class Controller:
    def __init__(self, settings, on_state=None, tablets=None):
        self.settings = settings
        self.on_state = on_state or (lambda state, template, args: None)
        self.tablets = tablets or Tablets(settings)
        self.state = State.IDLE
        self.detail = ("", {})
        self.encoder = None
        self.app_display = None  # appdisplay.AppDisplay, while the app shows the desktop
        self.gated = (False, True)  # seat.py's (closed, active), for the desktop's streamer
        self.mode = None  # (width, height, fps) of the current session
        self.mirroring = False  # the session shows this PC's screen on the tablet (the tablet asked), not a second one
        self._running = False
        # Each start() a new one: an older session's callbacks change nothing.
        self._generation = 0
        self._lock = threading.Lock()
        self._reconnects = 0  # searches for the tablet lost, since it last streamed
        self._reconnecting = False  # a search for the tablet again is waiting its turn
        self._lost = False  # a tablet that streamed was lost: looked for until the user stops it, or it refuses
        self._timer = None  # the GLib source of that wait
        self._nudged_at = None  # when a resume or a change of network was last told (nudge())
        self._began_at = 0.0  # when the search in progress began

    @property
    def running(self):
        return self._running

    # -- state ---------------------------------------------------------------
    def _set_state(self, state, template="", **args):
        """template is an English message (see i18n) formatted with args."""
        self.state, self.detail = state, (template, args)
        log(f"[{state}] {template.format(**args)}")
        self.on_state(state, template, args)

    # -- public --------------------------------------------------------------
    def start(self, _again=False, mirror=False):
        """The user's connect (_again: the search for a tablet lost, on its turn); mirror: the tablet asked to
        see this PC's screen (mirror.py), which ends with the tablet's say and is not looked for again."""
        if self._running:
            return
        if not _again:
            self._cancel_wait()
            self._lost, self._reconnects = False, 0
            self.mirroring = mirror
        tablet = self.tablets.active()
        if tablet is None:
            self._set_state(State.ERROR, "Pair a tablet first")
            return
        # None found yet is no reason to give up: the link's daemon looks
        # too, and the app display looks for a while (a tablet whose Wi-Fi
        # sleeps answers mDNS late).
        targets = self.tablets.targets(tablet)
        if importlib.util.find_spec("cryptography") is None:  # from the sources, without it
            self._set_state(State.ERROR, "Needs python3-cryptography")
            return
        self._start_app(tablet, targets)

    def stop(self, reason="", **args):
        """reason: English template shown with the idle state (see i18n), formatted with args."""
        self._lost = False
        if not self._running:
            if self._reconnecting:  # Stop while it looks for the tablet again
                self._cancel_wait()
                self._reconnects = 0
                with self._lock:
                    self._generation += 1
                self._set_state(State.IDLE, reason, **args)
            return
        self._reconnects = 0
        with self._lock:
            self._running = False
            self._generation += 1
        self._end_app()
        self.mirroring = False
        self._set_state(State.IDLE, reason, **args)

    # -- the desktop in Plus One's app (appdisplay.py) -----------------------------
    def _start_app(self, tablet, targets):
        from .appdisplay import AppDisplay
        s = self.settings
        try:
            self.encoder = media.pick_encoder(s.encoder)
        except (RuntimeError, KeyError) as e:
            self._set_state(State.ERROR, "{error}", error=str(e))
            return
        threading.Thread(target=media.warm_up, args=(self.encoder,), daemon=True).start()
        with self._lock:
            self._running = True
            self._generation += 1
        size = parse_size(s.app_size) or (None, None)  # None: chosen once the tablet says its screen
        mode = (*size, 60)
        self._began_at = time.monotonic()
        if self.mirroring:
            self._set_state(State.CONNECTING, "Showing this screen on {name}…", name=tablet.name)
        elif not self._lost:
            self._set_state(State.CONNECTING, "Opening the desktop on {name}…", name=tablet.name)
        elif (self.state, self.detail) != (State.CONNECTING, ("Looking for {name} again…", {"name": tablet.name})):
            self._set_state(State.CONNECTING, "Looking for {name} again…", name=tablet.name)  # (not said each try)
        generation = self._generation

        def started(mode, screen=None):
            if generation == self._generation:
                self._reconnects = 0
                self._lost = False
                self.mode = mode
                if screen and not self.mirroring:
                    self.tablets.screen_seen(screen)  # the window offers its sizes
                if self.mirroring:
                    self._set_state(State.STREAMING, "{name} is showing this screen", name=tablet.name)
                else:
                    self._set_state(State.STREAMING, "{name} · {width}×{height} @ {fps} Hz",
                                    name=tablet.name, width=mode[0], height=mode[1], fps=mode[2])

        def paused(paused):
            if generation != self._generation or self.state != State.STREAMING:
                return
            if paused:
                self._set_state(State.STREAMING, "{name}: paused while Plus One is not on its screen",
                                name=tablet.name)
            else:
                started(self.mode)

        def ended(error, was_started):
            if generation != self._generation:
                return
            self.app_display = None
            self.mode = None
            if self.mirroring:
                # The tablet's own session: not looked for again (it went away with the tablet, or was closed
                # there: it asks again when it wants to see).
                log("app display: the mirror ended:", repr(error) if error else "")
                self.mirroring = False
                self.stop("The tablet stopped showing this screen" if error is None or isinstance(error, EOFError)
                          or transient(error) else "The mirror stopped: {error}", error=str(error))
            elif was_started:
                log("app display: ended:", repr(error) if error else "")
                if transient(error) or self._near_a_nudge():
                    # The tablet is off, asleep or moved, or the PC slept or changed networks and the session
                    # went with it (however the display says it ended): looked for again.
                    self._look_again(tablet)
                elif error is None or isinstance(error, EOFError):
                    self.stop("The tablet closed the desktop")  # Back or Stop there
                else:
                    self.stop("The desktop stopped: {error}", error=str(error))
            else:
                log("app display: not shown:", repr(error))
                if self._lost and transient(error):
                    self._look_again(tablet)  # not there yet: not given up, only waited for
                    return
                self._lost = False
                with self._lock:
                    self._running = False
                    self._generation += 1
                template, args = why_not(error, tablet.name)
                self._set_state(State.ERROR, template, **args)

        self.app_display = AppDisplay(targets, tablet.app_id, mode, s.bitrate, self.encoder, touch=s.touch,
                                      test=s.test_pattern, on_started=started, on_ended=ended, on_paused=paused,
                                      find=lambda: self.tablets.targets(tablet),
                                      patient=not self._lost or self._reconnects <= 1, mirror=self.mirroring,
                                      mirror_control=s.mirror_control)
        self.app_display.gate(*self.gated)
        self.app_display.start()

    def gate(self, closed, active=True):
        """On the main loop: the desktop may not be touched now, or may
        again (seat.py)."""
        self.gated = (closed, active)
        if self.app_display is not None:
            self.app_display.gate(closed, active)

    def _near_a_nudge(self):
        return self._nudged_at is not None and time.monotonic() - self._nudged_at < LOST_TO_NUDGE

    def _look_again(self, tablet):
        """The session was up and is lost (or a search for it found nothing): the tablet looked for again after
        reconnect_after() seconds (its address may have changed: the search tries mDNS and Bluetooth LE), unless
        the user stops it meanwhile."""
        self._reconnects += 1
        delay = reconnect_after(self._reconnects)
        with self._lock:
            self._running = False
            self._generation += 1
            token = self._generation
        self._reconnecting = True
        self._lost = True
        log(f"app display: the tablet is lost; looking for it again in {delay} s (search {self._reconnects})")
        self._set_state(State.CONNECTING, "Looking for {name} again…", name=tablet.name)

        def again():
            if token == self._generation and self._reconnecting and not self._running:
                self._reconnecting = False
                self._timer = None
                self.start(_again=True)
            return False

        self._timer = GLib.timeout_add_seconds(delay, again)

    def _cancel_wait(self):
        """The wait for the next search is over (a search now, or none): its timer goes."""
        timer, self._timer = self._timer, None
        self._reconnecting = False
        if timer:
            GLib.source_remove(timer)

    def nudge(self, why=""):
        """On the main loop: the PC woke from suspend, or its network changed (resume.py): where the tablet was
        is no longer known to be where it is. A tablet lost is looked for now, the waits begun again (a search in
        progress began on the network of before: begun anew); one that streams is left to its acks, but a session
        that ends within LOST_TO_NUDGE seconds is taken as lost to it."""
        self._nudged_at = time.monotonic()
        if self._reconnecting:
            log(f"app display: {why or 'a nudge'}: the tablet is looked for now")
            self._cancel_wait()
            self._reconnects = 0
            self.start(_again=True)
        elif self._lost and self._running and self.state == State.CONNECTING:
            log(f"app display: {why or 'a nudge'}: the search begins anew")
            self._end_app()
            with self._lock:
                self._running = False
                self._generation += 1
            self._reconnects = 0
            self.start(_again=True)

    def sighted(self):
        """On the main loop: the tablet's app is on the network (discovery.py says so): a search waiting for its
        turn goes now, unless one began a moment ago."""
        if self._reconnecting and time.monotonic() - self._began_at >= AGAIN_NOT_SOONER:
            log("app display: the tablet is on the network: looked for now")
            self._cancel_wait()
            self._reconnects = 0
            self.start(_again=True)

    def _end_app(self):
        if self.app_display is not None:
            self.app_display.stop()
            self.app_display = None
            self.mode = None
