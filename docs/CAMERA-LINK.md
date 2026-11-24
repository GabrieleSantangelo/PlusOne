# The camera over the link (camera, version 2)

The tablet's camera leaves WebRTC for the link's core, as docs/LINK.md planned:
one controller (`cc.rs`) holds the rate for everything on a path, the video is
a Video channel's groups on QUIC streams (a lost key frame is sent again, a late
group is given up), and the encoder follows the budget. WebRTC stays as the
fallback for a tablet or a PC that does not have this.

## Who does what

- The PC asks, on the feature's **control channel** (feature `camera`, opened by
  the PC as now): the same request as WebRTC's, without `sdp`, with
  `"transport": "link"`.
- The tablet captures (Camera2), encodes (MediaCodec, hardware: H.265 or H.264, see
  "The codec") and **opens
  the media channel itself**, toward the PC, class `video`:
  feature `camera-media`, channel name = the request's `use` (8 hex digits).
  The PC serves `camera-media` (plusone_link `serve`) while its webcam switch is on.
  The tablet's end is the one that sends groups (`send_in_group`'s head, below).
- The PC reads the pieces (its end is Realtime: the link takes the heads off),
  puts frames together, decodes (GStreamer) into the same chain as the WebRTC
  one (v4l2loopback), and asks for key frames on the control channel.

## Choosing the transport

The tablet advertises feature `camera` at **version 2** (`Handler.linkVersion`);
version 1 is a tablet of before, or a tablet with no AVC or HEVC encoder in `MediaCodecList`
(`LinkEncoders`, looked up once). The PC (`devices.py`) uses the link when
`devices()[i]["features"]["camera"] >= 2` and `PLUSONE_CAMERA` is not `webrtc`;
else WebRTC as today. `PLUSONE_CAMERA=link` on the PC forces the link (tests).
A tablet at version 2 that gets a request with `sdp` and no `transport` answers
WebRTC as before. A session over the link that the tablet refuses `unavailable`
(it advertises the feature and cannot serve it) makes the PC's next sessions of that
feed go over WebRTC, until the tablet in use is another or the feed is started again.

## Messages on the control channel (JSON, as now)

PC -> tablet:

    {"type":"camera","transport":"link","use":"ab12cd34","facing":"front",
     "width":1920,"height":1080,"fps":30,"bitrate":5000000,"codecs":["hevc","h264"]}

`codecs` is what this PC can decode, in its order of preference (see "The codec").

The tablet's checks are the WebRTC path's (off, permission, stopped, background:
`refused` with the same reasons). Then it opens the media channel and answers:

    {"type":"camera-link","codec":"hevc","width":1920,"height":1080,"fps":30,"rotation":90}

`codec` is the one the tablet really uses ("hevc" or "h264"; missing means "h264"):
one of the request's `codecs`. The PC fails the session (and makes it again) on an
answer with a codec it did not offer, or an unknown one.

`rotation` (0, 90, 180 or 270) is the degrees clockwise the PC turns the decoded
picture to make it upright (the camera's sensor orientation and the tablet's
display rotation, as libwebrtc's Camera2 session computes it); no mirroring.

If the camera or the encoder fails it answers `refused` / `unavailable` (the PC tries
again, as with WebRTC). While the session lasts the PC may send:

    {"type":"keyframe"}      a key frame now (the decoder lost sync, or the picture stalled)
    {"type":"stop"} / ack    as now (ChannelLink.hold answers ack)

`keyframe` asked again while a key frame is on its way is a no-op (the tablet
makes at most one per KEYFRAME_MIN_MS = 300 ms).

## The codec

PC and tablet agree it, so that H.265 is used when both have it and H.264 otherwise:

- The PC lists in `codecs` what it can decode, best first: `"hevc"` when it has an
  H.265 decoder (VA-API `vah265dec` on the GPU, or `avdec_h265`), and `"h264"` always.
  `PLUSONE_CODEC=h264` on the PC offers only `["h264"]` (as the display's does).
  A request without `codecs` is a PC of before: H.264.
- The tablet picks **the first of the PC's offers that it can encode**, encodes with it
  and answers with the one it really uses. If none of the offers is one it can encode
  it answers `h264` (`CameraCodecs.choose`: every tablet has an H.264 encoder); a PC that
  did not offer it fails the session (it answers a codec it did not ask for), and asks again.
- The PC builds its decode chain when it has the answer, as the codec is known only
  then. The channel may open before the answer arrives: the PC keeps the first
  frames (30 at most) and decodes them once the chain is up.

## The media channel

Each message is one **piece** of a frame, written with the Video head the core
takes off (docs/LINK.md, `session/grouped.rs`):

    head (5 bytes, taken off by the link):  flags u8 (IN_GROUP=1, LAST=2, KEY=4) | group u32 BE
    piece header (17 bytes, big-endian):    flags u8 (bit 0: key frame) | frame u32 | index u16 | count u16 | captured i64
    data:                                   at most PIECE = 1200 bytes of Annex B (of the answer's codec)

- The group is the frame number (`frame`, from 0, wraps at 2^32). KEY in the
  head is the key frame's; LAST on the frame's last piece (index == count-1).
- `captured`: the tablet's `SystemClock.elapsedRealtimeNanos()` at capture.
- A key frame's data starts with the codec's parameter sets (Annex B, start codes:
  H.264 SPS/PPS; H.265 VPS/SPS/PPS before each IDR), then the IDR: every key frame is
  whole by itself. Frames are access units of the answer's codec.
- No B-frames, no audio. Resolution and fps are the request's; the encoder's
  bitrate follows the budget (below), never above the request's `bitrate`.

### Tablet's sending policy

- A frame whose first piece finds the channel not writable (POLLOUT, 0 ms) is
  **dropped** (not waited for) and a key frame is made for the next: a P frame
  missing breaks everything after it, and a late picture is worse than none.
- After any drop (here, or the encoder's) the next frame sent is a key frame.
- Bitrate: from the core's `budget` events for this PC (`{"event":"budget",
  "device":<pc id>,"kbps":N}`): target = clamp(0.8 * N kbit/s, MIN 300 kbit/s,
  the request's bitrate), set with `MediaCodec.setParameters` (PARAMETER_KEY_VIDEO_BITRATE),
  at most twice a second, never raised more than 25 % at a time.
- The channel's end (the PC closed it) ends the capture.

### PC's receiving policy

- Each frame is a QUIC stream of its own: a lost packet is sent again while the
  next frames are delivered first. So several frames are in progress (at most
  `MAX_HELD` = 8), a frame is whole when its `count` pieces came, and frames are
  decoded **in the order of their numbers**: a whole frame behind an incomplete
  one is held, not dropped. A piece of a frame already decoded or given up is
  late and dropped, as is a piece sent twice.
- The missing frame(s) are given up when a held frame has waited `GRACE` = 0.25 s
  since it was whole, when more than `MAX_HELD` frames are pending, or when a
  number jumps more than `MAX_HELD` ahead (the link gave up groups). Then the
  frames after the gap are not decoded until a key frame, and
  `{"type":"keyframe"}` is sent (at most one each 300 ms, again after 1 s if it
  does not come, besides the existing growing wait of the picture's watchdog).
  A whole key frame resyncs at once: older frames still incomplete are of no use
  and are given up, the key frame and what follows are decoded.
- **The picture's delay is bounded**, whatever grows it (the decoder or the reader starved by a PC under load, a
  burst after a stall): a frame later than the freshest ones lately by more than `LAG_MAX` (0.5 s: its age by the
  tablet's boot clock against this PC's, less the least seen in the last 20 s), or more than `FLIGHT_MAX` (10) frames
  in the decoder, and frames are dropped until a key frame (asked for), taken only if no older than `LAG_OK`
  (0.25 s). The picture waits (the last one stays) and comes back live, not seconds late.
- Until the first key frame nothing is decoded. The webcam keeps showing the last
  picture while frames are missing (`FREEZE_MAX`), as it does now.
- The decoder is the answer's codec's (H.264: `h264_decoder()`'s or the GPU's; H.265:
  the GPU's `vah265dec` or `avdec_h265`), then a rotation element for the answer's `rotation`
  (none for 0), in front of the same `videoconvert ! videoscale ! videorate !
  caps ! appsink` as WebRTC's chain.

## Failure and fallback

- If the media channel does not open within 5 s the tablet refuses `unavailable`.
- If no frame comes within SILENT_FOR (5 s) the PC ends the session and makes
  it again (as now).
- If the link session has no QUIC (a TCP path), the Video channel's messages are
  Realtime ones: the same pieces, lost ones included: the receiving policy above
  covers it.
