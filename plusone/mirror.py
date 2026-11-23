"""The tablet asks to look at this PC's screen (docs/MIRROR.md).

The tablet opens a channel of the feature "mirror" toward the PC and says {"type": "mirror"}; the PC answers
{"type": "mirror-ack"} and starts the app display with this PC's real screen as its source (appdisplay.py, mirror
mode: no touch, no monitor of its own), or {"type": "refused", "reason": ...} and the channel closes. The feature is
served only while the user allows it (Settings.allow_mirror, off at the start): a PC that does not serve it
answers the tablet's open with an error, which the tablet says as "not allowed on the PC".

Refused: "off" (not allowed), "busy" (the tablet is already a second screen, or shown this one), "other" (not the
tablet in use), "unavailable" (no screen to record).
"""
import json
import threading

from gi.repository import GLib

from . import log

try:
    import plusone_link
except ImportError:  # a Plus One without the link: the tablet cannot ask
    plusone_link = None

FEATURE = "mirror"
ASK_WAIT = 5.0  # seconds a channel waits for the tablet's request, and for the main loop's answer


def decide(allowed, in_use, is_tablet_in_use, has_screen=True):
    """None to go on, or why not (the reason the tablet is told)."""
    if not allowed:
        return "off"
    if not is_tablet_in_use:
        return "other"
    if in_use:
        return "busy"
    if not has_screen:
        return "unavailable"
    return None


class Mirror:
    """Serves the feature while the setting allows it; a request is decided on the main loop."""

    def __init__(self, app):
        self.app = app
        self._link = self._server = None

    @property
    def serving(self):
        return self._server is not None

    def _alive(self):
        thread = getattr(self._server, "thread", None)
        return thread is not None and thread.is_alive()

    def apply(self):
        """The feature served while allowed (and again if plus-one-link restarted: its events' thread returns
        with its socket); not served, and so refused by the link, while not."""
        wanted = plusone_link is not None and self.app.settings.allow_mirror
        if wanted and self._server is not None and not self._alive():
            self.close()
        if wanted and self._server is None:
            try:
                self._link = plusone_link.Link()
                self._server = self._link.serve(FEATURE, self._incoming)
                log("mirror: the tablet may ask to see this screen")
            except Exception as e:  # noqa: BLE001 - the daemon is not there (yet): the next apply() tries again
                self.close()
                log("mirror: not served:", repr(e))
        elif not wanted and self._server is not None:
            self.close()
            log("mirror: no longer served")

    def close(self):
        server, self._server = self._server, None
        link, self._link = self._link, None
        for thing in (server, link):
            if thing is not None:
                try:
                    thing.close()
                except Exception:  # noqa: BLE001
                    pass

    def _incoming(self, channel):
        """From the link's thread."""
        threading.Thread(target=self._handle, args=(channel,), name="plusone-mirror", daemon=True).start()

    def _handle(self, channel):
        try:
            raw = channel.recv(timeout=ASK_WAIT)
            try:
                message = json.loads(raw) if raw else None
            except ValueError:
                message = None
            if not isinstance(message, dict) or message.get("type") != "mirror":
                return
            answer = self._decide_on_main(channel.device)
            if answer is None:
                channel.send(json.dumps({"type": "mirror-ack"}).encode())
            else:
                channel.send(json.dumps({"type": "refused", "reason": answer}).encode())
        except Exception as e:  # noqa: BLE001 - a channel that broke: nothing to answer
            log("mirror: a request was not answered:", repr(e))
        finally:
            try:
                channel.close()
            except Exception:  # noqa: BLE001
                pass

    def _decide_on_main(self, device):
        """The decision (and the start, if it is yes) on the main loop; waited for here."""
        done, result = threading.Event(), []

        def on_main():
            try:
                result.append(self.app.start_mirror(device))
            except Exception as e:  # noqa: BLE001
                log("mirror: not started:", repr(e))
                result.append("unavailable")
            done.set()
            return False

        GLib.idle_add(on_main)
        done.wait(ASK_WAIT)
        return result[0] if result else "unavailable"
