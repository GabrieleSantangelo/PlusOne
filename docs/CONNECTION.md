# What each side says of the other: connected, searching, not connected

The PC's window and the tablet's main screen say the same three things about
the other one, from acks, not from what was last configured.

| State | PC (`presence.Presence.state`, `App.connection()`) | Tablet (`link/Connection.kt`, `LinkStatus.connection()`) |
|---|---|---|
| **Connected** | the probe's last ack was answered (`presence.py`), or the second screen runs | a session with a path in use or a reserve that the core heard lately |
| **Searching** | the first `RETRY_FAST` (5) attempts after a start, a nudge (wake, network change, the user's button) or a loss, or the second screen's own search | a session waiting for a path or with every path suspect; or no session within `SEARCH_MS` (30 s) of the service's start, a re-arm, or a lost session |
| **Not connected** | the slow attempts of a tablet away (every 30 s at most): said as "Not connected", still tried | no session and no search going on |

Nothing is shown for a tablet not paired (the tablet's pairing card as ever) or,
on the PC, when no window is open and no device is on: **the probe runs only while
a window shows it** (`Devices.watch`, the window's map/unmap) or a device is on.
Nothing polls while nobody looks.

The PC's ack is `presence.py`'s ping every 4 s (docs/PRESENCE.md); the tablet's is the
core's own (a path silent for a few seconds is suspect). A PC that is idle and whose
window is closed has no session open (the core closes idle sessions), so the tablet
says "Not connected" then, with the words "connects by itself when the PC looks for this
tablet or needs it".

## Feedback

- PC: the sidebar card has an icon (tick, spinner, crossed link) and the words
  ("Connected · Wi-Fi", "Looking for the tablet…", "Not connected"); the second-screen
  page repeats it while idle.
- Tablet: the main card (connected: path's icon and "via Wi-Fi"; searching: the arrows;
  not connected: a crossed link) and the quiet notification's text.

## By hand

- PC: a refresh button in the sidebar card (while not connected), and on the Tablets page
  "Look for the tablet now" and, where the link is a user service (not the Flatpak),
  "Restart the link" (`systemctl --user restart plus-one-link`).
- Tablet: "Look for the PC now" (re-arm at once: kick, addresses, mDNS, BLE) and
  "Restart the service" (the foreground service stops and starts again).
