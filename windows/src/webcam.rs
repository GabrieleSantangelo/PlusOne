//! The tablet's camera as a webcam of this PC: Windows 11's virtual camera
//! (MFCreateVirtualCamera), whose media source is vcam/'s DLL, loaded by the
//! Frame Server. Plus One makes the camera while it runs, and when a program
//! watches it (the DLL says so in the shared memory, vcam_shared.rs) asks
//! the tablet for its camera (camera.rs) and writes its pictures there.
//!
//! The DLL must be registered once, as administrator, where the Frame
//! Server (Local Service) can read it: `plusone install-camera` copies it to
//! Program Files and registers it; the window asks Windows to run that
//! elevated.

use crate::camera::{self, Options};
use crate::speakers::Problem;
use crate::vcam_shared::Shared;
use plusone_link::Session;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};

/// vcam/'s CLSID_PLUSONE_CAMERA.
pub const CLSID: &str = "{6A5D3E0C-1B7F-4D2A-9C11-50F1A2B3C4D5}";
pub const DLL: &str = "plusone_vcam.dll";
pub const NAME: &str = "Plus One (tablet)";
/// A program that stopped watching this long: the tablet's camera let go.
const LET_GO_AFTER: Duration = Duration::from_millis(1500);

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Where the DLL is registered, if it is (and is there).
pub fn installed() -> Option<PathBuf> {
    use windows::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ};
    let key = wide(&format!("Software\\Classes\\CLSID\\{CLSID}\\InprocServer32"));
    let mut buf = [0u16; 1024];
    let mut size = (buf.len() * 2) as u32;
    unsafe {
        RegGetValueW(HKEY_LOCAL_MACHINE, PCWSTR(key.as_ptr()), PCWSTR::null(), RRF_RT_REG_SZ, None,
                     Some(buf.as_mut_ptr() as *mut _), Some(&mut size)).ok().ok()?;
    }
    let path = PathBuf::from(String::from_utf16_lossy(&buf[..(size as usize / 2).saturating_sub(1)]));
    path.exists().then_some(path)
}

fn program_files() -> PathBuf {
    PathBuf::from(std::env::var("ProgramFiles").unwrap_or_else(|_| r"C:\Program Files".into())).join("Plus One")
}

/// As administrator: the DLL beside this program copied where the Frame
/// Server can read it, and registered.
pub fn install_here() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let from = exe.with_file_name(DLL);
    if !from.exists() {
        return Err(format!("{} is not there", from.display()));
    }
    let folder = program_files();
    std::fs::create_dir_all(&folder).map_err(|e| format!("{}: {e}", folder.display()))?;
    let to = folder.join(DLL);
    if std::fs::copy(&from, &to).is_err() {
        // In use by the Frame Server: the old one put aside, the new one in its place.
        let aside = folder.join(format!("{DLL}.{}.old", std::process::id()));
        std::fs::rename(&to, &aside).map_err(|e| format!("{}: {e}", to.display()))?;
        std::fs::copy(&from, &to).map_err(|e| format!("{}: {e}", to.display()))?;
    }
    let status = std::process::Command::new("regsvr32").args(["/s"]).arg(&to).status().map_err(|e| e.to_string())?;
    if !status.success() {
        return Err(format!("regsvr32 failed ({status}): run it as administrator"));
    }
    Ok(to)
}

/// From the app: `plusone install-camera` run as administrator (Windows
/// asks the user), waited for.
pub fn install() -> Result<(), String> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject, INFINITE};
    use windows::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};
    use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;
    let cli = std::env::current_exe().map_err(|e| e.to_string())?.with_file_name("plusone.exe");
    let (verb, file, args) = (HSTRING::from("runas"), HSTRING::from(cli.as_os_str()), HSTRING::from("install-camera"));
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: PCWSTR(verb.as_ptr()),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(args.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    unsafe {
        ShellExecuteExW(&mut info).map_err(|e| format!("not as administrator: {e}"))?;
        if !info.hProcess.is_invalid() {
            WaitForSingleObject(info.hProcess, INFINITE);
            let mut code = 0u32;
            let _ = GetExitCodeProcess(info.hProcess, &mut code);
            let _ = CloseHandle(info.hProcess);
            if code != 0 {
                return Err(format!("the camera's installation failed ({code})"));
            }
        }
    }
    installed().map(|_| ()).ok_or_else(|| "the camera is not installed".into())
}

/// The virtual camera, there while this lives (its lifetime is this
/// process's session).
pub struct VirtualCamera(IMFVirtualCamera);

impl VirtualCamera {
    pub fn new() -> Result<VirtualCamera, String> {
        if installed().is_none() {
            return Err("the camera is not installed (plusone install-camera, as administrator)".into());
        }
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(MF_VERSION, MFSTARTUP_FULL).map_err(|e| format!("MFStartup: {e}"))?;
            let camera = MFCreateVirtualCamera(MFVirtualCameraType_SoftwareCameraSource, MFVirtualCameraLifetime_Session,
                                               MFVirtualCameraAccess_CurrentUser, &HSTRING::from(NAME), &HSTRING::from(CLSID), None)
                .map_err(|e| format!("the virtual camera: {e}"))?;
            camera.Start(None).map_err(|e| format!("the virtual camera's start: {e}"))?;
            Ok(VirtualCamera(camera))
        }
    }
}

impl Drop for VirtualCamera {
    fn drop(&mut self) {
        unsafe {
            let _ = self.0.Remove();
        }
    }
}

/// What the webcam does now.
#[derive(Clone, Debug, PartialEq)]
pub enum State {
    /// No program watches it.
    Idle,
    /// A program does: the tablet asked (why not yet, if known).
    Connecting(String),
    /// The tablet's pictures go to it.
    Live,
    Refused(String),
}

/// The virtual camera made, and fed from the tablet whenever a program
/// watches it, until stop(): session() gives the session with the tablet,
/// facing() which camera. Blocking.
pub fn run(stop: &dyn Fn() -> bool, session: &dyn Fn() -> Result<Arc<Session>, String>, facing: &dyn Fn() -> String,
           report: &dyn Fn(State)) -> Result<(), String> {
    let _camera = VirtualCamera::new()?;
    let mut shared: Option<Shared> = None;
    let mut said = None;
    let say = |state: State, said: &mut Option<State>| {
        if said.as_ref() != Some(&state) {
            report(state.clone());
            *said = Some(state);
        }
    };
    let pause = |ms: u64| {
        let until = Instant::now() + Duration::from_millis(ms);
        while !stop() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    while !stop() {
        if shared.is_none() {
            shared = Shared::open().ok();
        }
        let Some(size) = shared.as_ref().and_then(Shared::wanted) else {
            say(State::Idle, &mut said);
            pause(300);
            continue;
        };
        let memory = shared.as_ref().unwrap();
        say(State::Connecting(String::new()), &mut said);
        let tablet = match session() {
            Ok(s) => s,
            Err(e) => {
                say(State::Connecting(e), &mut said);
                pause(3000);
                continue;
            }
        };
        let options = Options { facing: facing(), width: size.0, height: size.1, fps: 30, bitrate: if size.0 > 1280 { 5_000_000 } else { 2_500_000 } };
        eprintln!("webcam: a program watches it at {}x{}: the tablet's {} camera", size.0, size.1, options.facing);
        let unwatched = std::cell::Cell::new(None::<Instant>);
        let over = || {
            if stop() {
                return true;
            }
            if memory.wanted() == Some(size) {
                unwatched.set(None);
                false
            } else {
                let since = unwatched.get().unwrap_or_else(Instant::now);
                unwatched.set(Some(since));
                since.elapsed() > LET_GO_AFTER
            }
        };
        let result = camera::run(tablet, &options, &over, |_| report(State::Live),
                                 |picture| memory.write(picture.width, picture.height, &picture.data));
        said = Some(State::Live);
        match result {
            Ok(()) => eprintln!("webcam: no program watches it now"),
            Err(Problem::Refused(reason)) => {
                eprintln!("webcam: the tablet said no ({reason})");
                say(State::Refused(reason), &mut said);
                pause(10_000);
            }
            Err(Problem::Other(e)) => {
                eprintln!("webcam: {e}");
                say(State::Connecting(e), &mut said);
                pause(2000);
            }
        }
    }
    Ok(())
}

/// The PC's webcams by name (Media Foundation's list), as programs see them.
pub fn list() -> Result<Vec<String>, String> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        MFStartup(MF_VERSION, MFSTARTUP_FULL).map_err(|e| format!("MFStartup: {e}"))?;
        let mut attributes = None;
        MFCreateAttributes(&mut attributes, 1).map_err(|e| e.to_string())?;
        let attributes = attributes.unwrap();
        attributes.SetGUID(&MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID).map_err(|e| e.to_string())?;
        let (mut devices, mut count) = (std::ptr::null_mut(), 0u32);
        MFEnumDeviceSources(&attributes, &mut devices, &mut count).map_err(|e| format!("MFEnumDeviceSources: {e}"))?;
        let mut names = Vec::new();
        for i in 0..count as usize {
            if let Some(device) = (*devices.add(i)).take() {
                let (mut name, mut length) = (windows::core::PWSTR::null(), 0u32);
                if device.GetAllocatedString(&MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME, &mut name, &mut length).is_ok() {
                    names.push(name.to_string().unwrap_or_default());
                    windows::Win32::System::Com::CoTaskMemFree(Some(name.0 as *const _));
                }
            }
        }
        windows::Win32::System::Com::CoTaskMemFree(Some(devices as *const _));
        Ok(names)
    }
}

/// A program's view of the webcam named `name`: its pictures read for
/// `seconds` as NV12 (a test of the whole road); (pictures, the last one).
pub fn peek(name: &str, seconds: u64) -> Result<(u32, Option<camera::Nv12>), String> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        MFStartup(MF_VERSION, MFSTARTUP_FULL).map_err(|e| format!("MFStartup: {e}"))?;
        let mut attributes = None;
        MFCreateAttributes(&mut attributes, 1).map_err(|e| e.to_string())?;
        let attributes = attributes.unwrap();
        attributes.SetGUID(&MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID).map_err(|e| e.to_string())?;
        let (mut devices, mut count) = (std::ptr::null_mut(), 0u32);
        MFEnumDeviceSources(&attributes, &mut devices, &mut count).map_err(|e| format!("MFEnumDeviceSources: {e}"))?;
        let mut found = None;
        for i in 0..count as usize {
            if let Some(device) = (*devices.add(i)).take() {
                let (mut text, mut length) = (windows::core::PWSTR::null(), 0u32);
                if device.GetAllocatedString(&MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME, &mut text, &mut length).is_ok() {
                    if text.to_string().unwrap_or_default().starts_with(name) {
                        found = Some(device);
                    }
                    windows::Win32::System::Com::CoTaskMemFree(Some(text.0 as *const _));
                }
            }
        }
        windows::Win32::System::Com::CoTaskMemFree(Some(devices as *const _));
        let device = found.ok_or_else(|| format!("no webcam named {name}"))?;
        let source: IMFMediaSource = device.ActivateObject().map_err(|e| format!("its source: {e}"))?;
        let reader = MFCreateSourceReaderFromMediaSource(&source, None).map_err(|e| format!("a reader: {e}"))?;
        let wanted = MFCreateMediaType().map_err(|e| e.to_string())?;
        wanted.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).map_err(|e| e.to_string())?;
        wanted.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12).map_err(|e| e.to_string())?;
        let stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
        reader.SetCurrentMediaType(stream, None, &wanted).map_err(|e| format!("NV12: {e}"))?;
        let current = reader.GetCurrentMediaType(stream).map_err(|e| e.to_string())?;
        let size = current.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0);
        let (w, h) = ((size >> 32) as usize, (size & 0xffff_ffff) as usize);
        let started = Instant::now();
        let (mut pictures, mut last) = (0u32, None);
        while started.elapsed().as_secs() < seconds {
            let (mut index, mut flags, mut time, mut sample) = (0u32, 0u32, 0i64, None);
            reader.ReadSample(stream, 0, Some(&mut index), Some(&mut flags), Some(&mut time), Some(&mut sample))
                .map_err(|e| format!("ReadSample: {e}"))?;
            let Some(sample) = sample else { continue };
            pictures += 1;
            let buffer = sample.ConvertToContiguousBuffer().map_err(|e| e.to_string())?;
            let (mut data, mut length) = (std::ptr::null_mut(), 0u32);
            buffer.Lock(&mut data, None, Some(&mut length)).map_err(|e| e.to_string())?;
            if length as usize >= w * h * 3 / 2 {
                last = Some(camera::Nv12 { width: w, height: h, data: std::slice::from_raw_parts(data, w * h * 3 / 2).to_vec() });
            }
            let _ = buffer.Unlock();
        }
        let _ = source.Shutdown();
        Ok((pictures, last))
    }
}
