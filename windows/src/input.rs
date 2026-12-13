//! The tablet's fingers and S Pen onto the monitor shown, as Windows' own
//! touch and pen (synthetic pointer injection, Windows 10 1809 and later):
//! no driver. The pen arrives with its pressure (4096 levels, Windows takes
//! 1024), tilt, barrel button, eraser and hover; programs that take Windows
//! Ink (Krita, Photoshop, OneNote, the browsers) see a real pen. The
//! fingers are touch where they land: Windows' own gestures (tap, drag to
//! scroll, pinch, press and hold for the right button).
//!
//! An INPUT packet (DisplayInput.kt; appdisplay.py Input.packet): the kind
//! (6), how many fingers, for each its id and x, y (u16 BE, 0..65535 of the
//! picture), then how many pen samples and each sample's 9 bytes (the S
//! Pen's HID report after its id: bits, x, y, pressure as u16 LE (x, y
//! 0..32767, pressure 0..4096), tilt x, y as i8).

use std::collections::BTreeMap;
use windows::Win32::Foundation::{POINT, RECT};
use windows::Win32::UI::Controls::{
    CreateSyntheticPointerDevice, DestroySyntheticPointerDevice, HSYNTHETICPOINTERDEVICE,
    POINTER_FEEDBACK_DEFAULT, POINTER_TYPE_INFO, POINTER_TYPE_INFO_0,
};
use windows::Win32::UI::Input::Pointer::{
    InjectSyntheticPointerInput, POINTER_FLAGS, POINTER_FLAG_DOWN, POINTER_FLAG_FIRSTBUTTON, POINTER_FLAG_INCONTACT, POINTER_FLAG_INRANGE,
    POINTER_FLAG_SECONDBUTTON, POINTER_FLAG_UP, POINTER_FLAG_UPDATE, POINTER_INFO, POINTER_PEN_INFO, POINTER_TOUCH_INFO,
};
use windows::Win32::UI::WindowsAndMessaging::{PT_PEN, PT_TOUCH};

pub const INPUT: u8 = 6;
const FINGER: usize = 5;
const PEN_SAMPLE: usize = 9;
const MAX_FINGERS: u8 = 10;
const TOUCH_MAX: f64 = 65535.0;
const AXIS_MAX: f64 = 32767.0;
const PRESSURE_MAX: f64 = 4096.0;
pub const TIP: u8 = 0x01;
pub const BARREL: u8 = 0x02;
pub const INVERT: u8 = 0x04;
pub const ERASER: u8 = 0x08;
pub const IN_RANGE: u8 = 0x10;

// Windows' pen info flags and masks (winuser.h).
const PEN_FLAG_BARREL: u32 = 0x1;
const PEN_FLAG_INVERTED: u32 = 0x2;
const PEN_FLAG_ERASER: u32 = 0x4;
const PEN_MASK_PRESSURE: u32 = 0x1;
const PEN_MASK_TILT_X: u32 = 0x4;
const PEN_MASK_TILT_Y: u32 = 0x8;
const TOUCH_MASK_CONTACTAREA: u32 = 0x1;

/// Where the picture's points are on the desktop: the monitor's rectangle
/// (physical pixels), and the part of the picture it fills (fractions: the
/// rest is a border, where the monitor's proportions are not the tablet's).
#[derive(Clone, Copy, Debug)]
pub struct Mapping {
    pub monitor: RECT,
    pub content: (f64, f64, f64, f64),
}

impl Mapping {
    pub fn point(&self, fx: f64, fy: f64) -> POINT {
        let (cx, cy, cw, ch) = self.content;
        let u = ((fx - cx) / cw).clamp(0.0, 1.0);
        let v = ((fy - cy) / ch).clamp(0.0, 1.0);
        let w = (self.monitor.right - self.monitor.left - 1) as f64;
        let h = (self.monitor.bottom - self.monitor.top - 1) as f64;
        POINT { x: self.monitor.left + (u * w).round() as i32, y: self.monitor.top + (v * h).round() as i32 }
    }
}

/// A pen sample.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PenSample {
    pub bits: u8,
    pub x: f64,
    pub y: f64,
    pub pressure: f64,
    pub tilt: (i8, i8),
}

/// An INPUT packet: the fingers ({id: (x, y)} as fractions of the
/// picture) and the pen's samples; None if it is not a well-formed one.
pub fn parse(body: &[u8]) -> Option<(BTreeMap<u8, (f64, f64)>, Vec<PenSample>)> {
    if body.len() < 3 || body[0] != INPUT || body[1] > MAX_FINGERS {
        return None;
    }
    let count = body[1] as usize;
    let mut at = 2;
    let mut fingers = BTreeMap::new();
    for _ in 0..count {
        let f = body.get(at..at + FINGER)?;
        let x = u16::from_be_bytes([f[1], f[2]]) as f64 / TOUCH_MAX;
        let y = u16::from_be_bytes([f[3], f[4]]) as f64 / TOUCH_MAX;
        fingers.insert(f[0], (x, y));
        at += FINGER;
    }
    let samples = *body.get(at)? as usize;
    at += 1;
    if body.len() != at + samples * PEN_SAMPLE {
        return None;
    }
    let pen = (0..samples).map(|i| {
        let s = &body[at + i * PEN_SAMPLE..at + (i + 1) * PEN_SAMPLE];
        PenSample {
            bits: s[0],
            x: u16::from_le_bytes([s[1], s[2]]) as f64 / AXIS_MAX,
            y: u16::from_le_bytes([s[3], s[4]]) as f64 / AXIS_MAX,
            pressure: (u16::from_le_bytes([s[5], s[6]]) as f64 / PRESSURE_MAX).min(1.0),
            tilt: (s[7] as i8, s[8] as i8),
        }
    }).collect();
    Some((fingers, pen))
}

/// Windows' synthetic touch and pen devices, made on first use.
pub struct Injector {
    pub mapping: Mapping,
    touch: Option<HSYNTHETICPOINTERDEVICE>,
    pen: Option<HSYNTHETICPOINTERDEVICE>,
    /// The fingers touching now, by the tablet's ids: where, last.
    fingers: BTreeMap<u8, POINT>,
    /// The pen's last state: in range, touching, where.
    pen_last: Option<(bool, bool, POINT)>,
    failed: bool,
}

// The handles are only used from the input thread that owns the injector.
unsafe impl Send for Injector {}

impl Injector {
    pub fn new(mapping: Mapping) -> Injector {
        Injector { mapping, touch: None, pen: None, fingers: BTreeMap::new(), pen_last: None, failed: false }
    }

    fn device(slot: &mut Option<HSYNTHETICPOINTERDEVICE>, kind: windows::Win32::UI::WindowsAndMessaging::POINTER_INPUT_TYPE,
              count: u32) -> Option<HSYNTHETICPOINTERDEVICE> {
        if slot.is_none() {
            match unsafe { CreateSyntheticPointerDevice(kind, count, POINTER_FEEDBACK_DEFAULT) } {
                Ok(device) => *slot = Some(device),
                Err(e) => {
                    eprintln!("input: no synthetic pointer device ({e})");
                    return None;
                }
            }
        }
        *slot
    }

    fn report(&mut self, what: &str, result: windows::core::Result<()>) {
        if let Err(e) = result {
            if !self.failed {
                eprintln!("input: the {what} was not injected ({e})");
                self.failed = true;
            }
        } else {
            self.failed = false;
        }
    }

    /// What touches the screen now (fractions of the picture): the fingers
    /// that came down, moved and lifted since the last packet.
    pub fn touch(&mut self, fingers: &BTreeMap<u8, (f64, f64)>) {
        if fingers.is_empty() && self.fingers.is_empty() {
            return;
        }
        let Some(device) = Self::device(&mut self.touch, PT_TOUCH, MAX_FINGERS as u32) else { return };
        let mut infos = Vec::new();
        let mut now = BTreeMap::new();
        for (id, (x, y)) in fingers {
            let point = self.mapping.point(*x, *y);
            let flags = if self.fingers.contains_key(id) {
                POINTER_FLAG_UPDATE | POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT
            } else {
                POINTER_FLAG_DOWN | POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT
            };
            infos.push(touch_info(*id as u32, point, flags));
            now.insert(*id, point);
        }
        for (id, point) in &self.fingers {
            if !fingers.contains_key(id) {
                infos.push(touch_info(*id as u32, *point, POINTER_FLAG_UP));
            }
        }
        self.fingers = now;
        let result = unsafe { InjectSyntheticPointerInput(device, &infos) };
        self.report("touch", result);
    }

    /// One pen sample.
    pub fn pen(&mut self, sample: &PenSample) {
        let Some(device) = Self::device(&mut self.pen, PT_PEN, 1) else { return };
        let point = self.mapping.point(sample.x, sample.y);
        let in_range = sample.bits & IN_RANGE != 0;
        let touching = in_range && sample.bits & TIP != 0;
        let (was_in_range, was_touching) = self.pen_last.map_or((false, false), |(r, t, _)| (r, t));
        if !in_range && !was_in_range {
            return;
        }
        let mut flags = POINTER_FLAGS(0);
        if in_range {
            flags |= POINTER_FLAG_INRANGE;
        }
        if touching {
            flags |= POINTER_FLAG_INCONTACT | POINTER_FLAG_FIRSTBUTTON;
            if sample.bits & BARREL != 0 {
                flags |= POINTER_FLAG_SECONDBUTTON;
            }
        }
        flags |= if touching && !was_touching {
            POINTER_FLAG_DOWN
        } else if !touching && was_touching {
            POINTER_FLAG_UP
        } else {
            POINTER_FLAG_UPDATE
        };
        let mut pen_flags = 0;
        if sample.bits & BARREL != 0 {
            pen_flags |= PEN_FLAG_BARREL;
        }
        if sample.bits & INVERT != 0 {
            pen_flags |= PEN_FLAG_INVERTED;
        }
        if sample.bits & ERASER != 0 {
            pen_flags |= PEN_FLAG_ERASER;
        }
        let info = POINTER_TYPE_INFO {
            r#type: PT_PEN,
            Anonymous: POINTER_TYPE_INFO_0 {
                penInfo: POINTER_PEN_INFO {
                    pointerInfo: POINTER_INFO {
                        pointerType: PT_PEN,
                        pointerId: 0,
                        pointerFlags: flags,
                        ptPixelLocation: point,
                        ..Default::default()
                    },
                    penFlags: pen_flags,
                    penMask: PEN_MASK_PRESSURE | PEN_MASK_TILT_X | PEN_MASK_TILT_Y,
                    pressure: if touching { (sample.pressure * 1024.0).round().clamp(1.0, 1024.0) as u32 } else { 0 },
                    rotation: 0,
                    tiltX: sample.tilt.0 as i32,
                    tiltY: sample.tilt.1 as i32,
                },
            },
        };
        let result = unsafe { InjectSyntheticPointerInput(device, &[info]) };
        self.report("pen", result);
        self.pen_last = if in_range { Some((true, touching, point)) } else { None };
    }

    pub fn pen_in_range(&self) -> bool {
        self.pen_last.is_some()
    }

    pub fn touching(&self) -> bool {
        !self.fingers.is_empty()
    }

    /// Whatever touches, lifted (nothing heard from the tablet for a while).
    pub fn let_go(&mut self) {
        self.touch(&BTreeMap::new());
        self.pen_out();
    }

    /// The pen out of range where it last was (lifted first if it touched).
    fn pen_out(&mut self) {
        let Some(device) = self.pen else { return };
        let Some((_, touching, point)) = self.pen_last.take() else { return };
        let flags = if touching { POINTER_FLAG_UP } else { POINTER_FLAG_UPDATE };
        let info = POINTER_TYPE_INFO {
            r#type: PT_PEN,
            Anonymous: POINTER_TYPE_INFO_0 {
                penInfo: POINTER_PEN_INFO {
                    pointerInfo: POINTER_INFO { pointerType: PT_PEN, pointerFlags: flags, ptPixelLocation: point, ..Default::default() },
                    ..Default::default()
                },
            },
        };
        let result = unsafe { InjectSyntheticPointerInput(device, &[info]) };
        self.report("pen", result);
    }
}

impl Drop for Injector {
    fn drop(&mut self) {
        self.let_go();
        for device in [self.touch.take(), self.pen.take()].into_iter().flatten() {
            unsafe { DestroySyntheticPointerDevice(device) };
        }
    }
}

fn touch_info(id: u32, point: POINT, flags: POINTER_FLAGS) -> POINTER_TYPE_INFO {
    POINTER_TYPE_INFO {
        r#type: PT_TOUCH,
        Anonymous: POINTER_TYPE_INFO_0 {
            touchInfo: POINTER_TOUCH_INFO {
                pointerInfo: POINTER_INFO {
                    pointerType: PT_TOUCH,
                    pointerId: id,
                    pointerFlags: flags,
                    ptPixelLocation: point,
                    ..Default::default()
                },
                touchMask: TOUCH_MASK_CONTACTAREA,
                rcContact: RECT { left: point.x - 2, top: point.y - 2, right: point.x + 2, bottom: point.y + 2 },
                ..Default::default()
            },
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_packet_with_two_fingers_and_a_pen_sample() {
        let mut body = vec![INPUT, 2];
        body.extend_from_slice(&[0, 0, 0, 0xff, 0xff]);
        body.extend_from_slice(&[3, 0x80, 0, 0x40, 0]);
        body.push(1);
        body.extend_from_slice(&[TIP | IN_RANGE, 0xff, 0x7f, 0, 0, 0, 8, 10, 0xf6]);
        let (fingers, pen) = parse(&body).unwrap();
        assert_eq!(fingers[&0], (0.0, 1.0));
        assert!((fingers[&3].0 - 0.5).abs() < 0.01);
        assert_eq!(pen.len(), 1);
        assert_eq!(pen[0].x, 1.0);
        assert_eq!(pen[0].pressure, 0.5);
        assert_eq!(pen[0].tilt, (10, -10));
    }

    #[test]
    fn a_packet_cut_short_is_refused() {
        assert!(parse(&[INPUT, 1, 0, 0]).is_none());
        assert!(parse(&[INPUT, 0, 1, 0]).is_none());
        assert!(parse(&[INPUT, 11, 0]).is_none());
    }

    #[test]
    fn the_border_maps_to_the_monitors_edge() {
        let m = Mapping { monitor: RECT { left: 100, top: 0, right: 1100, bottom: 500 }, content: (0.1, 0.0, 0.8, 1.0) };
        assert_eq!(m.point(0.0, 0.0), POINT { x: 100, y: 0 });
        assert_eq!(m.point(0.5, 0.5).x, 100 + 500);
        assert_eq!(m.point(1.0, 1.0), POINT { x: 1099, y: 499 });
    }
}
