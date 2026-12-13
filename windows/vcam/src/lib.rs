//! Plus One's virtual camera: a media source that Windows 11's Frame Server
//! loads (MFCreateVirtualCamera, made by Plus One while it runs), showing the
//! tablet's camera to every program as a webcam of its own.
//!
//! The Frame Server is a service: this DLL runs there, not in Plus One. The
//! pictures come through shared memory (vcam_shared.rs): Plus One is told
//! when a program watches the camera and at which size, and writes the
//! tablet's pictures; while it writes none, the camera is black.
//!
//! The shape is that of Microsoft's virtual camera documentation and of
//! smourier/VCamSample (MIT): an IMFActivate under our CLSID, registered in
//! HKLM (regsvr32, as administrator), whose ActivateObject gives the media
//! source; one stream, NV12, its samples from the allocator the Frame
//! Server provides, one for each RequestSample.

#![allow(non_snake_case)]

#[allow(dead_code)]
#[path = "../../src/vcam_shared.rs"]
mod shared;

use shared::Shared;
use std::ffi::c_void;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::Mutex;
use windows_core::AsImpl;
use windows::core::{implement, IUnknown, Interface, GUID, HRESULT, PCWSTR, PROPVARIANT, PWSTR};
use windows::Win32::Foundation::{BOOL, CLASS_E_CLASSNOTAVAILABLE, CLASS_E_NOAGGREGATION, E_FAIL, E_POINTER, HMODULE, S_FALSE, S_OK};
use windows::Win32::Media::KernelStreaming::{IKsControl, IKsControl_Impl, KSIDENTIFIER, PINNAME_VIDEO_CAPTURE};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{IClassFactory, IClassFactory_Impl};
use windows::Win32::System::LibraryLoader::GetModuleFileNameW;
use windows::Win32::System::Registry::*;

/// {6a5d3e0c-1b7f-4d2a-9c11-50f1a2b3c4d5}: Plus One's virtual camera.
pub const CLSID_PLUSONE_CAMERA: GUID = GUID::from_u128(0x6a5d3e0c_1b7f_4d2a_9c11_50f1a2b3c4d5);
/// The sizes offered, the first the default (devices.py QUALITIES).
const SIZES: [(u32, u32); 2] = [(1280, 720), (1920, 1080)];
const FPS: u32 = 30;
/// HRESULT_FROM_WIN32(ERROR_SET_NOT_FOUND): no property sets here.
const SET_NOT_FOUND: HRESULT = HRESULT(0x8007_0490_u32 as i32);

static MODULE: AtomicIsize = AtomicIsize::new(0);

fn guid_text(guid: &GUID) -> String {
    format!("{{{guid:?}}}")
}

fn media_type(width: u32, height: u32) -> windows::core::Result<IMFMediaType> {
    unsafe {
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        t.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
        t.SetUINT64(&MF_MT_FRAME_SIZE, ((width as u64) << 32) | height as u64)?;
        t.SetUINT64(&MF_MT_FRAME_RATE, ((FPS as u64) << 32) | 1)?;
        t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1)?;
        t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        t.SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1)?;
        t.SetUINT32(&MF_MT_DEFAULT_STRIDE, width)?;
        t.SetUINT32(&MF_MT_SAMPLE_SIZE, width * height * 3 / 2)?;
        t.SetUINT32(&MF_MT_AVG_BITRATE, width * height * 3 / 2 * 8 * FPS)?;
        Ok(t)
    }
}

// ---------------------------------------------------------------- the stream

struct StreamState {
    allocator: Option<IMFVideoSampleAllocatorEx>,
    state: MF_STREAM_STATE,
    size: (u32, u32),
    source: Option<IMFMediaSource>,
    shut: bool,
    /// When the next picture is due (MFGetSystemTime's 100 ns): a program
    /// that asks again at once waits for it, so the camera goes at FPS.
    due: i64,
}

#[implement(IMFMediaStream2, IKsControl)]
struct Stream {
    queue: IMFMediaEventQueue,
    descriptor: IMFStreamDescriptor,
    attributes: IMFAttributes,
    state: Mutex<StreamState>,
    shared: Mutex<Option<Shared>>,
}

impl Stream {
    fn new() -> windows::core::Result<Stream> {
        unsafe {
            let types: Vec<Option<IMFMediaType>> = SIZES.iter().map(|(w, h)| media_type(*w, *h).ok()).collect();
            let descriptor = MFCreateStreamDescriptor(0, &types)?;
            let handler = descriptor.GetMediaTypeHandler()?;
            handler.SetCurrentMediaType(types[0].as_ref().unwrap())?;
            let mut attributes = None;
            MFCreateAttributes(&mut attributes, 4)?;
            let attributes = attributes.unwrap();
            for a in [&attributes, &descriptor.cast::<IMFAttributes>()?] {
                a.SetGUID(&MF_DEVICESTREAM_STREAM_CATEGORY, &PINNAME_VIDEO_CAPTURE)?;
                a.SetUINT32(&MF_DEVICESTREAM_STREAM_ID, 0)?;
                a.SetUINT32(&MF_DEVICESTREAM_FRAMESERVER_SHARED, 1)?;
                a.SetUINT32(&MF_DEVICESTREAM_ATTRIBUTE_FRAMESOURCE_TYPES, MFFrameSourceTypes_Color.0 as u32)?;
            }
            Ok(Stream {
                queue: MFCreateEventQueue()?,
                descriptor,
                attributes,
                state: Mutex::new(StreamState { allocator: None, state: MF_STREAM_STATE_STOPPED, size: SIZES[0], source: None, shut: false, due: 0 }),
                shared: Mutex::new(None),
            })
        }
    }

    fn start(&self) -> windows::core::Result<()> {
        unsafe {
            let current = self.descriptor.GetMediaTypeHandler()?.GetCurrentMediaType()?;
            let size = current.GetUINT64(&MF_MT_FRAME_SIZE)?;
            let size = ((size >> 32) as u32, size as u32);
            let mut state = self.state.lock().unwrap();
            let allocator = state.allocator.clone().ok_or_else(|| windows::core::Error::from_hresult(MF_E_SHUTDOWN))?;
            allocator.InitializeSampleAllocator(10, &current)?;
            state.size = size;
            state.state = MF_STREAM_STATE_RUNNING;
            drop(state);
            self.watch(Some(size));
            self.queue.QueueEventParamVar(MEStreamStarted.0 as u32, &GUID::zeroed(), S_OK, std::ptr::null())
        }
    }

    fn stop(&self) -> windows::core::Result<()> {
        let mut state = self.state.lock().unwrap();
        if let Some(allocator) = &state.allocator {
            unsafe {
                let _ = allocator.UninitializeSampleAllocator();
            }
        }
        state.state = MF_STREAM_STATE_STOPPED;
        drop(state);
        self.watch(None);
        unsafe { self.queue.QueueEventParamVar(MEStreamStopped.0 as u32, &GUID::zeroed(), S_OK, std::ptr::null()) }
    }

    fn shutdown(&self) {
        self.watch(None);
        let mut state = self.state.lock().unwrap();
        state.shut = true;
        state.source = None;
        state.allocator = None;
        unsafe {
            let _ = self.queue.Shutdown();
        }
    }

    /// Plus One told whether the camera is watched, and at which size.
    fn watch(&self, size: Option<(u32, u32)>) {
        let mut shared = self.shared.lock().unwrap();
        if shared.is_none() {
            *shared = Shared::create().ok();
        }
        if let Some(shared) = shared.as_ref() {
            let header = shared.header();
            if let Some((w, h)) = size {
                header.wanted.store(shared::pack(w as usize, h as usize), Ordering::SeqCst);
            }
            header.watching.store(size.is_some() as u32, Ordering::SeqCst);
            header.camera_beat.store(shared::now_ms(), Ordering::SeqCst);
        }
    }

    /// The picture Plus One wrote, else black, into the sample's buffer.
    fn fill(&self, sample: &IMFSample, size: (u32, u32)) -> windows::core::Result<()> {
        let (w, h) = (size.0 as usize, size.1 as usize);
        unsafe {
            let buffer = sample.GetBufferByIndex(0)?;
            let mut copied = false;
            if let Ok(two) = buffer.cast::<IMF2DBuffer>() {
                let (mut line, mut pitch) = (std::ptr::null_mut(), 0i32);
                two.Lock2D(&mut line, &mut pitch)?;
                let pitch = pitch.unsigned_abs() as usize;
                copied = self.copy(line, pitch, w, h);
                let _ = two.Unlock2D();
            } else {
                let (mut data, mut max) = (std::ptr::null_mut(), 0u32);
                buffer.Lock(&mut data, Some(&mut max), None)?;
                if max as usize >= w * h * 3 / 2 {
                    copied = self.copy(data, w, w, h);
                }
                let _ = buffer.Unlock();
                buffer.SetCurrentLength((w * h * 3 / 2) as u32)?;
            }
            let _ = copied;
        }
        Ok(())
    }

    unsafe fn copy(&self, out: *mut u8, pitch: usize, w: usize, h: usize) -> bool {
        let shared = self.shared.lock().unwrap();
        if let Some(shared) = shared.as_ref() {
            shared.header().camera_beat.store(shared::now_ms(), Ordering::SeqCst);
            if shared.read(w, h, out, pitch) {
                return true;
            }
        }
        // Black: Y 16, UV 128.
        for row in 0..h {
            std::ptr::write_bytes(out.add(row * pitch), 16, w);
        }
        for row in h..h + h / 2 {
            std::ptr::write_bytes(out.add(row * pitch), 128, w);
        }
        false
    }
}

impl IMFMediaEventGenerator_Impl for Stream_Impl {
    fn GetEvent(&self, flags: MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS) -> windows::core::Result<IMFMediaEvent> {
        unsafe { self.queue.GetEvent(flags.0) }
    }
    fn BeginGetEvent(&self, callback: Option<&IMFAsyncCallback>, state: Option<&IUnknown>) -> windows::core::Result<()> {
        unsafe { self.queue.BeginGetEvent(callback, state) }
    }
    fn EndGetEvent(&self, result: Option<&IMFAsyncResult>) -> windows::core::Result<IMFMediaEvent> {
        unsafe { self.queue.EndGetEvent(result) }
    }
    fn QueueEvent(&self, met: u32, extended: *const GUID, status: HRESULT, value: *const PROPVARIANT) -> windows::core::Result<()> {
        unsafe { self.queue.QueueEventParamVar(met, extended, status, value) }
    }
}

impl IMFMediaStream_Impl for Stream_Impl {
    fn GetMediaSource(&self) -> windows::core::Result<IMFMediaSource> {
        self.state.lock().unwrap().source.clone().ok_or_else(|| windows::core::Error::from_hresult(MF_E_SHUTDOWN))
    }
    fn GetStreamDescriptor(&self) -> windows::core::Result<IMFStreamDescriptor> {
        Ok(self.descriptor.clone())
    }
    fn RequestSample(&self, token: Option<&IUnknown>) -> windows::core::Result<()> {
        let period = 10_000_000 / FPS as i64;
        let (allocator, size, due) = {
            let mut state = self.state.lock().unwrap();
            if state.shut {
                return Err(MF_E_SHUTDOWN.into());
            }
            let now = unsafe { MFGetSystemTime() };
            let due = if state.due > now && state.due - now <= period { state.due } else { now };
            state.due = due + period;
            (state.allocator.clone().ok_or_else(|| windows::core::Error::from_hresult(MF_E_SHUTDOWN))?, state.size, due)
        };
        unsafe {
            let wait = due - MFGetSystemTime();
            if wait > 0 {
                std::thread::sleep(std::time::Duration::from_nanos(wait as u64 * 100));
            }
            let sample = allocator.AllocateSample()?;
            sample.SetSampleTime(MFGetSystemTime())?;
            sample.SetSampleDuration(period)?;
            self.fill(&sample, size)?;
            if let Some(token) = token {
                sample.SetUnknown(&MFSampleExtension_Token, token)?;
            }
            self.queue.QueueEventParamUnk(MEMediaSample.0 as u32, &GUID::zeroed(), S_OK, &sample)
        }
    }
}

impl IMFMediaStream2_Impl for Stream_Impl {
    fn SetStreamState(&self, value: MF_STREAM_STATE) -> windows::core::Result<()> {
        let now = self.state.lock().unwrap().state;
        if now == value {
            return Ok(());
        }
        match value {
            MF_STREAM_STATE_STOPPED => self.stop(),
            MF_STREAM_STATE_RUNNING => self.start(),
            _ => Err(MF_E_INVALID_STATE_TRANSITION.into()),
        }
    }
    fn GetStreamState(&self) -> windows::core::Result<MF_STREAM_STATE> {
        Ok(self.state.lock().unwrap().state)
    }
}

impl IKsControl_Impl for Stream_Impl {
    fn KsProperty(&self, _: *const KSIDENTIFIER, _: u32, _: *mut c_void, _: u32, _: *mut u32) -> windows::core::Result<()> {
        Err(SET_NOT_FOUND.into())
    }
    fn KsMethod(&self, _: *const KSIDENTIFIER, _: u32, _: *mut c_void, _: u32, _: *mut u32) -> windows::core::Result<()> {
        Err(SET_NOT_FOUND.into())
    }
    fn KsEvent(&self, _: *const KSIDENTIFIER, _: u32, _: *mut c_void, _: u32, _: *mut u32) -> windows::core::Result<()> {
        Err(SET_NOT_FOUND.into())
    }
}

// ---------------------------------------------------------------- the source

#[implement(IMFMediaSourceEx, IMFGetService, IKsControl, IMFSampleAllocatorControl)]
struct Source {
    queue: IMFMediaEventQueue,
    attributes: IMFAttributes,
    presentation: IMFPresentationDescriptor,
    stream: IMFMediaStream2,
    stream_attributes: IMFAttributes,
    shut: Mutex<bool>,
}

/// The Rust side of the source's one stream.
fn stream_of(stream: &IMFMediaStream2) -> &Stream {
    unsafe { stream.as_impl() }
}

impl Source {
    fn new(from: &IMFAttributes) -> windows::core::Result<IMFMediaSource> {
        unsafe {
            let mut attributes = None;
            MFCreateAttributes(&mut attributes, 4)?;
            let attributes = attributes.unwrap();
            from.CopyAllItems(&attributes)?;
            let stream = Stream::new()?;
            let descriptor = stream.descriptor.clone();
            let stream_attributes = stream.attributes.clone();
            let stream: IMFMediaStream2 = stream.into();
            let presentation = MFCreatePresentationDescriptor(Some(&[Some(descriptor)]))?;
            presentation.SelectStream(0)?;
            let source: IMFMediaSourceEx = Source {
                queue: MFCreateEventQueue()?, attributes, presentation, stream: stream.clone(), stream_attributes,
                shut: Mutex::new(false),
            }.into();
            let source: IMFMediaSource = source.cast()?;
            stream_of(&stream).state.lock().unwrap().source = Some(source.clone());
            Ok(source)
        }
    }

    fn alive(&self) -> windows::core::Result<()> {
        if *self.shut.lock().unwrap() {
            Err(MF_E_SHUTDOWN.into())
        } else {
            Ok(())
        }
    }
}

impl IMFMediaEventGenerator_Impl for Source_Impl {
    fn GetEvent(&self, flags: MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS) -> windows::core::Result<IMFMediaEvent> {
        unsafe { self.queue.GetEvent(flags.0) }
    }
    fn BeginGetEvent(&self, callback: Option<&IMFAsyncCallback>, state: Option<&IUnknown>) -> windows::core::Result<()> {
        unsafe { self.queue.BeginGetEvent(callback, state) }
    }
    fn EndGetEvent(&self, result: Option<&IMFAsyncResult>) -> windows::core::Result<IMFMediaEvent> {
        unsafe { self.queue.EndGetEvent(result) }
    }
    fn QueueEvent(&self, met: u32, extended: *const GUID, status: HRESULT, value: *const PROPVARIANT) -> windows::core::Result<()> {
        unsafe { self.queue.QueueEventParamVar(met, extended, status, value) }
    }
}

impl IMFMediaSource_Impl for Source_Impl {
    fn GetCharacteristics(&self) -> windows::core::Result<u32> {
        self.alive()?;
        Ok(MFMEDIASOURCE_IS_LIVE.0 as u32)
    }
    fn CreatePresentationDescriptor(&self) -> windows::core::Result<IMFPresentationDescriptor> {
        self.alive()?;
        unsafe { self.presentation.Clone() }
    }
    fn Start(&self, presentation: Option<&IMFPresentationDescriptor>, format: *const GUID,
             _position: *const PROPVARIANT) -> windows::core::Result<()> {
        self.alive()?;
        let presentation = presentation.ok_or_else(|| windows::core::Error::from_hresult(E_POINTER))?;
        if !format.is_null() && unsafe { *format } != GUID::zeroed() {
            return Err(MF_E_UNSUPPORTED_TIME_FORMAT.into());
        }
        unsafe {
            let time = PROPVARIANT::from(MFGetSystemTime());
            let (mut selected, mut descriptor) = (BOOL(0), None);
            presentation.GetStreamDescriptorByIndex(0, &mut selected, &mut descriptor)?;
            let stream = stream_of(&self.stream);
            if selected.as_bool() {
                if stream.state.lock().unwrap().state != MF_STREAM_STATE_RUNNING {
                    self.queue.QueueEventParamUnk(MENewStream.0 as u32, &GUID::zeroed(), S_OK, &self.stream)?;
                    stream.start()?;
                }
            } else if stream.state.lock().unwrap().state == MF_STREAM_STATE_RUNNING {
                stream.stop()?;
            }
            self.queue.QueueEventParamVar(MESourceStarted.0 as u32, &GUID::zeroed(), S_OK, &time)
        }
    }
    fn Stop(&self) -> windows::core::Result<()> {
        self.alive()?;
        let stream = stream_of(&self.stream);
        if stream.state.lock().unwrap().state == MF_STREAM_STATE_RUNNING {
            stream.stop()?;
        }
        unsafe {
            let time = PROPVARIANT::from(MFGetSystemTime());
            self.queue.QueueEventParamVar(MESourceStopped.0 as u32, &GUID::zeroed(), S_OK, &time)
        }
    }
    fn Pause(&self) -> windows::core::Result<()> {
        Err(MF_E_INVALID_STATE_TRANSITION.into())
    }
    fn Shutdown(&self) -> windows::core::Result<()> {
        let mut shut = self.shut.lock().unwrap();
        if *shut {
            return Ok(());
        }
        *shut = true;
        stream_of(&self.stream).shutdown();
        unsafe {
            let _ = self.queue.Shutdown();
        }
        Ok(())
    }
}

impl IMFMediaSourceEx_Impl for Source_Impl {
    fn GetSourceAttributes(&self) -> windows::core::Result<IMFAttributes> {
        Ok(self.attributes.clone())
    }
    fn GetStreamAttributes(&self, id: u32) -> windows::core::Result<IMFAttributes> {
        if id == 0 { Ok(self.stream_attributes.clone()) } else { Err(MF_E_INVALIDSTREAMNUMBER.into()) }
    }
    fn SetD3DManager(&self, manager: Option<&IUnknown>) -> windows::core::Result<()> {
        let allocator = stream_of(&self.stream).state.lock().unwrap().allocator.clone();
        if let (Some(allocator), Some(manager)) = (allocator, manager) {
            unsafe { allocator.SetDirectXManager(manager)? };
        }
        Ok(())
    }
}

impl IMFGetService_Impl for Source_Impl {
    fn GetService(&self, _: *const GUID, _: *const GUID, _: *mut *mut c_void) -> windows::core::Result<()> {
        Err(MF_E_UNSUPPORTED_SERVICE.into())
    }
}

impl IKsControl_Impl for Source_Impl {
    fn KsProperty(&self, _: *const KSIDENTIFIER, _: u32, _: *mut c_void, _: u32, _: *mut u32) -> windows::core::Result<()> {
        Err(SET_NOT_FOUND.into())
    }
    fn KsMethod(&self, _: *const KSIDENTIFIER, _: u32, _: *mut c_void, _: u32, _: *mut u32) -> windows::core::Result<()> {
        Err(SET_NOT_FOUND.into())
    }
    fn KsEvent(&self, _: *const KSIDENTIFIER, _: u32, _: *mut c_void, _: u32, _: *mut u32) -> windows::core::Result<()> {
        Err(SET_NOT_FOUND.into())
    }
}

impl IMFSampleAllocatorControl_Impl for Source_Impl {
    fn SetDefaultAllocator(&self, id: u32, allocator: Option<&IUnknown>) -> windows::core::Result<()> {
        let allocator = allocator.ok_or_else(|| windows::core::Error::from_hresult(E_POINTER))?;
        if id != 0 {
            return Err(E_FAIL.into());
        }
        stream_of(&self.stream).state.lock().unwrap().allocator = Some(allocator.cast()?);
        Ok(())
    }
    fn GetAllocatorUsage(&self, id: u32, input: *mut u32, usage: *mut MFSampleAllocatorUsage) -> windows::core::Result<()> {
        if input.is_null() || usage.is_null() {
            return Err(E_POINTER.into());
        }
        if id != 0 {
            return Err(E_FAIL.into());
        }
        unsafe {
            *input = id;
            *usage = MFSampleAllocatorUsage_UsesProvidedAllocator;
        }
        Ok(())
    }
}

// ---------------------------------------------------------------- the activator

#[implement(IMFActivate)]
struct Activator {
    attributes: IMFAttributes,
    source: Mutex<Option<IMFMediaSource>>,
}

impl Activator {
    fn new() -> windows::core::Result<Activator> {
        unsafe {
            let mut attributes = None;
            MFCreateAttributes(&mut attributes, 2)?;
            let attributes = attributes.unwrap();
            attributes.SetUINT32(&MF_VIRTUALCAMERA_PROVIDE_ASSOCIATED_CAMERA_SOURCES, 1)?;
            attributes.SetGUID(&MFT_TRANSFORM_CLSID_Attribute, &CLSID_PLUSONE_CAMERA)?;
            Ok(Activator { attributes, source: Mutex::new(None) })
        }
    }
}

impl IMFActivate_Impl for Activator_Impl {
    fn ActivateObject(&self, riid: *const GUID, ppv: *mut *mut c_void) -> windows::core::Result<()> {
        let mut source = self.source.lock().unwrap();
        if source.is_none() {
            *source = Some(Source::new(&self.attributes)?);
        }
        unsafe { source.as_ref().unwrap().query(riid, ppv).ok() }
    }
    fn ShutdownObject(&self) -> windows::core::Result<()> {
        Ok(())
    }
    fn DetachObject(&self) -> windows::core::Result<()> {
        *self.source.lock().unwrap() = None;
        Ok(())
    }
}

/// IMFAttributes, all of it, by the activator's own attributes.
macro_rules! raw {
    ($self:ident, $name:ident ( $($arg:expr),* )) => {
        unsafe { (Interface::vtable(&$self.attributes).$name)(Interface::as_raw(&$self.attributes), $($arg),*).ok() }
    };
}

impl IMFAttributes_Impl for Activator_Impl {
    fn GetItem(&self, key: *const GUID, value: *mut PROPVARIANT) -> windows::core::Result<()> {
        raw!(self, GetItem(key, value as *mut _))
    }
    fn GetItemType(&self, key: *const GUID) -> windows::core::Result<MF_ATTRIBUTE_TYPE> {
        unsafe { self.attributes.GetItemType(key) }
    }
    fn CompareItem(&self, key: *const GUID, value: *const PROPVARIANT) -> windows::core::Result<BOOL> {
        unsafe { self.attributes.CompareItem(key, value) }
    }
    fn Compare(&self, theirs: Option<&IMFAttributes>, how: MF_ATTRIBUTES_MATCH_TYPE) -> windows::core::Result<BOOL> {
        unsafe { self.attributes.Compare(theirs, how) }
    }
    fn GetUINT32(&self, key: *const GUID) -> windows::core::Result<u32> {
        unsafe { self.attributes.GetUINT32(key) }
    }
    fn GetUINT64(&self, key: *const GUID) -> windows::core::Result<u64> {
        unsafe { self.attributes.GetUINT64(key) }
    }
    fn GetDouble(&self, key: *const GUID) -> windows::core::Result<f64> {
        unsafe { self.attributes.GetDouble(key) }
    }
    fn GetGUID(&self, key: *const GUID) -> windows::core::Result<GUID> {
        unsafe { self.attributes.GetGUID(key) }
    }
    fn GetStringLength(&self, key: *const GUID) -> windows::core::Result<u32> {
        unsafe { self.attributes.GetStringLength(key) }
    }
    fn GetString(&self, key: *const GUID, value: PWSTR, size: u32, length: *mut u32) -> windows::core::Result<()> {
        raw!(self, GetString(key, value, size, length))
    }
    fn GetAllocatedString(&self, key: *const GUID, value: *mut PWSTR, length: *mut u32) -> windows::core::Result<()> {
        raw!(self, GetAllocatedString(key, value, length))
    }
    fn GetBlobSize(&self, key: *const GUID) -> windows::core::Result<u32> {
        unsafe { self.attributes.GetBlobSize(key) }
    }
    fn GetBlob(&self, key: *const GUID, buf: *mut u8, size: u32, length: *mut u32) -> windows::core::Result<()> {
        raw!(self, GetBlob(key, buf, size, length))
    }
    fn GetAllocatedBlob(&self, key: *const GUID, buf: *mut *mut u8, size: *mut u32) -> windows::core::Result<()> {
        raw!(self, GetAllocatedBlob(key, buf, size))
    }
    fn GetUnknown(&self, key: *const GUID, riid: *const GUID, ppv: *mut *mut c_void) -> windows::core::Result<()> {
        raw!(self, GetUnknown(key, riid, ppv))
    }
    fn SetItem(&self, key: *const GUID, value: *const PROPVARIANT) -> windows::core::Result<()> {
        raw!(self, SetItem(key, value as *const _))
    }
    fn DeleteItem(&self, key: *const GUID) -> windows::core::Result<()> {
        unsafe { self.attributes.DeleteItem(key) }
    }
    fn DeleteAllItems(&self) -> windows::core::Result<()> {
        unsafe { self.attributes.DeleteAllItems() }
    }
    fn SetUINT32(&self, key: *const GUID, value: u32) -> windows::core::Result<()> {
        unsafe { self.attributes.SetUINT32(key, value) }
    }
    fn SetUINT64(&self, key: *const GUID, value: u64) -> windows::core::Result<()> {
        unsafe { self.attributes.SetUINT64(key, value) }
    }
    fn SetDouble(&self, key: *const GUID, value: f64) -> windows::core::Result<()> {
        unsafe { self.attributes.SetDouble(key, value) }
    }
    fn SetGUID(&self, key: *const GUID, value: *const GUID) -> windows::core::Result<()> {
        unsafe { self.attributes.SetGUID(key, value) }
    }
    fn SetString(&self, key: *const GUID, value: &PCWSTR) -> windows::core::Result<()> {
        unsafe { self.attributes.SetString(key, *value) }
    }
    fn SetBlob(&self, key: *const GUID, buf: *const u8, size: u32) -> windows::core::Result<()> {
        raw!(self, SetBlob(key, buf, size))
    }
    fn SetUnknown(&self, key: *const GUID, value: Option<&IUnknown>) -> windows::core::Result<()> {
        unsafe { self.attributes.SetUnknown(key, value) }
    }
    fn LockStore(&self) -> windows::core::Result<()> {
        unsafe { self.attributes.LockStore() }
    }
    fn UnlockStore(&self) -> windows::core::Result<()> {
        unsafe { self.attributes.UnlockStore() }
    }
    fn GetCount(&self) -> windows::core::Result<u32> {
        unsafe { self.attributes.GetCount() }
    }
    fn GetItemByIndex(&self, index: u32, key: *mut GUID, value: *mut PROPVARIANT) -> windows::core::Result<()> {
        raw!(self, GetItemByIndex(index, key, value as *mut _))
    }
    fn CopyAllItems(&self, to: Option<&IMFAttributes>) -> windows::core::Result<()> {
        unsafe { self.attributes.CopyAllItems(to) }
    }
}

// ---------------------------------------------------------------- COM's entry points

#[implement(IClassFactory)]
struct Factory;

impl IClassFactory_Impl for Factory_Impl {
    fn CreateInstance(&self, outer: Option<&IUnknown>, riid: *const GUID, ppv: *mut *mut c_void) -> windows::core::Result<()> {
        if outer.is_some() {
            return Err(CLASS_E_NOAGGREGATION.into());
        }
        let activator: IMFActivate = Activator::new()?.into();
        unsafe { activator.query(riid, ppv).ok() }
    }
    fn LockServer(&self, _: BOOL) -> windows::core::Result<()> {
        Ok(())
    }
}

#[no_mangle]
extern "system" fn DllMain(module: HMODULE, reason: u32, _: *mut c_void) -> BOOL {
    if reason == windows::Win32::System::SystemServices::DLL_PROCESS_ATTACH {
        MODULE.store(module.0 as isize, Ordering::SeqCst);
    }
    true.into()
}

#[no_mangle]
unsafe extern "system" fn DllGetClassObject(clsid: *const GUID, riid: *const GUID, ppv: *mut *mut c_void) -> HRESULT {
    if clsid.is_null() || riid.is_null() || ppv.is_null() {
        return E_POINTER;
    }
    *ppv = std::ptr::null_mut();
    if *clsid != CLSID_PLUSONE_CAMERA {
        return CLASS_E_CLASSNOTAVAILABLE;
    }
    let factory: IClassFactory = Factory.into();
    factory.query(riid, ppv)
}

#[no_mangle]
extern "system" fn DllCanUnloadNow() -> HRESULT {
    S_FALSE
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn key_path() -> String {
    format!("Software\\Classes\\CLSID\\{}", guid_text(&CLSID_PLUSONE_CAMERA))
}

/// regsvr32, as administrator: HKLM (the Frame Server reads it there).
#[no_mangle]
extern "system" fn DllRegisterServer() -> HRESULT {
    unsafe {
        let mut path = [0u16; 1024];
        let n = GetModuleFileNameW(HMODULE(MODULE.load(Ordering::SeqCst) as *mut _), &mut path) as usize;
        if n == 0 {
            return E_FAIL;
        }
        let path = String::from_utf16_lossy(&path[..n]);
        let set = |sub: &str, name: Option<&str>, value: &str| -> HRESULT {
            let (key, value) = (wide(sub), wide(value));
            let name = name.map(wide);
            RegSetKeyValueW(HKEY_LOCAL_MACHINE, PCWSTR(key.as_ptr()), name.as_ref().map_or(PCWSTR::null(), |n| PCWSTR(n.as_ptr())),
                            REG_SZ.0, Some(value.as_ptr() as *const c_void), (value.len() * 2) as u32).to_hresult()
        };
        let base = key_path();
        let server = format!("{base}\\InprocServer32");
        for result in [set(&base, None, "Plus One tablet camera"), set(&server, None, &path), set(&server, Some("ThreadingModel"), "Both")] {
            if result.is_err() {
                return result;
            }
        }
        S_OK
    }
}

#[no_mangle]
extern "system" fn DllUnregisterServer() -> HRESULT {
    unsafe {
        let key = wide(&key_path());
        let result = RegDeleteTreeW(HKEY_LOCAL_MACHINE, PCWSTR(key.as_ptr()));
        if result.is_ok() || result == windows::Win32::Foundation::ERROR_FILE_NOT_FOUND { S_OK } else { result.to_hresult() }
    }
}
