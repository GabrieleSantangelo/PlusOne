//! H.264 by the GPU, through Media Foundation's hardware encoders (NVIDIA's
//! NVENC, Intel's Quick Sync, AMD's AMF: each ships one as an MFT with its
//! driver), as appdisplay.py prefers Intel's, then NVENC, then VA-API on
//! Linux. Low-latency mode, constant bitrate, a keyframe when asked.
//!
//! A hardware MFT is asynchronous: it says when it wants a frame
//! (METransformNeedInput) and when one is encoded (METransformHaveOutput).
//! encode() hands it a frame once it wants one and returns what came out
//! by then: with low latency, that frame.

use crate::encode::I420;
use std::collections::HashMap;
use std::mem::ManuallyDrop;
use std::time::{Duration, Instant};
use windows::core::{Interface, GUID, PWSTR, VARIANT};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, COINIT_MULTITHREADED};

/// A frame encoded: Annex B bytes, whether it is a keyframe, when its
/// picture was captured (as given to encode()).
pub type Encoded = (Vec<u8>, bool, i64);

pub struct MfH264 {
    pub name: String,
    transform: IMFTransform,
    events: IMFMediaEventGenerator,
    codec: Option<ICodecAPI>,
    width: usize,
    height: usize,
    fps: u32,
    /// Frames it asked for and was not given yet.
    wanted: u32,
    /// Each frame given, by its sample time: when it was captured.
    captured: HashMap<i64, i64>,
    count: i64,
    provides_samples: bool,
    output_size: u32,
    nv12: Vec<u8>,
}

// Used by the one streaming thread that made it (an MTA one).
unsafe impl Send for MfH264 {}

fn hr(context: &str) -> impl Fn(windows::core::Error) -> String + '_ {
    move |e| format!("{context}: {e}")
}

fn activate_name(activate: &IMFActivate) -> String {
    let mut name = PWSTR::null();
    let mut length = 0u32;
    unsafe {
        if activate.GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut name, &mut length).is_ok() {
            let text = name.to_string().unwrap_or_default();
            CoTaskMemFree(Some(name.0 as *const _));
            return text;
        }
    }
    "a hardware encoder".into()
}

/// The hardware H.264 encoders there are, best first (Media Foundation's
/// own order); PLUSONE_ENCODER (a part of a name: "nvidia", "intel") first.
pub fn encoders() -> Result<Vec<(String, IMFActivate)>, String> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        MFStartup(MF_VERSION, MFSTARTUP_FULL).map_err(hr("MFStartup"))?;
    }
    let input = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_NV12 };
    let output = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_H264 };
    let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    unsafe {
        MFTEnumEx(MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
                  Some(&input), Some(&output), &mut list, &mut count).map_err(hr("MFTEnumEx"))?;
    }
    let mut found = Vec::new();
    for i in 0..count as usize {
        if let Some(activate) = unsafe { (*list.add(i)).take() } {
            found.push((activate_name(&activate), activate));
        }
    }
    if !list.is_null() {
        unsafe { CoTaskMemFree(Some(list as *const _)) };
    }
    if let Ok(wanted) = std::env::var("PLUSONE_ENCODER") {
        let wanted = wanted.to_lowercase();
        found.sort_by_key(|(name, _)| !name.to_lowercase().contains(&wanted));
    }
    Ok(found)
}

fn media_type(subtype: &GUID, width: usize, height: usize, fps: u32) -> Result<IMFMediaType, String> {
    unsafe {
        let t = MFCreateMediaType().map_err(hr("MFCreateMediaType"))?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).map_err(hr("type"))?;
        t.SetGUID(&MF_MT_SUBTYPE, subtype).map_err(hr("subtype"))?;
        t.SetUINT64(&MF_MT_FRAME_SIZE, ((width as u64) << 32) | height as u64).map_err(hr("size"))?;
        t.SetUINT64(&MF_MT_FRAME_RATE, ((fps as u64) << 32) | 1).map_err(hr("rate"))?;
        t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1).map_err(hr("aspect"))?;
        t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32).map_err(hr("interlace"))?;
        Ok(t)
    }
}

impl MfH264 {
    /// The first hardware encoder that takes this size, rate and bitrate.
    pub fn new(width: usize, height: usize, fps: u32, kbps: u32) -> Result<MfH264, String> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(MF_VERSION, MFSTARTUP_FULL).map_err(hr("MFStartup"))?;
        }
        let mut why = Vec::new();
        for (name, activate) in encoders()? {
            match Self::open(&name, &activate, width, height, fps, kbps) {
                Ok(encoder) => return Ok(encoder),
                Err(e) => {
                    eprintln!("display: {name} cannot encode this ({e}): the next one");
                    why.push(format!("{name}: {e}"));
                }
            }
        }
        Err(if why.is_empty() { "no hardware H.264 encoder".into() } else { why.join("; ") })
    }

    fn open(name: &str, activate: &IMFActivate, width: usize, height: usize, fps: u32, kbps: u32) -> Result<MfH264, String> {
        unsafe {
            let transform: IMFTransform = activate.ActivateObject().map_err(hr("ActivateObject"))?;
            let attributes = transform.GetAttributes().map_err(hr("GetAttributes"))?;
            attributes.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1).map_err(hr("async unlock"))?;
            let _ = attributes.SetUINT32(&MF_LOW_LATENCY, 1);
            let codec: Option<ICodecAPI> = transform.cast().ok();
            if let Some(codec) = &codec {
                let _ = codec.SetValue(&CODECAPI_AVLowLatencyMode, &VARIANT::from(true));
                let _ = codec.SetValue(&CODECAPI_AVEncCommonRateControlMode, &VARIANT::from(eAVEncCommonRateControlMode_CBR.0 as u32));
                let _ = codec.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &VARIANT::from(kbps * 1000));
                // Keyframes when the tablet asks (and every 10 s at most apart).
                let _ = codec.SetValue(&CODECAPI_AVEncMPVGOPSize, &VARIANT::from(fps * 10));
                let _ = codec.SetValue(&CODECAPI_AVEncMPVDefaultBPictureCount, &VARIANT::from(0u32));
            }
            let output = media_type(&MFVideoFormat_H264, width, height, fps)?;
            output.SetUINT32(&MF_MT_AVG_BITRATE, kbps * 1000).map_err(hr("bitrate"))?;
            output.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32).map_err(hr("profile"))?;
            transform.SetOutputType(0, &output, 0).map_err(hr("SetOutputType"))?;
            let input = media_type(&MFVideoFormat_NV12, width, height, fps)?;
            transform.SetInputType(0, &input, 0).map_err(hr("SetInputType (NV12)"))?;
            let info = transform.GetOutputStreamInfo(0).map_err(hr("GetOutputStreamInfo"))?;
            let provides_samples = info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32
                | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32) != 0;
            let events: IMFMediaEventGenerator = transform.cast().map_err(hr("not an asynchronous MFT"))?;
            transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0).map_err(hr("flush"))?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0).map_err(hr("begin streaming"))?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0).map_err(hr("start of stream"))?;
            Ok(MfH264 {
                name: name.to_owned(), transform, events, codec, width, height, fps, wanted: 0,
                captured: HashMap::new(), count: 0, provides_samples, output_size: info.cbSize.max(1 << 20),
                nv12: vec![0; width * height * 3 / 2],
            })
        }
    }

    pub fn keyframe(&mut self) {
        if let Some(codec) = &self.codec {
            unsafe {
                let _ = codec.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &VARIANT::from(1u32));
            }
        }
    }

    pub fn set_kbps(&mut self, kbps: u32) {
        if let Some(codec) = &self.codec {
            unsafe {
                let _ = codec.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &VARIANT::from(kbps * 1000));
            }
        }
    }

    /// The events that are there now (wait: until one comes); the frames
    /// encoded among them into out.
    fn drain(&mut self, wait: bool, out: &mut Vec<Encoded>) -> Result<bool, String> {
        let flags = if wait { MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0) } else { MF_EVENT_FLAG_NO_WAIT };
        let event = match unsafe { self.events.GetEvent(flags) } {
            Ok(event) => event,
            Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => return Ok(false),
            Err(e) => return Err(format!("GetEvent: {e}")),
        };
        let kind = unsafe { event.GetType() }.map_err(hr("event"))?;
        if kind == METransformNeedInput.0 as u32 {
            self.wanted += 1;
        } else if kind == METransformHaveOutput.0 as u32 {
            if let Some(encoded) = self.output()? {
                out.push(encoded);
            }
        }
        Ok(true)
    }

    fn output(&mut self) -> Result<Option<Encoded>, String> {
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
                    // The encoder's own output type, again (NVENC says so at its start).
                    let t = self.transform.GetOutputAvailableType(0, 0).map_err(hr("GetOutputAvailableType"))?;
                    self.transform.SetOutputType(0, &t, 0).map_err(hr("SetOutputType"))?;
                    return Ok(None);
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
                Err(e) => return Err(format!("ProcessOutput: {e}")),
            }
            let Some(sample) = sample else { return Ok(None) };
            let key = sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0;
            let time = sample.GetSampleTime().unwrap_or(0);
            let buffer = sample.ConvertToContiguousBuffer().map_err(hr("ConvertToContiguousBuffer"))?;
            let mut data = std::ptr::null_mut();
            let mut length = 0u32;
            buffer.Lock(&mut data, None, Some(&mut length)).map_err(hr("Lock"))?;
            let bytes = std::slice::from_raw_parts(data, length as usize).to_vec();
            let _ = buffer.Unlock();
            let captured = self.captured.remove(&time).unwrap_or(0);
            self.captured.retain(|t, _| *t > time);
            Ok(Some((bytes, key, captured)))
        }
    }

    /// The picture given to the encoder (once it wants one), and the frames
    /// it encoded by then: with low latency, this one, within a few ms.
    pub fn encode(&mut self, picture: &I420, captured: i64) -> Result<Vec<Encoded>, String> {
        let mut out = Vec::new();
        while self.drain(false, &mut out)? {}
        let started = Instant::now();
        while self.wanted == 0 {
            if started.elapsed() > Duration::from_secs(1) {
                return Err(format!("{} wants no frame", self.name));
            }
            self.drain(true, &mut out)?;
        }
        self.to_nv12(picture);
        let time = self.count * 10_000_000 / self.fps.max(1) as i64;
        self.count += 1;
        unsafe {
            let buffer = MFCreateMemoryBuffer(self.nv12.len() as u32).map_err(hr("MFCreateMemoryBuffer"))?;
            let mut data = std::ptr::null_mut();
            buffer.Lock(&mut data, None, None).map_err(hr("Lock"))?;
            std::ptr::copy_nonoverlapping(self.nv12.as_ptr(), data, self.nv12.len());
            let _ = buffer.Unlock();
            buffer.SetCurrentLength(self.nv12.len() as u32).map_err(hr("SetCurrentLength"))?;
            let sample = MFCreateSample().map_err(hr("MFCreateSample"))?;
            sample.AddBuffer(&buffer).map_err(hr("AddBuffer"))?;
            sample.SetSampleTime(time).map_err(hr("SetSampleTime"))?;
            sample.SetSampleDuration(10_000_000 / self.fps.max(1) as i64).map_err(hr("SetSampleDuration"))?;
            self.transform.ProcessInput(0, &sample, 0).map_err(hr("ProcessInput"))?;
        }
        self.wanted -= 1;
        self.captured.insert(time, captured);
        // Its output, for a few ms (low latency: one frame in, one out).
        let started = Instant::now();
        while out.is_empty() && started.elapsed() < Duration::from_millis(30) {
            if !self.drain(false, &mut out)? {
                std::thread::sleep(Duration::from_micros(500));
            }
        }
        Ok(out)
    }

    fn to_nv12(&mut self, picture: &I420) {
        let (w, h) = (self.width, self.height);
        self.nv12[..w * h].copy_from_slice(&picture.y[..w * h]);
        let cw = w / 2;
        let uv = &mut self.nv12[w * h..];
        for row in 0..h / 2 {
            for x in 0..cw {
                uv[row * w + 2 * x] = picture.u[row * cw + x];
                uv[row * w + 2 * x + 1] = picture.v[row * cw + x];
            }
        }
    }
}

impl Drop for MfH264 {
    fn drop(&mut self) {
        unsafe {
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
        }
    }
}
