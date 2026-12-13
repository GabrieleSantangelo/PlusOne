//! The desktop's frames as H.264 for the tablet: BGRA converted to I420 at
//! the size sent (the monitor scaled into the tablet's proportions, a
//! border where they differ), encoded by OpenH264 (software, built in:
//! every PC has it; a hardware encoder through Media Foundation is the next
//! step). Annex B, the SPS and PPS before each IDR: as the tablet's
//! MediaCodec takes them.

use crate::capture::Frame;
use openh264::encoder::{Encoder as OpenH264, EncoderConfig, FrameType, RateControlMode, UsageType};
use openh264::formats::YUVSource;
use openh264::OpenH264API;

/// An I420 picture.
pub struct I420 {
    pub width: usize,
    pub height: usize,
    pub y: Vec<u8>,
    pub u: Vec<u8>,
    pub v: Vec<u8>,
}

impl I420 {
    pub fn new(width: usize, height: usize) -> I420 {
        let (cw, ch) = (width.div_ceil(2), height.div_ceil(2));
        I420 { width, height, y: vec![16; width * height], u: vec![128; cw * ch], v: vec![128; cw * ch] }
    }
}

impl YUVSource for I420 {
    fn dimensions(&self) -> (usize, usize) {
        (self.width, self.height)
    }

    fn strides(&self) -> (usize, usize, usize) {
        let c = self.width.div_ceil(2);
        (self.width, c, c)
    }

    fn y(&self) -> &[u8] {
        &self.y
    }

    fn u(&self) -> &[u8] {
        &self.u
    }

    fn v(&self) -> &[u8] {
        &self.v
    }
}

/// Where a monitor of (mw, mh) goes in a picture of (w, h): its proportions
/// kept, centred. (x, y, width, height) in pixels, all even.
pub fn content_rect(monitor: (u32, u32), picture: (usize, usize)) -> (usize, usize, usize, usize) {
    let (mw, mh) = (monitor.0 as f64, monitor.1 as f64);
    let (w, h) = (picture.0 as f64, picture.1 as f64);
    let scale = (w / mw).min(h / mh);
    let even = |v: f64| ((v / 2.0).round() as usize * 2).max(2);
    let (cw, ch) = (even(mw * scale).min(picture.0), even(mh * scale).min(picture.1));
    let (x, y) = (((picture.0 - cw) / 2) & !1, ((picture.1 - ch) / 2) & !1);
    (x, y, cw, ch)
}

/// BT.709 limited range, BGRA in.
#[inline]
fn luma(b: u32, g: u32, r: u32) -> u8 {
    ((47 * r + 157 * g + 16 * b + 128) >> 8).saturating_add(16).min(235) as u8
}

/// The frame into the picture's content rectangle (bilinear, scaled; one
/// to one when the sizes agree), its border left as it is (black), in bands
/// of rows on as many threads.
pub fn convert(frame: &Frame, picture: &mut I420, content: (usize, usize, usize, usize)) {
    let (cx, cy, cw, ch) = content;
    let (fw, fh) = (frame.width as usize, frame.height as usize);
    // Source position (8.8) of each destination column and row.
    let sx: Vec<(usize, usize, u32)> = (0..cw).map(|x| map(x, cw, fw)).collect();
    let sy: Vec<(usize, usize, u32)> = (0..ch).map(|y| map(y, ch, fh)).collect();
    let same = cw == fw && ch == fh;
    let (width, cstride) = (picture.width, picture.width.div_ceil(2));
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get()).clamp(1, 8);
    let band = (ch.div_ceil(threads) + 1) & !1;  // rows, even
    let ys = picture.y[cy * width..(cy + ch) * width].chunks_mut(band * width);
    let us = picture.u[(cy / 2) * cstride..((cy + ch).div_ceil(2)) * cstride].chunks_mut(band / 2 * cstride);
    let vs = picture.v[(cy / 2) * cstride..((cy + ch).div_ceil(2)) * cstride].chunks_mut(band / 2 * cstride);
    std::thread::scope(|scope| {
        for (n, ((y_rows, u_rows), v_rows)) in ys.zip(us).zip(vs).enumerate() {
            let (sx, sy) = (&sx, &sy);
            scope.spawn(move || {
                let first = n * band;
                let rows = y_rows.len() / width;
                convert_rows(frame, same, sx, sy, cx, cw, ch, first, rows, width, cstride, y_rows, u_rows, v_rows);
            });
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn convert_rows(frame: &Frame, same: bool, sx: &[(usize, usize, u32)], sy: &[(usize, usize, u32)], cx: usize, cw: usize,
                ch: usize, first: usize, rows: usize, width: usize, cstride: usize,
                y_out: &mut [u8], u_out: &mut [u8], v_out: &mut [u8]) {
    let data = &frame.data;
    let stride = frame.stride;
    let pixel = |x: usize, y: usize| -> (u32, u32, u32) {
        let at = y * stride + x * 4;
        (data[at] as u32, data[at + 1] as u32, data[at + 2] as u32)
    };
    let sample = |x: usize, y: usize| -> (u32, u32, u32) {
        if same {
            return pixel(x, y);
        }
        let (x0, x1, fx) = sx[x];
        let (y0, y1, fy) = sy[y];
        let (a, b, c, d) = (pixel(x0, y0), pixel(x1, y0), pixel(x0, y1), pixel(x1, y1));
        let mix = |p: u32, q: u32, r: u32, s: u32| {
            let top = p * (256 - fx) + q * fx;
            let bottom = r * (256 - fx) + s * fx;
            (top * (256 - fy) + bottom * fy + (1 << 15)) >> 16
        };
        (mix(a.0, b.0, c.0, d.0), mix(a.1, b.1, c.1, d.1), mix(a.2, b.2, c.2, d.2))
    };
    for top in (0..rows).step_by(2) {
        let y = first + top;
        for x in (0..cw).step_by(2) {
            let (mut sb, mut sg, mut sr) = (0u32, 0u32, 0u32);
            for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                let (xx, yy) = ((x + dx).min(cw - 1), (y + dy).min(ch - 1));
                let (b, g, r) = sample(xx, yy);
                let row = (r_of(yy, first)).min(rows - 1);
                y_out[row * width + cx + xx] = luma(b, g, r);
                sb += b;
                sg += g;
                sr += r;
            }
            let (b, g, r) = (sb as i32 / 4, sg as i32 / 4, sr as i32 / 4);
            let u = ((-26 * r - 86 * g + 112 * b + 128) >> 8) + 128;
            let v = ((112 * r - 102 * g - 10 * b + 128) >> 8) + 128;
            let at = (r_of(y, first) / 2) * cstride + (cx + x) / 2;
            u_out[at] = u.clamp(16, 240) as u8;
            v_out[at] = v.clamp(16, 240) as u8;
        }
    }
}

/// A content row's place in its band.
#[inline]
fn r_of(y: usize, first: usize) -> usize {
    y - first
}

fn map(d: usize, dst: usize, src: usize) -> (usize, usize, u32) {
    let at = ((d as f64 + 0.5) * src as f64 / dst as f64 - 0.5).max(0.0);
    let i = (at as usize).min(src - 1);
    (i, (i + 1).min(src - 1), ((at - i as f64) * 256.0) as u32)
}

pub struct H264 {
    encoder: OpenH264,
    fps: f32,
}

impl H264 {
    pub fn new(kbps: u32, fps: f32) -> Result<H264, String> {
        let config = EncoderConfig::new()
            .set_bitrate_bps(kbps * 1000)
            .max_frame_rate(fps)
            .enable_skip_frame(false)
            .rate_control_mode(RateControlMode::Bitrate)
            .usage_type(if std::env::var("PLUSONE_H264_SCREEN").as_deref() == Ok("1") {
                UsageType::ScreenContentRealTime
            } else {
                UsageType::CameraVideoRealTime
            })
            .set_multiple_thread_idc(std::env::var("PLUSONE_H264_THREADS").ok().and_then(|t| t.parse().ok()).unwrap_or(0));
        let encoder = OpenH264::with_api_config(OpenH264API::from_source(), config).map_err(|e| e.to_string())?;
        Ok(H264 { encoder, fps })
    }

    /// The frame encoded: (Annex B bytes, whether it is a keyframe); None if
    /// the encoder made nothing of it.
    pub fn encode(&mut self, picture: &I420) -> Result<Option<(Vec<u8>, bool)>, String> {
        let stream = self.encoder.encode(picture).map_err(|e| e.to_string())?;
        let key = matches!(stream.frame_type(), FrameType::IDR | FrameType::I);
        if matches!(stream.frame_type(), FrameType::Skip | FrameType::Invalid) {
            return Ok(None);
        }
        let data = stream.to_vec();
        Ok(if data.is_empty() { None } else { Some((data, key)) })
    }

    pub fn keyframe(&mut self) {
        self.encoder.force_intra_frame();
    }

    /// Another bitrate: a new encoder (OpenH264 takes none while it runs),
    /// whose first frame is a keyframe.
    pub fn set_kbps(&mut self, kbps: u32) -> Result<(), String> {
        *self = H264::new(kbps, self.fps)?;
        Ok(())
    }
}

/// The encoder used: the GPU's (Media Foundation) where there is one,
/// else OpenH264. PLUSONE_ENCODER=software: OpenH264 always.
pub enum Encoder {
    Hardware(crate::mf::MfH264),
    Software(H264, u32),
}

impl Encoder {
    pub fn new(width: usize, height: usize, fps: u32, kbps: u32) -> Result<Encoder, String> {
        if std::env::var("PLUSONE_ENCODER").as_deref() != Ok("software") {
            match crate::mf::MfH264::new(width, height, fps, kbps) {
                Ok(encoder) => return Ok(Encoder::Hardware(encoder)),
                Err(e) => eprintln!("display: no hardware encoder ({e}): OpenH264"),
            }
        }
        Ok(Encoder::Software(H264::new(kbps, fps as f32)?, kbps))
    }

    pub fn name(&self) -> String {
        match self {
            Encoder::Hardware(e) => e.name.clone(),
            Encoder::Software(..) => "OpenH264 (software)".into(),
        }
    }

    /// The frames encoded by now: (Annex B, keyframe, when captured).
    pub fn encode(&mut self, picture: &I420, captured: i64) -> Result<Vec<crate::mf::Encoded>, String> {
        match self {
            Encoder::Hardware(e) => e.encode(picture, captured),
            Encoder::Software(e, _) => Ok(e.encode(picture)?.map(|(data, key)| (data, key, captured)).into_iter().collect()),
        }
    }

    pub fn keyframe(&mut self) {
        match self {
            Encoder::Hardware(e) => e.keyframe(),
            Encoder::Software(e, _) => e.keyframe(),
        }
    }

    pub fn set_kbps(&mut self, kbps: u32) -> Result<(), String> {
        match self {
            Encoder::Hardware(e) => {
                e.set_kbps(kbps);
                Ok(())
            }
            Encoder::Software(e, now) => {
                // A new encoder for OpenH264: only for a change worth a keyframe.
                if kbps.abs_diff(*now) * 4 > *now {
                    e.set_kbps(kbps)?;
                    *now = kbps;
                }
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_monitor_of_other_proportions_is_centred_with_a_border() {
        assert_eq!(content_rect((1920, 1080), (1920, 1200)), (0, 60, 1920, 1080));
        assert_eq!(content_rect((2560, 1600), (1920, 1200)), (0, 0, 1920, 1200));
        let (x, y, w, h) = content_rect((1600, 1200), (1920, 1200));
        assert_eq!((y, h), (0, 1200));
        assert_eq!(x * 2 + w, 1920);
    }

    #[test]
    fn white_and_black_convert_to_the_limits() {
        let frame = Frame { width: 2, height: 2, stride: 8, data: vec![255; 16] };
        let mut picture = I420::new(2, 2);
        convert(&frame, &mut picture, (0, 0, 2, 2));
        assert_eq!(picture.y, vec![235; 4]);
        assert_eq!((picture.u[0], picture.v[0]), (128, 128));
        let frame = Frame { width: 2, height: 2, stride: 8, data: vec![0; 16] };
        convert(&frame, &mut picture, (0, 0, 2, 2));
        assert_eq!(picture.y, vec![16; 4]);
    }
}

#[cfg(test)]
mod speed {
    use super::*;

    #[test]
    #[ignore]
    fn convert_speed() {
        let (w, h) = (3440usize, 1440usize);
        let frame = Frame { width: w as u32, height: h as u32, stride: w * 4, data: (0..w * h * 4).map(|i| (i * 7) as u8).collect() };
        let mut picture = I420::new(1920, 1200);
        let content = content_rect((w as u32, h as u32), (1920, 1200));
        for _ in 0..3 {
            let t = std::time::Instant::now();
            for _ in 0..20 {
                convert(&frame, &mut picture, content);
            }
            println!("scaled: {:.2} ms", t.elapsed().as_secs_f64() * 1000.0 / 20.0);
        }
        let frame = Frame { width: 1920, height: 1200, stride: 1920 * 4, data: vec![100; 1920 * 1200 * 4] };
        let t = std::time::Instant::now();
        for _ in 0..20 {
            convert(&frame, &mut picture, (0, 0, 1920, 1200));
        }
        println!("1:1: {:.2} ms", t.elapsed().as_secs_f64() * 1000.0 / 20.0);
    }
}
