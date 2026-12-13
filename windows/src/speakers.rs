//! The PC's sound on the tablet's speakers, as plusone/pcm.py does it on
//! Linux over the link, with the same channels and packets, so the tablet's
//! app needs nothing new:
//!
//! - "speakers/control" (control): {"type": "speakers", "use", "sdp"},
//!   where sdp is {"rate", "channels", "frames"} as JSON, and the app's
//!   answer {"type": "answer", "sdp": {"codecs": [...]}} (or "refused");
//!   then nothing more until one of the two hangs up;
//! - "speakers/pcm" (realtime): 5 ms of 16-bit stereo at 48 kHz in each
//!   packet, `kind number` (!BI) and the sound; VOLUME each second; the
//!   app's STATS come back on it.
//!
//! Where Linux plays into a sink of its own, Windows has no output to add
//! without a driver: the sound is what goes to the default output, caught
//! with WASAPI's loopback, in float, after the output's volume and before
//! its mute (measured). As pcm.py does with its sink's volume, the volume
//! is taken off again (the sound goes at full scale, not losing bits to a
//! low volume) and told to the tablet, which plays it at that volume: the
//! PC's volume keys still work, and muting the PC leaves the sound on the
//! tablet alone.
//!
//! Opus (pcm.py's, while the link's budget is low) is not done here yet:
//! the sound goes as PCM, 1.5 Mbit/s.

use plusone_link::{Channel, Class, Session};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::{
    eConsole, eRender, IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator, MMDeviceEnumerator,
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, WAVEFORMATEX,
};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_ALL, COINIT_MULTITHREADED};

const STATS: u8 = 5;
const PCM: u8 = 7;
const VOLUME: u8 = 10;
const RATE: u32 = 48000;
const CHANNELS: u16 = 2;
/// Frames in a packet: 5 ms.
const FRAMES: usize = 240;
const BYTES: usize = FRAMES * CHANNELS as usize * 2;
/// mmreg.h's: what the loopback hands over, 32-bit float.
const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
/// Packets of silence in a row (a second) after which none go: the app
/// pauses meanwhile, as with pcm.py.
const QUIET_AFTER: u32 = 200;
const TELL_EVERY: Duration = Duration::from_secs(1);
/// The app's reports logged: one in so many, and each with a loss.
const STATS_EVERY: u32 = 30;

/// Why the sound is not on the tablet.
#[derive(Clone, Debug)]
pub enum Problem {
    /// The tablet said no: "off" (its speakers are off in Plus One),
    /// "permission", "background", "unavailable"...
    Refused(String),
    /// Anything else: not reached, gone, an error.
    Other(String),
}

impl std::fmt::Display for Problem {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Problem::Refused(reason) => write!(f, "the tablet said no ({reason})"),
            Problem::Other(e) => f.write_str(e),
        }
    }
}

impl From<String> for Problem {
    fn from(e: String) -> Problem {
        Problem::Other(e)
    }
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

fn use_id() -> String {
    use ring::rand::{SecureRandom, SystemRandom};
    let mut bytes = [0u8; 4];
    if SystemRandom::new().fill(&mut bytes).is_err() {
        bytes = (Instant::now().elapsed().as_nanos() as u32 ^ std::process::id()).to_be_bytes();
    }
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The PC's sound on the tablet until it hangs up or stop is set; playing()
/// once the tablet took it. Blocking.
pub fn run(session: Arc<Session>, stop: Arc<AtomicBool>, playing: impl Fn()) -> Result<(), Problem> {
    let control = session.open("speakers", "control", Class::Control)?;
    let pcm = Arc::new(session.open("speakers", "pcm", Class::Realtime)?);
    let offer = json!({"rate": RATE, "channels": CHANNELS, "frames": FRAMES}).to_string();
    let request = json!({"type": "speakers", "use": use_id(), "sdp": offer});
    control.send(request.to_string().as_bytes()).map_err(|e| e.to_string())?;
    let reply = recv_json(&control, Duration::from_secs(10))?.ok_or_else(|| "the tablet did not answer".to_string())?;
    match reply["type"].as_str() {
        Some("answer") => {}
        Some("refused") => return Err(Problem::Refused(reply["reason"].as_str().unwrap_or("").to_owned())),
        other => return Err(Problem::Other(format!("the tablet answered {other:?}"))),
    }
    eprintln!("speakers: the PC's sound to the tablet, as it is");
    playing();

    let done = Arc::new(AtomicBool::new(false));
    let capture = {
        let (pcm, stop, done) = (pcm.clone(), stop.clone(), done.clone());
        std::thread::Builder::new().name("speakers-capture".into())
            .spawn(move || capture(&pcm, &|| stop.load(Ordering::SeqCst) || done.load(Ordering::SeqCst)))
            .map_err(|e| e.to_string())?
    };
    let listen = {
        let (pcm, stop, done) = (pcm.clone(), stop.clone(), done.clone());
        std::thread::Builder::new().name("speakers-stats".into())
            .spawn(move || listen(&pcm, &|| stop.load(Ordering::SeqCst) || done.load(Ordering::SeqCst)))
            .map_err(|e| e.to_string())?
    };

    // The control channel: nothing more is said on it, only its end.
    let mut result = Ok(());
    let mut buf = vec![0u8; 16 << 10];
    while !stop.load(Ordering::SeqCst) {
        if capture.is_finished() {
            break;
        }
        match control.recv(&mut buf, Some(Duration::from_millis(500))) {
            Ok(Some(0)) => {
                result = Err(Problem::Other("the tablet hung up".into()));
                break;
            }
            Ok(_) => {}
            Err(e) => {
                result = Err(Problem::Other(e.to_string()));
                break;
            }
        }
    }
    done.store(true, Ordering::SeqCst);
    if let Ok(Err(e)) = capture.join() {
        if result.is_ok() && !stop.load(Ordering::SeqCst) {
            result = Err(Problem::Other(e));
        }
    }
    let _ = listen.join();
    result
}

/// The app's reports, for the log, as pcm.py's _listen.
fn listen(pcm: &Channel, over: &dyn Fn() -> bool) {
    let mut buf = vec![0u8; 2048];
    let mut reports = 0u32;
    while !over() {
        let n = match pcm.recv(&mut buf, Some(Duration::from_millis(500))) {
            Ok(Some(0)) | Err(_) => return,
            Ok(Some(n)) => n,
            Ok(None) => continue,
        };
        let body = &buf[..n.min(buf.len())];
        if body.first() != Some(&STATS) || body.len() < 13 {
            continue;
        }
        let word = |i: usize| body.get(1 + 4 * i..5 + 4 * i).map_or(0, |b| u32::from_be_bytes(b.try_into().unwrap()));
        let (held, missed, late, behind, gaps) = (word(0), word(1), word(2), word(4), word(5));
        reports += 1;
        if missed > 0 || late > 0 || gaps > 0 || reports % STATS_EVERY == 1 {
            eprintln!("speakers: the tablet holds {} ms{}; missed {missed} packets, {late} came late{}",
                      held as u64 * 1000 / RATE as u64,
                      if behind > 0 { format!(", its speaker is {} ms behind", behind as u64 * 1000 / RATE as u64) } else { String::new() },
                      if gaps > 0 { format!("; {gaps} gaps heard") } else { String::new() });
        }
    }
}

/// Cuts the sound into packets and sends them, the silent ones only for a
/// second; the volume each second.
struct Sender<'a> {
    out: &'a dyn Fn(&[u8]) -> std::io::Result<()>,
    pending: Vec<u8>,
    number: u32,
    quiet: u32,
    told: Option<Instant>,
    failed: bool,
    /// The output's volume (0 to 1), which the sound caught went through.
    gain: f32,
}

impl Sender<'_> {
    fn push(&mut self, sound: &[u8]) {
        self.pending.extend_from_slice(sound);
        let whole = self.pending.len() - self.pending.len() % BYTES;
        let mut packet = Vec::with_capacity(5 + BYTES);
        for piece in self.pending[..whole].chunks(BYTES) {
            if piece.iter().any(|&b| b != 0) {
                self.quiet = 0;
            } else if self.quiet >= QUIET_AFTER {
                continue;
            } else {
                self.quiet += 1;
            }
            packet.clear();
            packet.push(PCM);
            packet.extend_from_slice(&self.number.to_be_bytes());
            packet.extend_from_slice(piece);
            self.number = self.number.wrapping_add(1);
            if let Err(e) = (self.out)(&packet) {
                if !self.failed {
                    eprintln!("speakers: cannot send: {e}");
                    self.failed = true;
                }
            }
        }
        self.pending.drain(..whole);
    }

    fn volume(&mut self, gain: f32) {
        self.gain = gain.clamp(0.0, 1.0);
        if self.told.is_some_and(|t| t.elapsed() < TELL_EVERY) {
            return;
        }
        self.told = Some(Instant::now());
        let mut packet = vec![VOLUME, 0, 0, 0, 0];
        packet.extend_from_slice(&gain.clamp(0.0, 1.0).to_be_bytes());
        let _ = (self.out)(&packet);
    }
}

/// The default output's sound until over(), following it when another
/// output becomes the default. Err only if the sound cannot be caught at all.
fn capture(pcm: &Channel, over: &dyn Fn() -> bool) -> Result<(), String> {
    catch(&|packet| pcm.send(packet), over)
}

fn catch(out: &dyn Fn(&[u8]) -> std::io::Result<()>, over: &dyn Fn() -> bool) -> Result<(), String> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.map_err(|e| format!("audio: {e}"))?;
    let mut sender = Sender { out, pending: Vec::new(), number: 0, quiet: 0, told: None, failed: false, gain: 1.0 };
    let mut failures = 0;
    while !over() {
        match loopback(&enumerator, &mut sender, over) {
            Ok(()) => failures = 0,
            Err(e) => {
                failures += 1;
                eprintln!("speakers: the PC's sound not caught: {e}");
                if failures >= 5 {
                    return Err(format!("the PC's sound cannot be caught ({e})"));
                }
                std::thread::sleep(Duration::from_secs(1));
            }
        }
        sender.pending.clear();
    }
    Ok(())
}

fn default_id(enumerator: &IMMDeviceEnumerator) -> Option<String> {
    unsafe {
        let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole).ok()?;
        let id = device.GetId().ok()?;
        let text = id.to_string().ok();
        CoTaskMemFree(Some(id.0 as *const _));
        text
    }
}

/// One output's sound, until over() or another output is the default.
fn loopback(enumerator: &IMMDeviceEnumerator, sender: &mut Sender, over: &dyn Fn() -> bool) -> Result<(), String> {
    let e = |what: &str| { let what = what.to_owned(); move |e: windows::core::Error| format!("{what}: {e}") };
    unsafe {
        let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole).map_err(e("no output"))?;
        let id = default_id(enumerator);
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None).map_err(e("its client"))?;
        let volume: Option<IAudioEndpointVolume> = device.Activate(CLSCTX_ALL, None).ok();
        let format = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_IEEE_FLOAT,
            nChannels: CHANNELS,
            nSamplesPerSec: RATE,
            nAvgBytesPerSec: RATE * CHANNELS as u32 * 4,
            nBlockAlign: CHANNELS * 4,
            wBitsPerSample: 32,
            cbSize: 0,
        };
        let flags = AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 200_000, 0, &format, None).map_err(e("loopback"))?;
        let catcher: IAudioCaptureClient = client.GetService().map_err(e("its capture"))?;
        client.Start().map_err(e("start"))?;
        let mut checked = Instant::now();
        let result = loop {
            if over() {
                break Ok(());
            }
            if let Some(volume) = &volume {
                // Its level in dB is what was done to the sound (the scalar is the slider's).
                if let Ok(db) = volume.GetMasterVolumeLevel() {
                    sender.volume(10f32.powf(db / 20.0));
                }
            }
            if checked.elapsed() >= Duration::from_secs(2) {
                checked = Instant::now();
                if default_id(enumerator) != id {
                    eprintln!("speakers: another output is the default: its sound now");
                    break Ok(());
                }
            }
            if let Err(error) = drain(&catcher, sender) {
                break Err(format!("read: {error}"));
            }
            std::thread::sleep(Duration::from_millis(4));
        };
        let _ = client.Stop();
        result
    }
}

fn drain(catcher: &IAudioCaptureClient, sender: &mut Sender) -> windows::core::Result<()> {
    unsafe {
        while catcher.GetNextPacketSize()? > 0 {
            let (mut data, mut frames, mut flags) = (std::ptr::null_mut(), 0u32, 0u32);
            catcher.GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
            let samples = frames as usize * CHANNELS as usize;
            if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                sender.push(&vec![0u8; samples * 2]);
            } else {
                let float = std::slice::from_raw_parts(data as *const f32, samples);
                sender.push(&to_s16(float, 1.0 / sender.gain.max(0.001)));
            }
            catcher.ReleaseBuffer(frames)?;
        }
    }
    Ok(())
}

/// Float samples, amplified, as 16-bit little-endian.
fn to_s16(samples: &[f32], amplify: f32) -> Vec<u8> {
    let mut out = Vec::with_capacity(samples.len() * 2);
    for &sample in samples {
        let value = (sample * amplify * 32767.0).round().clamp(-32768.0, 32767.0) as i16;
        out.extend_from_slice(&value.to_le_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_request_is_what_the_app_checks() {
        // SpeakersHandler.kt: channels 2, rate within 8000..96000, frames within 48..480.
        assert_eq!(CHANNELS, 2);
        assert!((8000..=96000).contains(&RATE));
        assert!((48..=480).contains(&FRAMES));
        assert!(5 + BYTES <= plusone_link::session::MAX_DATAGRAM);
        assert_eq!(use_id().len(), 8);
    }

    #[test]
    fn float_to_16_bits_with_the_volume_taken_off() {
        let out = to_s16(&[0.0, 0.25, -0.25, 1.0], 2.0);
        let values: Vec<i16> = out.chunks(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect();
        assert_eq!(values, vec![0, 16384, -16384, 32767]);
    }

    /// The loudest sample the default output plays in 3 s, and the volume
    /// told (play something, mute or not: cargo test -- --ignored --nocapture).
    #[test]
    #[ignore]
    fn loopback_hears_the_output() {
        use std::sync::Mutex;
        let (peak, packets, gain) = (Mutex::new(0i32), Mutex::new(0u32), Mutex::new(-1f32));
        // PLUSONE_TEST_MUTE=1: the output muted meanwhile (put back after).
        let mute = std::env::var("PLUSONE_TEST_MUTE").as_deref() == Ok("1");
        let endpoint: Option<IAudioEndpointVolume> = mute.then(|| unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).unwrap();
            enumerator.GetDefaultAudioEndpoint(eRender, eConsole).unwrap().Activate(CLSCTX_ALL, None).unwrap()
        });
        let was = endpoint.as_ref().map(|e| unsafe { e.GetMute().unwrap() });
        if let Some(e) = &endpoint {
            unsafe { e.SetMute(true, std::ptr::null()).unwrap() };
        }
        let started = Instant::now();
        let result = catch(&|p| {
            if p[0] == PCM {
                *packets.lock().unwrap() += 1;
                let loudest = p[5..].chunks(2).map(|s| (i16::from_le_bytes([s[0], s[1]]) as i32).abs()).max().unwrap_or(0);
                let mut peak = peak.lock().unwrap();
                *peak = (*peak).max(loudest);
            } else if p[0] == VOLUME {
                *gain.lock().unwrap() = f32::from_be_bytes(p[5..9].try_into().unwrap());
            }
            Ok(())
        }, &|| started.elapsed() > Duration::from_secs(3));
        if let (Some(e), Some(was)) = (&endpoint, was) {
            unsafe { e.SetMute(was, std::ptr::null()).unwrap() };
        }
        result.unwrap();
        println!("muted meanwhile: {mute}");
        println!("packets {}, peak {}, volume {}", packets.lock().unwrap(), peak.lock().unwrap(), gain.lock().unwrap());
    }
}
