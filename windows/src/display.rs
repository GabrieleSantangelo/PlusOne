//! The desktop on the tablet, as plusone/appdisplay.py does it on Linux
//! over the link (its _over_the_link and AppStreamer), the same channels
//! and packets, so the tablet's app needs nothing new:
//!
//! - "display/control" (control): {"type": "display", "codecs": [...]}
//!   and the app's answer {"type": "display-ready", "width", "height",
//!   "refresh", "codec"} (or "refused"); then {"type": "ack", "n"} each
//!   ACK_EVERY seconds, answered with the same n;
//! - "display/media" (video: each frame a group): VIDEO packets out, each
//!   `kind flags frame index count captured` (!BBIHHq) and a piece of the
//!   frame; PING in, PONG out; KEYFRAME and STATS in;
//! - "display/input" (input): the fingers and the pen in (input.rs).

use crate::capture::{self, Capture, Monitor};
use crate::encode::{self, Encoder, I420};
use crate::input::{self, Injector, Mapping};
use plusone_link::session::grouped::HEAD;
use plusone_link::session::MAX_DATAGRAM;
use plusone_link::{Channel, Class, Session};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const VIDEO: u8 = 1;
const KEYFRAME: u8 = 2;
const PING: u8 = 3;
const PONG: u8 = 4;
const STATS: u8 = 5;
const VIDEO_HEADER: usize = 1 + 1 + 4 + 2 + 2 + 8;
const ACK_EVERY: Duration = Duration::from_secs(4);
const ACK_MISSES: u32 = 2;
/// Nothing heard from the tablet's fingers or pen this long: lifted.
const INPUT_SILENCE: Duration = Duration::from_millis(400);
const MIN_KEYFRAME_GAP: Duration = Duration::from_millis(250);
/// The sizes the desktop can have on the tablet (appdisplay.py WIDTHS).
const WIDTHS: [u32; 7] = [3840, 2560, 2304, 1920, 1680, 1440, 1280];
const REFERENCE: u32 = 1920 * 1200;
const MIN_KBPS: u32 = 800;

/// What the window is told as the desktop goes.
#[derive(Clone, Debug)]
pub enum Report {
    /// Shown: the monitor (its name, size), the picture's size, the tablet's screen.
    Started { monitor: String, monitor_size: (u32, u32), size: (u32, u32), tablet: (u32, u32) },
    /// The encoder in use.
    Encoder(String),
    /// The bitrate now (kbit/s), and frames the tablet lost in its last second.
    Rate { kbps: u32, lost: u32 },
}

pub type Reporter = Arc<dyn Fn(Report) + Send + Sync>;

pub struct Options {
    pub monitor: Option<usize>,
    pub fps: u32,
    pub kbps: u32,
    pub size: Option<(u32, u32)>,
    pub touch: bool,
}

/// The size closest to 1920x1200 at the tablet's proportions (auto_size).
pub fn auto_size(screen: (u32, u32)) -> (u32, u32) {
    let (width, height) = (screen.0.max(screen.1), screen.0.min(screen.1));
    let mut sizes = vec![(width, height)];
    for w in WIDTHS {
        let h = ((w as f64 * height as f64 / width as f64 / 2.0).round() as u32) * 2;
        if w < width && ((w as f64 / h as f64) - (width as f64 / height as f64)).abs() < 0.005 * width as f64 / height as f64 {
            sizes.push((w, h));
        }
    }
    *sizes.iter().min_by_key(|(w, h)| (w * h).abs_diff(REFERENCE)).unwrap()
}

/// The monitor to show: the one asked for, else one that is not the
/// primary (a virtual display's: the tablet as an extended display), else
/// the primary (a mirror).
pub fn choose_monitor(asked: Option<usize>) -> Result<Monitor, String> {
    let monitors = capture::monitors()?;
    if let Some(i) = asked {
        return monitors.get(i).cloned().ok_or_else(|| format!("no monitor {i} (plusone monitors lists them)"));
    }
    monitors.iter().find(|m| !m.primary).or_else(|| monitors.first()).cloned().ok_or_else(|| "no monitor".into())
}

fn now_ns(epoch: Instant) -> i64 {
    epoch.elapsed().as_nanos() as i64
}

/// The session's channels, open until the tablet or stop ends them.
struct Channels {
    control: Channel,
    media: Channel,
    input: Channel,
    grouped: bool,
}

impl Channels {
    fn open(session: &Arc<Session>) -> Result<Channels, String> {
        let control = session.open("display", "control", Class::Control)?;
        let (media, grouped) = if std::env::var("PLUSONE_LINK_VIDEO_STREAMS").as_deref() == Ok("0") {
            (session.open("display", "media", Class::Realtime)?, false)
        } else {
            (session.open("display", "media", Class::Video)?, true)
        };
        let input = session.open("display", "input", Class::Input)?;
        Ok(Channels { control, media, input, grouped })
    }

    /// A message of its own on media (PONG): on Video, of no group.
    fn send_media(&self, body: &[u8]) -> std::io::Result<()> {
        if self.grouped {
            let mut message = vec![0u8; HEAD];
            message.extend_from_slice(body);
            self.media.send(&message)
        } else {
            self.media.send(body)
        }
    }

    fn payload(&self) -> usize {
        MAX_DATAGRAM - VIDEO_HEADER - if self.grouped { HEAD } else { 0 }
    }
}

fn recv_json(channel: &Channel, timeout: Duration) -> Result<Option<Value>, String> {
    let mut buf = vec![0u8; 64 << 10];
    match channel.recv(&mut buf, Some(timeout)) {
        Ok(Some(0)) => Err("the tablet ended the desktop".into()),
        Ok(Some(n)) => Ok(serde_json::from_slice(&buf[..n.min(buf.len())]).ok()),
        Ok(None) => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

/// Shared between the streaming thread and the one that listens.
struct Shared {
    stop: AtomicBool,
    keyframe: AtomicBool,
    kbps_wanted: AtomicU32,
    frame: AtomicU32,
    sent_bytes: AtomicU64,
    last_key: Mutex<Option<Instant>>,
}

/// The desktop on the tablet until it ends it, or stop is set. Blocking.
pub fn run(session: Arc<Session>, options: Options, stop: Arc<AtomicBool>, report: Reporter) -> Result<(), String> {
    let channels = Arc::new(Channels::open(&session)?);
    let monitor = choose_monitor(options.monitor)?;
    channels.control.send(json!({"type": "display", "codecs": ["h264"]}).to_string().as_bytes()).map_err(|e| e.to_string())?;
    let reply = recv_json(&channels.control, Duration::from_secs(10))?.ok_or("the tablet did not answer")?;
    match reply["type"].as_str() {
        Some("display-ready") => {}
        Some("refused") => return Err(format!("the tablet refused the desktop ({})", reply["reason"].as_str().unwrap_or("?"))),
        other => return Err(format!("the tablet answered {other:?}")),
    }
    let tablet = (reply["width"].as_u64().unwrap_or(1920) as u32, reply["height"].as_u64().unwrap_or(1200) as u32);
    let size = options.size.unwrap_or_else(|| auto_size(tablet));
    let content = encode::content_rect((monitor.width(), monitor.height()), (size.0 as usize, size.1 as usize));
    eprintln!("display: {} ({}x{}) to the tablet's {}x{} at {:.0} Hz, sent as {}x{}, {} fps, {} kbit/s",
              monitor.name, monitor.width(), monitor.height(), tablet.0, tablet.1,
              reply["refresh"].as_f64().unwrap_or(0.0), size.0, size.1, options.fps, options.kbps);
    report(Report::Started { monitor: monitor.name.clone(), monitor_size: (monitor.width(), monitor.height()), size, tablet });
    let shared = Arc::new(Shared {
        stop: AtomicBool::new(false), keyframe: AtomicBool::new(false), kbps_wanted: AtomicU32::new(options.kbps),
        frame: AtomicU32::new(0), sent_bytes: AtomicU64::new(0), last_key: Mutex::new(None),
    });
    let epoch = Instant::now();
    let mapping = Mapping {
        monitor: monitor.rect,
        content: (content.0 as f64 / size.0 as f64, content.1 as f64 / size.1 as f64,
                  content.2 as f64 / size.0 as f64, content.3 as f64 / size.1 as f64),
    };

    let listen = {
        let (channels, shared, report) = (channels.clone(), shared.clone(), report.clone());
        std::thread::Builder::new().name("display-media".into())
            .spawn(move || listen_media(&channels, &shared, epoch, options.kbps, &report)).map_err(|e| e.to_string())?
    };
    let touch = {
        let (channels, shared) = (channels.clone(), shared.clone());
        let on = options.touch;
        std::thread::Builder::new().name("display-input".into())
            .spawn(move || listen_input(&channels, &shared, mapping, on)).map_err(|e| e.to_string())?
    };
    let stream = {
        let (channels, shared, session, report) = (channels.clone(), shared.clone(), session.clone(), report.clone());
        let fps = options.fps;
        std::thread::Builder::new().name("display-stream".into())
            .spawn(move || stream(&channels, &shared, &session, monitor, size, content, fps, epoch, &report)).map_err(|e| e.to_string())?
    };

    // The control channel: the acks, until the tablet ends it or stop.
    let mut result = Ok(());
    let (mut sent, mut pending, mut last, mut misses, mut ever) = (0u64, None::<(u64, Instant)>, Instant::now() - ACK_EVERY, 0, false);
    while !stop.load(Ordering::SeqCst) && !shared.stop.load(Ordering::SeqCst) {
        if let Some((_, at)) = pending {
            if at.elapsed() > ACK_EVERY {
                pending = None;
                misses += 1;
                if misses >= ACK_MISSES && ever {
                    result = Err(format!("the tablet answered no ack in {} s", misses as u64 * ACK_EVERY.as_secs()));
                    break;
                }
            }
        }
        if pending.is_none() && last.elapsed() >= ACK_EVERY {
            sent += 1;
            if channels.control.send(json!({"type": "ack", "n": sent}).to_string().as_bytes()).is_err() {
                break;
            }
            pending = Some((sent, Instant::now()));
            last = Instant::now();
        }
        match recv_json(&channels.control, Duration::from_millis(500)) {
            Ok(Some(message)) => {
                if message["type"] == "ack" && pending.is_some_and(|(n, _)| message["n"].as_u64() == Some(n)) {
                    pending = None;
                    misses = 0;
                    ever = true;
                }
            }
            Ok(None) => {}
            Err(e) => {
                eprintln!("display: {e}");
                break;
            }
        }
    }
    shared.stop.store(true, Ordering::SeqCst);
    let _ = channels.control.send(json!({"type": "stop"}).to_string().as_bytes());
    for thread in [stream, listen, touch] {
        let _ = thread.join();
    }
    result
}

#[allow(clippy::too_many_arguments)]
fn stream(channels: &Channels, shared: &Shared, session: &Session, monitor: Monitor, size: (u32, u32),
          content: (usize, usize, usize, usize), fps: u32, epoch: Instant, report: &Reporter) {
    let fail = |why: String| {
        eprintln!("display: {why}");
        shared.stop.store(true, Ordering::SeqCst);
    };
    let mut capture = match Capture::new(monitor) {
        Ok(capture) => capture,
        Err(e) => return fail(e),
    };
    let mut kbps = shared.kbps_wanted.load(Ordering::SeqCst);
    let mut encoder = match Encoder::new(size.0 as usize, size.1 as usize, fps, kbps) {
        Ok(encoder) => encoder,
        Err(e) => return fail(format!("H.264: {e}")),
    };
    eprintln!("display: encoding with {}", encoder.name());
    report(Report::Encoder(encoder.name()));
    let mut picture = I420::new(size.0 as usize, size.1 as usize);
    let mut scratch = capture::Frame { width: 0, height: 0, stride: 0, data: Vec::new() };
    let period = Duration::from_secs_f64(1.0 / fps.max(1) as f64);
    let payload = channels.payload();
    let mut next = Instant::now();
    let mut have = false;
    let mut last_sent = Instant::now();
    let mut pointer_drawn = (0, 0, false);
    let mut encoded_ms = Vec::new();
    let mut logged = Instant::now();
    while !shared.stop.load(Ordering::SeqCst) {
        let wait = next.saturating_duration_since(Instant::now());
        next = Instant::now().max(next) + period;
        let changed = match capture.next(wait.as_millis().max(1) as u32) {
            Ok(Some(frame)) => {
                scratch.width = frame.width;
                scratch.height = frame.height;
                scratch.stride = frame.stride;
                scratch.data.clear();
                scratch.data.extend_from_slice(&frame.data);
                true
            }
            Ok(None) => false,
            Err(e) => return fail(e),
        };
        if changed {
            have = true;
        }
        let pointer = capture.pointer();
        let key_wanted = shared.keyframe.swap(false, Ordering::SeqCst);
        // A frame when something changed, a keyframe asked for, and one a
        // second while nothing does (the tablet's decoder kept fed).
        if !have || !(changed || key_wanted || pointer != pointer_drawn || last_sent.elapsed() > Duration::from_secs(1)) {
            continue;
        }
        // The link's backlog past 60 ms of the bitrate: this one not encoded.
        if !key_wanted && session.queued() as u64 > kbps as u64 * 125 * 60 / 1000 + 64 * 1024 {
            continue;
        }
        let wanted = shared.kbps_wanted.load(Ordering::SeqCst);
        if wanted != kbps {
            match encoder.set_kbps(wanted) {
                Ok(()) => kbps = wanted,
                Err(e) => return fail(format!("H.264: {e}")),
            }
        }
        if key_wanted {
            encoder.keyframe();
        }
        let captured = now_ns(epoch);
        let started = Instant::now();
        let mut shown = scratch_with_pointer(&scratch, pointer);
        encode::convert(&shown, &mut picture, content);
        shown.data.clear();
        let frames = match encoder.encode(&picture, captured) {
            Ok(frames) => frames,
            Err(e) => return fail(format!("H.264: {e}")),
        };
        encoded_ms.push(started.elapsed().as_secs_f64() * 1000.0);
        pointer_drawn = pointer;
        last_sent = Instant::now();
        for (data, key, captured) in frames {
            if let Err(e) = send_frame(channels, shared, payload, &data, key, captured) {
                return fail(e);
            }
        }
        if logged.elapsed() > Duration::from_secs(30) && !encoded_ms.is_empty() {
            encoded_ms.sort_by(|a, b| a.partial_cmp(b).unwrap());
            eprintln!("display: {} frames in 30 s, converted and encoded in {:.1} ms (median), {} kbit/s",
                      encoded_ms.len(), encoded_ms[encoded_ms.len() / 2], kbps);
            encoded_ms.clear();
            logged = Instant::now();
        }
    }
}

/// A frame to the tablet in its packets (each the frame's group on Video).
fn send_frame(channels: &Channels, shared: &Shared, payload: usize, data: &[u8], key: bool, captured: i64) -> Result<(), String> {
        let number = shared.frame.fetch_add(1, Ordering::SeqCst) + 1;
        let count = data.len().div_ceil(payload);
        for (index, piece) in data.chunks(payload).enumerate() {
            let mut packet = Vec::with_capacity(VIDEO_HEADER + piece.len());
            packet.push(VIDEO);
            packet.push(key as u8);
            packet.extend_from_slice(&number.to_be_bytes());
            packet.extend_from_slice(&(index as u16).to_be_bytes());
            packet.extend_from_slice(&(count as u16).to_be_bytes());
            packet.extend_from_slice(&captured.to_be_bytes());
            packet.extend_from_slice(piece);
            let sent = if channels.grouped {
                channels.media.send_in_group(number, key, index == count - 1, &packet)
            } else {
                channels.media.send(&packet)
            };
            if let Err(e) = sent {
                return Err(format!("cannot send: {e}"));
            }
        }
        shared.sent_bytes.fetch_add(data.len() as u64, Ordering::Relaxed);
        if key {
            *shared.last_key.lock().unwrap() = Some(Instant::now());
        }
        Ok(())
}

fn scratch_with_pointer(frame: &capture::Frame, pointer: (i32, i32, bool)) -> capture::Frame {
    let mut shown = capture::Frame { width: frame.width, height: frame.height, stride: frame.stride, data: frame.data.clone() };
    if pointer.2 {
        Capture::draw_pointer(&mut shown, pointer.0, pointer.1);
    }
    shown
}

/// PING, KEYFRAME and STATS from the tablet; the bitrate follows its
/// reports (lower while frames are lost, up again slowly while not).
fn listen_media(channels: &Channels, shared: &Shared, epoch: Instant, most: u32, report: &Reporter) {
    let mut buf = vec![0u8; 2048];
    let mut kbps = most;
    let mut calm = 0u32;
    while !shared.stop.load(Ordering::SeqCst) {
        let n = match channels.media.recv(&mut buf, Some(Duration::from_millis(250))) {
            Ok(Some(0)) => break,
            Ok(Some(n)) => n.min(buf.len()),
            Ok(None) => continue,
            Err(_) => break,
        };
        let body = &buf[..n];
        match body[0] {
            PING if n == 9 || n == 10 => {
                let mut pong = vec![PONG];
                pong.extend_from_slice(&body[1..9]);
                pong.extend_from_slice(&now_ns(epoch).to_be_bytes());
                let _ = channels.send_media(&pong);
            }
            KEYFRAME => {
                let mut last = shared.last_key.lock().unwrap();
                if last.is_none_or(|at| at.elapsed() >= MIN_KEYFRAME_GAP) {
                    *last = Some(Instant::now());
                    shared.keyframe.store(true, Ordering::SeqCst);
                }
            }
            STATS if n >= 9 => {
                let shown = u32::from_be_bytes(body[1..5].try_into().unwrap());
                let lost = u32::from_be_bytes(body[5..9].try_into().unwrap());
                if lost > 0 {
                    kbps = (kbps * 3 / 4).max(MIN_KBPS);
                    calm = 0;
                } else {
                    calm += 1;
                    if calm >= 5 {
                        kbps = (kbps * 11 / 10).min(most);
                        calm = 0;
                    }
                }
                report(Report::Rate { kbps, lost });
                if kbps != shared.kbps_wanted.load(Ordering::SeqCst) {
                    shared.kbps_wanted.store(kbps, Ordering::SeqCst);
                }
                if lost > 0 {
                    eprintln!("display: the tablet showed {shown} frames, lost {lost}: {kbps} kbit/s");
                }
            }
            _ => {}
        }
    }
    shared.stop.store(true, Ordering::SeqCst);
}

/// The fingers and the pen, onto the monitor; whatever touches lifted when
/// the tablet goes quiet.
fn listen_input(channels: &Channels, shared: &Shared, mapping: Mapping, on: bool) {
    let mut injector = Injector::new(mapping);
    let mut buf = vec![0u8; 2048];
    let mut heard = Instant::now();
    let mut warned = false;
    while !shared.stop.load(Ordering::SeqCst) {
        let busy = injector.touching() || injector.pen_in_range();
        let n = match channels.input.recv(&mut buf, Some(Duration::from_millis(if busy { 50 } else { 250 }))) {
            Ok(Some(0)) => break,
            Ok(Some(n)) => n.min(buf.len()),
            Ok(None) => {
                if busy && heard.elapsed() > INPUT_SILENCE {
                    injector.let_go();
                }
                continue;
            }
            Err(_) => break,
        };
        if !on {
            continue;
        }
        let Some((fingers, pen)) = input::parse(&buf[..n]) else {
            if !warned {
                eprintln!("display: a malformed input packet");
                warned = true;
            }
            continue;
        };
        heard = Instant::now();
        injector.touch(&fingers);
        for sample in &pen {
            injector.pen(sample);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_size_is_appdisplay_py_s() {
        // A Galaxy Tab S10 FE+ (2880x1800): 1920x1200.
        assert_eq!(auto_size((2880, 1800)), (1920, 1200));
        assert_eq!(auto_size((1800, 2880)), (1920, 1200));
        // 2560x1600: 1920x1200 too.
        assert_eq!(auto_size((2560, 1600)), (1920, 1200));
    }
}
