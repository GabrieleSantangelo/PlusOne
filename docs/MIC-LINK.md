# The microphone over the link (microphone, version 2)

The same road as the camera (docs/CAMERA-LINK.md): the tablet's microphone leaves WebRTC
for the link's core, so that one congestion controller holds the rate of everything that
passes. WebRTC stays as the fallback for a tablet or a PC that does not have this.

## Who does what

- The PC asks on the feature's **control channel** (feature `microphone`, opened by the PC
  as now): the request without `sdp`, with `"transport": "link"`.
- The tablet captures (AudioRecord), encodes **Opus** (MediaCodec `audio/opus` encoder,
  48 kHz mono, 20 ms frames, VOIP application) and **opens the media channel itself**,
  toward the PC, class `realtime` (datagrams: a late packet is a lost one, nothing waits):
  feature `mic-media`, channel name = the request's `use`. The PC serves `mic-media`
  (plusone_link `serve`) while its microphone switch is on.
- The PC reorders and decodes (opusdec with packet loss concealment) into the chain it has
  today (noise reduction if "neural", level, pipewiresink into the virtual source).

## Choosing the transport

The tablet advertises feature `microphone` at **version 2** (`Handler.linkVersion`) if it has an
`audio/opus` encoder (`LinkEncoders`); 1 is a tablet of before or one without it. The PC uses the link when `features["microphone"] >= 2` and
`PLUSONE_MICROPHONE` is not `webrtc` (`link` forces it); else WebRTC as today. A request with
`sdp` and no `transport` is answered with WebRTC as before. A session over the link refused
`unavailable` makes the PC's next sessions of that feed go over WebRTC (as for the camera).

## Messages on the control channel (JSON)

PC -> tablet:

    {"type":"microphone","transport":"link","use":"ab12cd34","noise_reduction":false,
     "codecs":["opus"]}

`noise_reduction` is as today's WebRTC request: whether the tablet takes the noise out
(AudioSource VOICE_COMMUNICATION and the platform's NoiseSuppressor/AutomaticGainControl
effects off when false: raw VOICE_RECOGNITION or MIC source). The tablet's checks are the
WebRTC path's (off, permission, stopped, background: `refused` with the same reasons). Then it
opens the media channel and answers:

    {"type":"microphone-link","codec":"opus","rate":48000,"channels":1,"frame_ms":20}

(or `refused` / `unavailable` if the audio source or the encoder fails: the PC tries again).
`ping`/`pong` and `stop` are as ever.

## The media channel

Each message is one Opus packet (one 20 ms frame), no head:

    seq u32 BE | captured i64 BE | opus packet

- `seq` counts from 0 per session, wraps at 2^32; `captured` is the tablet's
  `SystemClock.elapsedRealtimeNanos()` at the start of the frame.
- No packet is sent for silence the encoder drops (DTX off: every 20 ms goes).
- Bitrate: Opus VOIP, CBR-ish 32 kbit/s by default; it follows the core's budget for this PC
  (`{"event":"budget","device":<pc id>,"kbps":N}`, the camera's `Budgets`): target =
  clamp(N * 0.05 kbit/s, 12 kbit/s, 64 kbit/s), changed at most once a second. In-band FEC
  on (the encoder's option, if it takes it) and expected packet loss 10 %.
- Audio is never waited for: if the channel has no room (POLLOUT 0 ms) the packet is dropped.
- The channel's end (the PC closed it) ends the capture.

### PC's receiving policy

- Packets are put in order by `seq` in a small reorder window (at most 3 packets, 60 ms): the
  next one expected is waited for no longer than that; a gap is left to the decoder's packet
  loss concealment (opusdec `plc=true`; with FEC: use-inband-fec=true). A packet older than
  the last played is dropped. A `seq` that jumps far (more than 50) or goes back starts a new
  numbering.
- The buffers' pts are `captured - first captured` (the tablet's own spacing), so that arrival
  jitter does not matter; the sink does not wait (sync=false) and the queue before pipewiresink
  stays leaky (as in the WebRTC chain, MIC_BEHIND).
- No packet for SILENT_FOR (5 s): the session is made again (as now).

## Failure and fallback

- The media channel not open within 5 s: the tablet refuses `unavailable`.
- A PC that does not serve `mic-media` (an older one) never asks with `transport: link`.
