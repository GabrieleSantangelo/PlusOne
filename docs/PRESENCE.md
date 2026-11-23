# Presence: the PC's devices exist only while the tablet answers

The tablet's webcam, microphone and speakers are the PC's own devices
(`plusone/devices.py`). A device the tablet cannot serve would be a lie in
every program's list, so each one is **made when the tablet is known to
answer, and removed when it does not**. Nothing for the user to run: what
needs privilege is done by the package, once, at install.

## The ack

`plusone/presence.py`, `Presence`: one probe channel to the tablet in use,
shared by the three devices. Any feature's control channel of the app answers
`{"type":"ping"}` with `{"type":"pong"}` while no request runs on it (the
app's `Requests`, for every handler); the probe opens the `camera` one over
the link (`channels.connect`, any feature the app serves if there is none; the
link of before if the app has no channels). It sends nothing else.

| | |
|---|---|
| `ACK_EVERY` | 4 s between two pings |
| `ACK_WAIT` | 4 s to wait for each pong |
| `ACK_MISSES` | 2 unanswered pings in a row: the tablet is gone, 8 s after the first |
| `RETRY` | 3 s between attempts to make the channel again, while it is not there |

- **PRESENT** after the first pong.
- **ABSENT** after `ACK_MISSES` misses in a row, or at once when the channel
  errors or closes (the app hung up, plus-one-link went); the channel is then
  closed and made again every `RETRY` seconds. One pong in between starts the
  count again.
- The hysteresis is the point (the display's own watchdog, `appdisplay.py`,
  has the same numbers): a Wi-Fi stall of a few seconds must not take the
  devices from a program that is using them.
- **Wanted** while any of the three switches is on, and a tablet is in use
  (`Devices.apply`): started and stopped with them. Not wanted: no thread, no
  channel, no timer. Wanted: one thread that sleeps between pings.
- The tablet in use changed (`Devices.apply` sees another fingerprint):
  `retarget()` drops the channel, the state goes to ABSENT, and the new tablet
  is probed at once.
- `on_change(present)` is delivered on the GLib main loop (`GLib.idle_add`),
  once per change as the main loop sees it.

The probe's channel is its own: a camera or microphone session opens another
control channel of the same feature, and the app answers pings on each, so a
call in progress is neither disturbed nor counted as the probe's answer.

## The lifecycle of each device

State strings (the window's, `gui.device_status`): `off` (switch off),
`waiting` (switch on, the device not made: the tablet does not answer),
`ready` (made, no program uses it), `in use`, `away` (a program has it and the
tablet is not reachable), and the others as before.

**Webcam** (`Camera`). Switch on: nothing is made. PRESENT: the device is
added through v4l2loopback's control node, the writer pipeline opens it
(black at once, a device with nothing written is not listed), state `ready`.
ABSENT: if no program has it open, the writer is closed and the device
removed (`waiting`); if one does (`Opened` counts the opens by inotify), it
stays and is fed the last picture, then black (the stall behaviour that was
already there), and is removed when the last program lets go. Back PRESENT
meanwhile, it simply stays. Switch off and exit remove it too; if a program
holds it then, it is removed when that program lets go (inotify, nothing
polled), or at the next start. The kernel itself refuses to remove a device
that is open (`EBUSY`), so a removal can never pull one from under a program.

**Microphone and speakers** (`AudioDevice`). Switch on: nothing is loaded.
PRESENT: `pactl load-module module-null-sink` (`unload_stale` first, as
always). ABSENT: the node is unloaded unless a program is linked to it
(`links`, from `pw-link --monitor`), in which case it is unloaded when the last
link goes. The speakers also leave the default output as the PC's own when
they go, and become it again when they come back (`WAS_OUTPUT`).

## The dynamic loopback

`plusone/loopback.py` makes and removes the webcam with the module's control
node (`/dev/v4l2loopback`): `CTL_ADD` (a `struct v4l2_loopback_config` of 72
bytes: card label "Plus One tablet camera", `announce_all_caps` 0, which is
`exclusive_caps` and what Chrome and Discord need, 2 buffers, 64 openers, sizes
2x1 to 8192x8192, next free number; it answers the new device's number),
`CTL_REMOVE` (the number) and `CTL_QUERY`. The numbers and the struct are the
module's (0.15.3), tested byte by byte (`tests/test_loopback.py`).

There is exactly one device: one made by Plus One, never a second of the same
name. A device of that name found at start (a Plus One that did not end
cleanly, or the two of an older package's options) is removed; one that a
program has open is written to instead, and the others go when their readers do.

**The package** (`packaging/build-deb.sh`, `postinst`):

- `/usr/lib/modprobe.d/plus-one-camera.conf`: `options v4l2loopback devices=0`
  (the module accepts 0: it registers the control node and makes no device).
- `/usr/lib/modules-load.d/plus-one-camera.conf`: the module at boot.
- `/usr/lib/udev/rules.d/70-plus-one-v4l2loopback.rules`:
  `KERNEL=="v4l2loopback", SUBSYSTEM=="misc", TAG+="uaccess"`, so the user in
  front of the PC may open the control node (below 73-seat-late, which reads
  `uaccess`). The new `/dev/videoN` is the user's through the usual video4linux
  rule.
- `postinst` loads the module, reloads udev and triggers the control node. A
  module loaded already with an older package's two fixed devices (and no other
  loopback device on the PC) is reloaded with the new options only if nothing
  has a device open; if something does, nothing changes, the options apply at
  the next boot, and Plus One falls back (below) meanwhile.

## The fallback

Without the control node for this user (a Plus One run from source, a package
before this one, the module not loaded with the rule in place yet) the devices
that the module's options made are written to as they are, never created or
removed. They still follow the tablet: their writers are opened only while it
answers, so the first (`exclusive_caps=1`) is listed only then. The log says,
once, `camera: v4l2loopback's control is not available to this user: the
package's udev rule is missing (old package?)`. With no device at all, the
window says the module is not there (`setup`), or that it is loaded with other
settings and applies after a restart (`reload`). No command is ever shown.

A module older than 0.15 (Debian's and Ubuntu's `v4l2loopback-dkms` is 0.12.x) has other
control ioctl numbers and no config struct: `CTL_ADD` fails with `ENOTTY` or `EINVAL`
(`loopback.Unsupported`). `postinst` then writes `/etc/modprobe.d/plus-one-camera.conf`
(the same name as the package's, so it replaces it): `options v4l2loopback devices=1
exclusive_caps=1 card_label="Plus One tablet camera"`, the single static device, which the
app writes to as in the fallback below (never two). The file is written only when
`modinfo -F version v4l2loopback` says a version below 0.15, and taken away again (only if it is
exactly what `postinst` wrote) when the module is 0.15 or newer or not there; `postrm` takes it
away on remove and purge. Without such a device the window says
`The webcam needs v4l2loopback 0.15 or newer` (`setup`), and the log says it once.

## Security note

The udev rule gives the logged-in user the control node `/dev/v4l2loopback`, an ioctl surface of
an out-of-tree kernel module. That is accepted: it is what lets the app make and remove the
webcam without privilege.

## Power note

The ack runs every 4 s (`ACK_EVERY`) while any switch is on and the tablet answers: a small
packet each way. The interval may be lengthened while no program uses a device; that is not done
yet.

## Known limits

- With `exclusive_caps` the device says it is a camera only once something
  writes to it. A program that lists cameras by hotplug event and not
  afterwards (PipeWire's camera portal, as the second always-a-camera device
  of the old two-device options served) may not see a device made this way.
  Programs that open `/dev/video*` themselves (Chrome, Discord, Zoom, OBS) do.
- The probe asks every `ACK_EVERY` seconds while a switch is on and the
  tablet answers, and every `RETRY` while it does not: a local socket and a
  few bytes.
