//! The tablet's camera over the link, as plusone/camlink.py takes it on
//! Linux (docs/CAMERA-LINK.md), the same messages, so the tablet's app needs
//! nothing new:
//!
//! - "camera/control" (control): {"type": "camera", "transport": "link",
//!   "use", "facing", "width", "height", "fps", "bitrate", "codecs"}, and
//!   the app's answer {"type": "camera-link", "codec", "width", "height",
//!   "fps", "rotation"} (or "refused"); {"type": "keyframe"} when one is
//!   wanted;
//! - "camera-media/<use>": a Video channel the tablet opens toward this PC
//!   (served here), each message a piece of a frame: `flags frame index
//!   count captured` (!BIHHq) and Annex B H.264.
//!
//! The pieces are put together (Assembler, camlink.py's FrameAssembler),
//! decoded by Media Foundation's H.264 decoder (Decoder) and turned upright
//! and fitted to the size asked for (fit), as NV12: what the virtual camera
//! shows.

use crate::speakers::Problem;
use plusone_link::{Channel, Class, Node, Session};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::mem::ManuallyDrop;
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED};

pub const FEATURE: &str = "camera-media";
const KEY: u8 = 1;
const PIECE: usize = 1 + 4 + 2 + 2 + 8;
const GRACE: Duration = Duration::from_millis(250);
const MAX_HELD: usize = 8;
const MAX_COUNT: u16 = 4096;
const MAX_DATA: usize = 1380;
const MAX_AHEAD: i64 = 65536;
const MAX_BYTES: usize = 24_000_000;
const ASK_MIN: Duration = Duration::from_millis(300);
const ASK_AGAIN: Duration = Duration::from_secs(1);
/// Nothing from the tablet this long: the session is made again (devices.py SILENT_FOR).
const SILENT_FOR: Duration = Duration::from_secs(5);
const CHANNEL_WAIT: Duration = Duration::from_secs(5);

/// A frame put together: an access unit.
pub struct Frame {
    pub number: u32,
    pub key: bool,
    pub captured: i64,
    pub data: Vec<u8>,
}

fn ahead(number: u32, than: u32) -> i64 {
    number.wrapping_sub(than) as i32 as i64
}

struct Pending {
    count: u16,
    key: bool,
    captured: i64,
    pieces: BTreeMap<u16, Vec<u8>>,
    whole_at: Option<Instant>,
}

/// Pieces in, the frames to decode out, by camlink.py's FrameAssembler's
/// policy: frames in the order of their numbers, a whole one held for an
/// older incomplete one for GRACE, then that one given up and a key frame
/// wanted; a whole key frame resyncs at once.
#[derive(Default)]
pub struct Assembler {
    next: Option<u32>,
    pending: HashMap<u32, Pending>,
    bytes: usize,
    pub synced: bool,
    pub needs_keyframe: bool,
    pub pieces: u64,
    pub frames: u64,
    pub given_up: u64,
    pub malformed: u64,
}

impl Assembler {
    pub fn holding(&self) -> bool {
        self.pending.values().any(|p| p.whole_at.is_some())
    }

    pub fn push(&mut self, message: &[u8], now: Instant) -> Vec<Frame> {
        if message.len() < PIECE {
            self.malformed += 1;
            return self.tick(now);
        }
        let flags = message[0];
        let number = u32::from_be_bytes(message[1..5].try_into().unwrap());
        let index = u16::from_be_bytes(message[5..7].try_into().unwrap());
        let count = u16::from_be_bytes(message[7..9].try_into().unwrap());
        let captured = i64::from_be_bytes(message[9..17].try_into().unwrap());
        if count == 0 || index >= count || count > MAX_COUNT || message.len() - PIECE > MAX_DATA
            || self.next.is_some_and(|n| ahead(number, n) > MAX_AHEAD) {
            self.malformed += 1;
            return self.tick(now);
        }
        let next = *self.next.get_or_insert(number);
        let gap = ahead(number, next);
        if gap < 0 {
            return self.tick(now);
        }
        if gap > MAX_HELD as i64 {
            self.give_up(number);
        }
        let entry = self.pending.entry(number).or_insert_with(|| Pending {
            count, key: false, captured, pieces: BTreeMap::new(), whole_at: None,
        });
        if count != entry.count {
            self.malformed += 1;
        } else if let std::collections::btree_map::Entry::Vacant(slot) = entry.pieces.entry(index) {
            slot.insert(message[PIECE..].to_vec());
            self.bytes += message.len() - PIECE;
            entry.key |= flags & KEY != 0;
            self.pieces += 1;
            if entry.pieces.len() == count as usize {
                entry.whole_at = Some(now);
                self.frames += 1;
            }
            while self.bytes > MAX_BYTES && !self.pending.is_empty() {
                let next = self.next.unwrap();
                let oldest = *self.pending.keys().min_by_key(|n| ahead(**n, next)).unwrap();
                self.give_up(oldest.wrapping_add(1));
            }
        }
        self.tick(now)
    }

    pub fn tick(&mut self, now: Instant) -> Vec<Frame> {
        let mut out = Vec::new();
        loop {
            let Some(next) = self.next else { return out };
            if self.pending.get(&next).is_some_and(|p| p.whole_at.is_some()) {
                let entry = self.pending.remove(&next).unwrap();
                let size: usize = entry.pieces.values().map(Vec::len).sum();
                self.bytes -= size;
                let mut data = Vec::with_capacity(size);
                for piece in entry.pieces.values() {
                    data.extend_from_slice(piece);
                }
                self.next = Some(next.wrapping_add(1));
                if entry.key {
                    self.synced = true;
                    self.needs_keyframe = false;
                    out.push(Frame { number: next, key: true, captured: entry.captured, data });
                } else if self.synced {
                    out.push(Frame { number: next, key: false, captured: entry.captured, data });
                } else {
                    self.needs_keyframe = true;
                }
                continue;
            }
            let mut held: Vec<u32> = self.pending.iter().filter(|(_, p)| p.whole_at.is_some()).map(|(n, _)| *n).collect();
            held.sort_by_key(|n| ahead(*n, next));
            if let Some(first) = held.first().copied() {
                if let Some(key) = held.iter().copied().find(|n| self.pending[n].key) {
                    self.give_up(key);
                } else if self.pending.len() > MAX_HELD
                    || held.iter().any(|n| now.duration_since(self.pending[n].whole_at.unwrap()) > GRACE) {
                    self.give_up(first);
                } else {
                    return out;
                }
            } else if self.pending.len() > MAX_HELD {
                let last = *self.pending.keys().max_by_key(|n| ahead(**n, next)).unwrap();
                self.give_up(last);
            } else {
                return out;
            }
        }
    }

    fn give_up(&mut self, target: u32) {
        let Some(next) = self.next else { return };
        let span = ahead(target, next);
        let before: Vec<u32> = self.pending.keys().copied().filter(|n| ahead(*n, next) < span).collect();
        let mut whole = 0;
        for n in before {
            let entry = self.pending.remove(&n).unwrap();
            self.bytes -= entry.pieces.values().map(Vec::len).sum::<usize>();
            whole += entry.whole_at.is_some() as i64;
        }
        self.given_up += (span - whole).max(0) as u64;
        self.next = Some(target);
        self.synced = false;
        self.needs_keyframe = true;
    }
}

/// A picture in NV12: the Y plane, then U and V interleaved at half size.
#[derive(Clone)]
pub struct Nv12 {
    pub width: usize,
    pub height: usize,
    pub data: Vec<u8>,
}

impl Nv12 {
    pub fn black(width: usize, height: usize) -> Nv12 {
        let mut data = vec![16u8; width * height];
        data.resize(width * height * 3 / 2, 128);
        Nv12 { width, height, data }
    }
}

fn hr(context: &str) -> impl Fn(windows::core::Error) -> String + '_ {
    move |e| format!("{context}: {e}")
}

/// Media Foundation's own H.264 decoder (every Windows has it; it uses the
/// GPU by itself where it can), NV12 out.
pub struct Decoder {
    transform: IMFTransform,
    size: (usize, usize),
    stride: usize,
    shown: (usize, usize, usize, usize),
    output_size: u32,
    provides_samples: bool,
}

unsafe impl Send for Decoder {}

impl Decoder {
    pub fn new() -> Result<Decoder, String> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(MF_VERSION, MFSTARTUP_FULL).map_err(hr("MFStartup"))?;
            let transform: IMFTransform =
                CoCreateInstance(&CLSID_MSH264DecoderMFT, None, CLSCTX_INPROC_SERVER).map_err(hr("H.264 decoder"))?;
            if let Ok(attributes) = transform.GetAttributes() {
                let _ = attributes.SetUINT32(&MF_LOW_LATENCY, 1);
            }
            let input = MFCreateMediaType().map_err(hr("type"))?;
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).map_err(hr("type"))?;
            input.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264).map_err(hr("type"))?;
            input.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32).map_err(hr("type"))?;
            transform.SetInputType(0, &input, 0).map_err(hr("SetInputType"))?;
            let mut decoder = Decoder { transform, size: (0, 0), stride: 0, shown: (0, 0, 0, 0), output_size: 0, provides_samples: false };
            decoder.output_type()?;
            decoder.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0).map_err(hr("begin"))?;
            decoder.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0).map_err(hr("start"))?;
            Ok(decoder)
        }
    }

    /// NV12 out, and what it says of the picture's size.
    fn output_type(&mut self) -> Result<(), String> {
        unsafe {
            let mut i = 0;
            let chosen = loop {
                let t = self.transform.GetOutputAvailableType(0, i).map_err(hr("no NV12 out"))?;
                if t.GetGUID(&MF_MT_SUBTYPE).ok() == Some(MFVideoFormat_NV12) {
                    break t;
                }
                i += 1;
            };
            self.transform.SetOutputType(0, &chosen, 0).map_err(hr("SetOutputType"))?;
            let size = chosen.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0);
            self.size = ((size >> 32) as usize, (size & 0xffff_ffff) as usize);
            self.stride = chosen.GetUINT32(&MF_MT_DEFAULT_STRIDE).map(|s| (s as i32).unsigned_abs() as usize).unwrap_or(self.size.0).max(self.size.0);
            self.shown = (0, 0, self.size.0, self.size.1);
            let mut area = [0u8; 16];
            if chosen.GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, &mut area, None).is_ok() {
                let x = i16::from_le_bytes([area[2], area[3]]).max(0) as usize;
                let y = i16::from_le_bytes([area[6], area[7]]).max(0) as usize;
                let w = u32::from_le_bytes(area[8..12].try_into().unwrap()) as usize;
                let h = u32::from_le_bytes(area[12..16].try_into().unwrap()) as usize;
                if w > 0 && h > 0 && x + w <= self.size.0 && y + h <= self.size.1 {
                    self.shown = (x, y, w, h);
                }
            }
            let info = self.transform.GetOutputStreamInfo(0).map_err(hr("GetOutputStreamInfo"))?;
            self.output_size = info.cbSize.max((self.stride * self.size.1 * 3 / 2) as u32);
            self.provides_samples = info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;
            Ok(())
        }
    }

    /// One access unit in, the pictures decoded by then out (mostly one).
    pub fn decode(&mut self, data: &[u8], captured: i64) -> Result<Vec<Nv12>, String> {
        let mut out = Vec::new();
        unsafe {
            let buffer = MFCreateMemoryBuffer(data.len() as u32).map_err(hr("MFCreateMemoryBuffer"))?;
            let mut at = std::ptr::null_mut();
            buffer.Lock(&mut at, None, None).map_err(hr("Lock"))?;
            std::ptr::copy_nonoverlapping(data.as_ptr(), at, data.len());
            let _ = buffer.Unlock();
            buffer.SetCurrentLength(data.len() as u32).map_err(hr("SetCurrentLength"))?;
            let sample = MFCreateSample().map_err(hr("MFCreateSample"))?;
            sample.AddBuffer(&buffer).map_err(hr("AddBuffer"))?;
            let _ = sample.SetSampleTime(captured / 100);
            loop {
                match self.transform.ProcessInput(0, &sample, 0) {
                    Ok(()) => break,
                    Err(e) if e.code() == MF_E_NOTACCEPTING => {
                        if !self.output(&mut out)? {
                            return Err("the decoder takes nothing and gives nothing".into());
                        }
                    }
                    Err(e) => return Err(format!("ProcessInput: {e}")),
                }
            }
            while self.output(&mut out)? {}
        }
        Ok(out)
    }

    /// A picture out if there is one: whether to ask again.
    fn output(&mut self, out: &mut Vec<Nv12>) -> Result<bool, String> {
        unsafe {
            let sample = if self.provides_samples {
                None
            } else {
                let sample = MFCreateSample().map_err(hr("MFCreateSample"))?;
                let buffer = MFCreateMemoryBuffer(self.output_size).map_err(hr("MFCreateMemoryBuffer"))?;
                sample.AddBuffer(&buffer).map_err(hr("AddBuffer"))?;
                Some(sample)
            };
            let mut buffers = [MFT_OUTPUT_DATA_BUFFER { dwStreamID: 0, pSample: ManuallyDrop::new(sample), dwStatus: 0, pEvents: ManuallyDrop::new(None) }];
            let mut status = 0u32;
            let result = self.transform.ProcessOutput(0, &mut buffers, &mut status);
            let sample = ManuallyDrop::into_inner(std::mem::replace(&mut buffers[0].pSample, ManuallyDrop::new(None)));
            drop(ManuallyDrop::into_inner(std::mem::replace(&mut buffers[0].pEvents, ManuallyDrop::new(None))));
            match result {
                Ok(()) => {}
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    self.output_type()?;
                    return Ok(true);
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(false),
                Err(e) => return Err(format!("ProcessOutput: {e}")),
            }
            let Some(sample) = sample else { return Ok(true) };
            let buffer = sample.ConvertToContiguousBuffer().map_err(hr("ConvertToContiguousBuffer"))?;
            let mut data = std::ptr::null_mut();
            let mut length = 0u32;
            buffer.Lock(&mut data, None, Some(&mut length)).map_err(hr("Lock"))?;
            let bytes = std::slice::from_raw_parts(data, length as usize);
            let (x, y, w, h) = self.shown;
            let (stride, rows) = (self.stride, self.size.1);
            let mut picture = Vec::with_capacity(w * h * 3 / 2);
            if bytes.len() >= stride * rows * 3 / 2 {
                for row in y..y + h {
                    picture.extend_from_slice(&bytes[row * stride + x..row * stride + x + w]);
                }
                let chroma = stride * rows;
                for row in y / 2..(y + h) / 2 {
                    let at = chroma + row * stride + x / 2 * 2;
                    picture.extend_from_slice(&bytes[at..at + w]);
                }
            }
            let _ = buffer.Unlock();
            if picture.len() == w * h * 3 / 2 {
                out.push(Nv12 { width: w, height: h, data: picture });
            }
            Ok(true)
        }
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
        }
    }
}

/// The picture turned clockwise by rotation (0, 90, 180, 270) and fitted
/// into width x height, its proportions kept, black around (as Linux's
/// videoflip and videoscale): bilinear on Y, nearest on UV.
pub fn fit(picture: &Nv12, rotation: u32, width: usize, height: usize) -> Nv12 {
    let turned = rotation % 180 == 90;
    let (sw, sh) = if turned { (picture.height, picture.width) } else { (picture.width, picture.height) };
    if rotation % 360 == 0 && sw == width && sh == height {
        return picture.clone();
    }
    let mut out = Nv12::black(width, height);
    let scale = (width as f64 / sw as f64).min(height as f64 / sh as f64);
    let (fw, fh) = (((sw as f64 * scale) as usize / 2 * 2).max(2), ((sh as f64 * scale) as usize / 2 * 2).max(2));
    let (ox, oy) = ((width - fw.min(width)) / 2 / 2 * 2, (height - fh.min(height)) / 2 / 2 * 2);
    let (pw, ph) = (picture.width, picture.height);
    // Where (u, v) of the upright picture is in the decoded one.
    let source = |u: f64, v: f64| -> (f64, f64) {
        match rotation % 360 {
            90 => (v, ph as f64 - 1.0 - u),
            180 => (pw as f64 - 1.0 - u, ph as f64 - 1.0 - v),
            270 => (pw as f64 - 1.0 - v, u),
            _ => (u, v),
        }
    };
    let y_plane = &picture.data[..pw * ph];
    let at = |x: f64, y: f64| -> u8 {
        let (x0, y0) = (x.floor().clamp(0.0, pw as f64 - 1.0) as usize, y.floor().clamp(0.0, ph as f64 - 1.0) as usize);
        let (x1, y1) = ((x0 + 1).min(pw - 1), (y0 + 1).min(ph - 1));
        let (fx, fy) = (x - x0 as f64, y - y0 as f64);
        let p = |x: usize, y: usize| y_plane[y * pw + x] as f64;
        let top = p(x0, y0) * (1.0 - fx) + p(x1, y0) * fx;
        let bottom = p(x0, y1) * (1.0 - fx) + p(x1, y1) * fx;
        (top * (1.0 - fy) + bottom * fy).round() as u8
    };
    for y in 0..fh.min(height) {
        let v = (y as f64 + 0.5) / scale - 0.5;
        for x in 0..fw.min(width) {
            let u = (x as f64 + 0.5) / scale - 0.5;
            let (sx, sy) = source(u, v);
            out.data[(oy + y) * width + ox + x] = at(sx, sy);
        }
    }
    let chroma_in = &picture.data[pw * ph..];
    let chroma_out = width * height;
    for y in 0..fh.min(height) / 2 {
        let v = (y as f64 * 2.0 + 1.0) / scale - 0.5;
        for x in 0..fw.min(width) / 2 {
            let u = (x as f64 * 2.0 + 1.0) / scale - 0.5;
            let (sx, sy) = source(u, v);
            let (cx, cy) = ((sx.max(0.0) as usize).min(pw - 1) / 2, (sy.max(0.0) as usize).min(ph - 1) / 2);
            let from = cy * pw + cx * 2;
            let to = chroma_out + (oy / 2 + y) * width + ox + x * 2;
            out.data[to] = chroma_in[from];
            out.data[to + 1] = chroma_in[from + 1];
        }
    }
    out
}

/// Which way the camera looks, and the picture asked for.
#[derive(Clone, Debug)]
pub struct Options {
    /// "front" or "back".
    pub facing: String,
    pub width: usize,
    pub height: usize,
    pub fps: u32,
    pub bitrate: u32,
}

impl Options {
    /// devices.py QUALITIES: 720p or 1080p.
    pub fn new(facing: &str, full_hd: bool) -> Options {
        let (width, height, bitrate) = if full_hd { (1920, 1080, 5_000_000) } else { (1280, 720, 2_500_000) };
        Options { facing: facing.to_owned(), width, height, fps: 30, bitrate }
    }
}

type Waiting = Mutex<HashMap<String, mpsc::Sender<Channel>>>;

fn waiting() -> &'static Waiting {
    static WAITING: OnceLock<Waiting> = OnceLock::new();
    WAITING.get_or_init(Default::default)
}

/// The tablet's media channels taken by this node (once is enough): each to
/// the session whose use is its name; one for no session is closed.
pub fn serve(node: &Node) {
    node.serve(FEATURE, 1, |incoming| {
        let sender = waiting().lock().unwrap().get(&incoming.channel.name).cloned();
        match sender {
            Some(sender) => {
                let _ = sender.send(incoming.channel);
            }
            None => drop(incoming.channel),
        }
    });
}

fn use_id() -> String {
    use ring::rand::{SecureRandom, SystemRandom};
    let mut bytes = [0u8; 4];
    let _ = SystemRandom::new().fill(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn recv_json(channel: &Channel, timeout: Duration) -> Result<Option<Value>, Problem> {
    let mut buf = vec![0u8; 16 << 10];
    match channel.recv(&mut buf, Some(timeout)) {
        Ok(Some(0)) => Err(Problem::Other("the tablet hung up".into())),
        Ok(Some(n)) => Ok(serde_json::from_slice(&buf[..n.min(buf.len())]).ok()),
        Ok(None) => Ok(None),
        Err(e) => Err(Problem::Other(e.to_string())),
    }
}

/// What the tablet answered, once it did.
#[derive(Clone, Debug)]
pub struct Answer {
    pub codec: String,
    pub width: u32,
    pub height: u32,
    pub rotation: u32,
}

/// The tablet's camera until it hangs up, nothing comes for SILENT_FOR, or
/// stop: each picture, upright and fitted to the size asked for, to
/// picture(). serve() must have been called on the session's node.
pub fn run(session: Arc<Session>, options: &Options, stop: &dyn Fn() -> bool, answered: impl Fn(&Answer),
           mut picture: impl FnMut(Nv12)) -> Result<(), Problem> {
    let version = session.features()["camera"].as_u64().unwrap_or(0);
    if version < 2 {
        return Err(Problem::Refused(format!("this tablet's app has no camera over the link (camera {version})")));
    }
    let control = session.open("camera", "control", Class::Control)?;
    let id = use_id();
    let (sender, channels) = mpsc::channel();
    waiting().lock().unwrap().insert(id.clone(), sender);
    struct Forget(String);
    impl Drop for Forget {
        fn drop(&mut self) {
            waiting().lock().unwrap().remove(&self.0);
        }
    }
    let _forget = Forget(id.clone());
    let request = json!({"type": "camera", "transport": "link", "use": id, "facing": options.facing,
                         "width": options.width, "height": options.height, "fps": options.fps,
                         "bitrate": options.bitrate, "codecs": ["h264"]});
    control.send(request.to_string().as_bytes()).map_err(|e| e.to_string())?;
    let reply = recv_json(&control, Duration::from_secs(10))?.ok_or_else(|| "the tablet did not answer".to_string())?;
    match reply["type"].as_str() {
        Some("camera-link") => {}
        Some("refused") => return Err(Problem::Refused(reply["reason"].as_str().unwrap_or("").to_owned())),
        other => return Err(Problem::Other(format!("the tablet answered {other:?}"))),
    }
    let answer = Answer {
        codec: reply["codec"].as_str().unwrap_or("h264").to_owned(),
        width: reply["width"].as_u64().unwrap_or(0) as u32,
        height: reply["height"].as_u64().unwrap_or(0) as u32,
        rotation: match reply["rotation"].as_u64() { Some(r @ (90 | 180 | 270)) => r as u32, _ => 0 },
    };
    if answer.codec != "h264" {
        return Err(Problem::Other(format!("the tablet sends {}, not H.264", answer.codec)));
    }
    let media = channels.recv_timeout(CHANNEL_WAIT).map_err(|_| "the tablet opened no media channel".to_string())?;
    eprintln!("camera: from the tablet over the link, {}x{} {} turned {}°", answer.width, answer.height, answer.codec, answer.rotation);
    answered(&answer);

    let mut decoder = Decoder::new()?;
    let mut assembler = Assembler::default();
    let mut buf = vec![0u8; 2048];
    let (mut heard, mut asked_at, mut fresh, mut looked) = (Instant::now(), None::<Instant>, true, Instant::now());
    let ask = |control: &Channel, asked_at: &mut Option<Instant>| {
        if asked_at.is_none_or(|t| t.elapsed() >= ASK_MIN) {
            *asked_at = Some(Instant::now());
            let _ = control.send(br#"{"type":"keyframe"}"#);
            true
        } else {
            false
        }
    };
    while !stop() {
        let wait = if assembler.holding() { 50 } else { 200 };
        let frames = match media.recv(&mut buf, Some(Duration::from_millis(wait))) {
            Ok(Some(0)) => return Err(Problem::Other("the tablet closed the camera".into())),
            Ok(Some(n)) => {
                heard = Instant::now();
                assembler.push(&buf[..n.min(buf.len())], Instant::now())
            }
            Ok(None) => assembler.tick(Instant::now()),
            Err(e) => return Err(Problem::Other(e.to_string())),
        };
        for frame in frames {
            match decoder.decode(&frame.data, frame.captured) {
                Ok(pictures) => {
                    for p in pictures {
                        picture(fit(&p, answer.rotation, options.width, options.height));
                    }
                }
                Err(e) => {
                    eprintln!("camera: {e}");
                    assembler.synced = false;
                    assembler.needs_keyframe = true;
                }
            }
        }
        if assembler.needs_keyframe {
            if fresh {
                fresh = !ask(&control, &mut asked_at);
            } else if asked_at.is_none_or(|t| t.elapsed() >= ASK_AGAIN) {
                ask(&control, &mut asked_at);
            }
        } else {
            fresh = true;
        }
        if heard.elapsed() > SILENT_FOR {
            return Err(Problem::Other(format!("nothing from the tablet's camera for {} s", SILENT_FOR.as_secs())));
        }
        if looked.elapsed() > Duration::from_millis(500) {
            looked = Instant::now();
            if let Ok(Some(0)) = control.recv(&mut buf, Some(Duration::ZERO)) {
                return Err(Problem::Other("the tablet hung up".into()));
            }
        }
    }
    Ok(())
}

/// NV12 to a 24-bit BMP (BT.601, limited range), for a look at a picture.
pub fn bmp(picture: &Nv12) -> Vec<u8> {
    let (w, h) = (picture.width, picture.height);
    let row = (w * 3 + 3) / 4 * 4;
    let mut out = Vec::with_capacity(54 + row * h);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&((54 + row * h) as u32).to_le_bytes());
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&54u32.to_le_bytes());
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(w as i32).to_le_bytes());
    out.extend_from_slice(&(h as i32).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&24u16.to_le_bytes());
    out.extend_from_slice(&[0; 24]);
    let chroma = &picture.data[w * h..];
    for y in (0..h).rev() {
        let start = out.len();
        for x in 0..w {
            let c = picture.data[y * w + x] as f32 - 16.0;
            let at = (y / 2) * w + (x / 2) * 2;
            let (d, e) = (chroma[at] as f32 - 128.0, chroma[at + 1] as f32 - 128.0);
            let clamp = |v: f32| v.round().clamp(0.0, 255.0) as u8;
            out.push(clamp(1.164 * c + 2.018 * d));
            out.push(clamp(1.164 * c - 0.391 * d - 0.813 * e));
            out.push(clamp(1.164 * c + 1.596 * e));
        }
        out.resize(start + row, 0);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn piece(key: bool, frame: u32, index: u16, count: u16, data: &[u8]) -> Vec<u8> {
        let mut m = vec![key as u8];
        m.extend_from_slice(&frame.to_be_bytes());
        m.extend_from_slice(&index.to_be_bytes());
        m.extend_from_slice(&count.to_be_bytes());
        m.extend_from_slice(&7i64.to_be_bytes());
        m.extend_from_slice(data);
        m
    }

    #[test]
    fn frames_come_whole_in_order_from_a_key_frame() {
        let mut a = Assembler::default();
        let now = Instant::now();
        assert!(a.push(&piece(true, 10, 1, 2, b"b"), now).is_empty());
        let out = a.push(&piece(true, 10, 0, 2, b"a"), now);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].data, b"ab");
        assert!(out[0].key);
        // 12 whole before 11: held, then both in order.
        assert!(a.push(&piece(false, 12, 0, 1, b"d"), now).is_empty());
        let out = a.push(&piece(false, 11, 0, 1, b"c"), now);
        assert_eq!(out.iter().map(|f| f.number).collect::<Vec<_>>(), vec![11, 12]);
    }

    #[test]
    fn a_frame_that_does_not_come_is_given_up_and_a_key_frame_wanted() {
        let mut a = Assembler::default();
        let now = Instant::now();
        a.push(&piece(true, 0, 0, 1, b"k"), now);
        a.push(&piece(false, 2, 0, 1, b"p"), now);
        assert!(a.tick(now + GRACE + Duration::from_millis(10)).is_empty());
        assert!(a.needs_keyframe);
        assert_eq!(a.given_up, 1);
        let out = a.push(&piece(true, 3, 0, 1, b"K"), now);
        assert_eq!(out.len(), 1);
        assert!(!a.needs_keyframe);
    }

    #[test]
    fn nothing_before_the_first_key_frame() {
        let mut a = Assembler::default();
        assert!(a.push(&piece(false, 5, 0, 1, b"p"), Instant::now()).is_empty());
        assert!(a.needs_keyframe);
    }

    #[test]
    fn fit_turns_and_letterboxes() {
        // A 4x2 picture, its left half dark, turned 90° into 4x4: 2 wide, 4 high (on even columns).
        let mut p = Nv12::black(4, 2);
        for y in 0..2 {
            for x in 0..4 {
                p.data[y * 4 + x] = if x < 2 { 20 } else { 200 };
            }
        }
        let out = fit(&p, 90, 4, 4);
        // Clockwise: the left of the picture goes to the top.
        assert_eq!(out.data[1], 20);
        assert_eq!(out.data[3 * 4 + 1], 200);
        assert_eq!(out.data[2], 16); // the black beside it
        let same = fit(&p, 0, 4, 2);
        assert_eq!(same.data, p.data);
    }
}
