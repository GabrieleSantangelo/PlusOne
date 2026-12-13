# Plus One for Windows (first version)

The tablet's screen, S Pen and fingers for a Windows PC, over the same link
and protocol as on Linux: Plus One's app on the tablet needs nothing new.

Status: a first version. It pairs, finds the tablet, and streams a monitor
to it with the pen and touch coming back as Windows' own pen and touch,
from a window and a tray icon (in Italian or English) or the command line.
The PC's sound plays on the tablet's speakers, and its camera is a webcam
of the PC. Not yet: a virtual monitor of its own, the microphone, signing.

## Build

Rust (rustup, the MSVC toolchain) and Visual Studio's C++ Build Tools with
a Windows SDK (the link's cryptography and OpenH264 are built from source):

```
cd windows
cargo build --release
```

The app is `target\release\plusone-app.exe` (a window and a tray icon:
the second screen on or off, which monitor, quality and frames, touch and
pen, the paired tablets and pairing a new one, starting with Windows). The
command line is `target\release\plusone.exe`.

Closing the window leaves Plus One in the tray; Exit there ends it.

## Use

```
plusone pair 192.168.1.20      pair: on the tablet, Plus One → Pair a new PC; compare the code
plusone tablets                the paired tablets
plusone monitors               the monitors that can be shown
plusone                        the desktop on the tablet (Ctrl+C ends it)
plusone --monitor 1 --fps 30   another monitor, fewer frames
plusone bench                  capture and encoding measured here, no tablet needed
plusone encoders               the GPU's H.264 encoders (PLUSONE_ENCODER=intel, nvidia or software picks)
plusone speakers               the PC's sound on the tablet (plusone --speakers: with the desktop)
```

## The tablet's camera as a webcam

Windows 11's own virtual cameras (MFCreateVirtualCamera): a webcam named
"Plus One (tablet)" is there while Plus One runs, in every program (Teams,
Zoom, the browser, Camera). Its media source is `plusone_vcam.dll` (the
`vcam/` crate), which Windows' Frame Server loads; it must be installed once,
as administrator, where that service can read it:

```
plusone install-camera         (as administrator; the app's "Install the webcam" asks Windows for it)
```

This copies the DLL to `%ProgramFiles%\Plus One` and registers it (HKLM). When
a program starts the webcam, the DLL says so (shared memory) and Plus One
asks the tablet for its camera (as on Linux: H.264 over the link, decoded by
Media Foundation), then writes the pictures for the DLL to hand over;
otherwise the webcam is black. On the tablet, Plus One → For the PC →
Camera must be on.

```
plusone webcam [--back]        the webcam, from the command line
plusone webcams                the webcams programs see
plusone camera --snapshot x.bmp   the tablet's camera received and decoded, no webcam
```

## The tablet's speakers

In the app: For the PC → Speakers (or the tray's Tablet speakers); on the
tablet, Plus One → For the PC → Speakers must be on. The sound is what the
PC's default output plays (WASAPI loopback: no driver), so the PC plays it
too: mute the PC to hear it on the tablet alone. The PC's volume sets the
tablet's. It goes as PCM (1.5 Mbit/s); Opus for weak networks is not done
on Windows yet.

The tablet is found where it was last, else by mDNS on the same network;
`--address IP` says where it is. Identity and pairings are in
`%APPDATA%\Plus One`.

## The tablet as an extended display

Windows makes a monitor only through a display driver (an Indirect Display
Driver). Until Plus One has one of its own, install a virtual display
driver (for example the open-source *Virtual Display Driver*), give it the
tablet's proportions (1920x1200 for a 16:10 tablet), and Plus One shows that
monitor: it prefers one that is not the primary. Without one, the primary
monitor is mirrored.

## How it is made

| Part | Here | On Linux |
|---|---|---|
| Link (sessions, TLS, QUIC, mDNS) | `link/core`, in this process (`link.rs`) | the same crate, as `plus-one-link` |
| Pairing | `pairing.rs` | `plusone/link/link.py` |
| Picture | DXGI Desktop Duplication (`capture.rs`) | Mutter's virtual monitor, PipeWire |
| Encoding | the GPU's through Media Foundation (`mf.rs`: Quick Sync, NVENC, AMF), else OpenH264 (`encode.rs`) | GStreamer: Intel, NVENC, VA-API, x264 |
| Pen and fingers | synthetic pointer injection (`input.rs`) | uhid, Mutter's remote desktop |

`link/core` builds on Windows through `sys/windows.rs`: a channel's message
socket is a connected UDP pair on the loopback (Winsock has no
`SOCK_SEQPACKET`), its end an empty datagram.
