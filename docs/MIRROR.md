# The PC's screen on the tablet (mirror)

A tablet carried away from the PC can show what is still on the PC's main screen: to look at, to zoom into, and, if
the user allowed it on the PC, to use.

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

- The pictures have the **tablet's proportions**, 2560 px on the longest side (`appdisplay.mirror_frame`), at most
  **30 fps** (`MIRROR_FPS`), a bitrate cap for a screen that stands still (`MIRROR_KBPS`), the codec negotiation,
  congestion control and budget of a second screen. The monitor (the primary logical one that is not `Meta-*`) is
  shown in them with black borders where it is not as tall (a 21:9 monitor on a 16:10 tablet).
- **Zoomed in, the PC sends only the part that is seen**, at the same size: the bandwidth does not grow with the zoom
  and the detail is the monitor's own (`videobox` in the capture chain). The `display` request carries
  `monitor_width`, `monitor_height` and `control`.
- The cursor is in the picture.

### The part shown (ROI)

- Tablet -> PC, `ROI` (kind 7) on the media channel: `x, y, w, w` as signed 16 bits, 16384 for the monitor's whole
  width or height; the top left of the part and its width (its height follows from the pictures' proportions). Sent
  about 120 ms after the view settles, again every 700 ms up to five times until the pictures are of it.
- PC -> tablet, `ROI_ACK` (kind 8): the frame number from which the pictures are of the part (the frame at which the
  PC set it: the cut is made on the frame's buffer itself, in a pad probe), and the part really cut (even pixels; a
  part taller than the monitor is centred on it). It goes with five frames in a row (a datagram may be lost).
- The tablet draws its view from the pictures it has, scaled and moved at once as the fingers go; when the decoder
  shows the ack's frame (the decoder's presentation time is the frame number) the pictures are of the part and the
  drawing is exact: sharp, at the same place on the screen (`DisplayActivity.Letterbox`).
- Touch and the pen are told in the pictures' coordinates (0..65535 of the screen); the PC puts them in the part
  shown (`Viewport`) and never outside the monitor.

## On the tablet: zoom, move, touch

- **Move and zoom** (the start of each mirror): pinch to zoom (1 to 6 times the monitor's width), drag to move,
  double tap to zoom in on the point and again to be whole (`DisplayActivity.Letterbox`). Nothing goes to the PC
  but the part to send.
- **Touch**, in the small bar over the picture (bottom right: "Move and zoom", "Touch", "Fit"): what is touched
  goes to the PC as for a second screen (fingers as a touchpad, the pen), through the zoom (`DisplaySession.sendsInput`).
  The bar shows "Touch" only where the PC allows it.
- On the PC, touch needs a second switch, **Settings.mirror_control** ("…and let it use it", off): then the mirror is
  a RemoteDesktop session with the ScreenCast one (`display.ControlledMirror`); else a ScreenCast one alone, from
  which nothing can be sent. The input is told in the monitor's logical pixels (`Input(..., scale=1)`).

## Safeguards

- Off by default (two switches, the second for touch); they are the PC's, not the tablet's.
- While it runs, GNOME shows its screen sharing indicator, and Plus One a notification "The tablet is showing this
  screen" with **Stop** (`app.disconnect`).
- The tablet in use only; one session at a time.
- A mirror is **not looked for again** when it is lost (the tablet went away): it is the tablet's to ask
  (`engine.Controller`: `mirroring`).
