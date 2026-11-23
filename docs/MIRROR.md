# The PC's screen on the tablet (mirror)

A tablet carried away from the PC can show what is still on the PC's main screen. Only to look at.

## Who does what

1. The tablet's main screen has "Show the PC's screen" (a tablet with a PC paired). It opens a channel of the
   feature **`mirror`** toward the PC (class control, name `ask`) and sends `{"type":"mirror"}`.
2. The PC serves `mirror` only while **Settings.allow_mirror** is on ("Let the tablet show this screen", Tablets
   page; **off** until the user turns it on: it shows the PC's screen to whoever holds the tablet). The answer
   (`plusone/mirror.py`) is `{"type":"mirror-ack"}` or `{"type":"refused","reason":R}`; R is `off` (the tablet's
   open fails if it is not served: the tablet says "not allowed"), `other` (not the tablet in use), `busy` (a
   second screen or a mirror runs), `unavailable` (no screen to record).
3. On an ack the PC starts the app display as for a second screen, but with the **real primary monitor** as its
   source (`display.MirrorMonitor`: Mutter's ScreenCast `RecordMonitor`, no RemoteDesktop session: nothing can be
   sent to the PC through it) and `"mirror": true` in the `display` request. The tablet's `DisplayHandler` makes a
   view-only session (`DisplaySession.viewOnly`: its touches and pen are not sent).

## What the picture is

- The monitor (not a virtual one: the primary logical monitor that is not `Meta-*`), scaled to the tablet's
  proportions with borders (`videoscale add-borders`), at most **30 fps** (`appdisplay.MIRROR_FPS`: it is read, not
  worked on; power and Wi-Fi), the same codec negotiation, congestion control and budget as a second screen.
- The cursor is in the picture.

## Safeguards

- Off by default; the switch is the PC's, not the tablet's.
- While it runs, GNOME shows its screen sharing indicator, and Plus One a notification "The tablet is showing this
  screen" with **Stop** (`app.disconnect`).
- The tablet in use only; one session at a time.
- A mirror is **not looked for again** when it is lost (the tablet went away): it is the tablet's to ask
  (`engine.Controller`: `mirroring`).
