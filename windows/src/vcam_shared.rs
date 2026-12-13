//! What the virtual camera (vcam/, loaded by Windows' Frame Server, a
//! service) and Plus One (the app, which talks to the tablet) share: one
//! section of memory, made by the camera (only a service may name a Global
//! one), opened by the app. The camera says whether a program watches it and
//! at which size; the app writes the tablet's pictures, NV12, in it.
//!
//! Each side beats (a tick count, ms) while it is there, so that the other
//! knows when it is gone. A picture is written between two counts of `seq`:
//! odd while it is written, even when it is whole.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, LocalFree, HANDLE, HLOCAL, INVALID_HANDLE_VALUE};
use windows::Win32::Security::Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1};
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows::Win32::System::Memory::{
    CreateFileMappingW, MapViewOfFile, OpenFileMappingW, UnmapViewOfFile, FILE_MAP_ALL_ACCESS, MEMORY_MAPPED_VIEW_ADDRESS,
    PAGE_READWRITE,
};

pub const NAME: &str = "Global\\PlusOneTabletCamera";
pub const MAGIC: u32 = 0x504f_4331; // "POC1"
pub const MAX_WIDTH: usize = 1920;
pub const MAX_HEIGHT: usize = 1080;
/// A side that has not beaten for this long is gone.
pub const GONE_AFTER_MS: u64 = 2000;

#[repr(C)]
pub struct Header {
    pub magic: AtomicU32,
    /// 1 while a program takes pictures from the camera.
    pub watching: AtomicU32,
    /// The size it takes them at: width << 32 | height.
    pub wanted: AtomicU64,
    pub camera_beat: AtomicU64,
    /// Odd while a picture is written.
    pub seq: AtomicU64,
    /// The picture's size: width << 32 | height.
    pub size: AtomicU64,
    pub app_beat: AtomicU64,
}

const HEADER: usize = 64;
pub const BYTES: usize = HEADER + MAX_WIDTH * MAX_HEIGHT * 3 / 2;

pub fn now_ms() -> u64 {
    unsafe { windows::Win32::System::SystemInformation::GetTickCount64() }
}

pub fn pack(width: usize, height: usize) -> u64 {
    ((width as u64) << 32) | height as u64
}

pub fn unpack(size: u64) -> (usize, usize) {
    ((size >> 32) as usize, (size & 0xffff_ffff) as usize)
}

pub struct Shared {
    handle: HANDLE,
    view: *mut u8,
}

unsafe impl Send for Shared {}
unsafe impl Sync for Shared {}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

impl Shared {
    /// The camera's: made (or the one there is), readable and writable by
    /// every user's Plus One.
    pub fn create() -> windows::core::Result<Shared> {
        unsafe {
            // Everyone, Local Service, System: all; any integrity level may write.
            let sddl = wide("D:(A;;GA;;;WD)(A;;GA;;;LS)(A;;GA;;;SY)S:(ML;;NW;;;LW)");
            let mut descriptor = PSECURITY_DESCRIPTOR::default();
            ConvertStringSecurityDescriptorToSecurityDescriptorW(PCWSTR(sddl.as_ptr()), SDDL_REVISION_1, &mut descriptor, None)?;
            let attributes = SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: descriptor.0,
                bInheritHandle: false.into(),
            };
            let name = wide(NAME);
            let handle = CreateFileMappingW(INVALID_HANDLE_VALUE, Some(&attributes), PAGE_READWRITE, 0, BYTES as u32,
                                            PCWSTR(name.as_ptr()));
            let _ = LocalFree(HLOCAL(descriptor.0));
            Shared::map(handle?, true)
        }
    }

    /// The app's: the camera's section, if the camera is loaded.
    pub fn open() -> windows::core::Result<Shared> {
        unsafe {
            let name = wide(NAME);
            let handle = OpenFileMappingW(FILE_MAP_ALL_ACCESS.0, false, PCWSTR(name.as_ptr()))?;
            Shared::map(handle, false)
        }
    }

    unsafe fn map(handle: HANDLE, made: bool) -> windows::core::Result<Shared> {
        let view = MapViewOfFile(handle, FILE_MAP_ALL_ACCESS, 0, 0, BYTES);
        if view.Value.is_null() {
            let _ = CloseHandle(handle);
            return Err(windows::core::Error::from_win32());
        }
        let shared = Shared { handle, view: view.Value as *mut u8 };
        if made {
            shared.header().magic.store(MAGIC, Ordering::SeqCst);
        } else if shared.header().magic.load(Ordering::SeqCst) != MAGIC {
            return Err(windows::core::Error::from_hresult(windows::Win32::Foundation::E_UNEXPECTED));
        }
        Ok(shared)
    }

    pub fn header(&self) -> &Header {
        unsafe { &*(self.view as *const Header) }
    }

    /// The app: a picture in (NV12, at most MAX_WIDTH x MAX_HEIGHT).
    pub fn write(&self, width: usize, height: usize, nv12: &[u8]) {
        if width > MAX_WIDTH || height > MAX_HEIGHT || nv12.len() != width * height * 3 / 2 {
            return;
        }
        let header = self.header();
        header.seq.fetch_add(1, Ordering::SeqCst);
        unsafe { std::ptr::copy_nonoverlapping(nv12.as_ptr(), self.view.add(HEADER), nv12.len()) };
        header.size.store(pack(width, height), Ordering::SeqCst);
        header.seq.fetch_add(1, Ordering::SeqCst);
        header.app_beat.store(now_ms(), Ordering::SeqCst);
    }

    /// The camera: the picture there is into out (width x height, NV12, a
    /// pitch of its own), if it is whole and of that size.
    pub fn read(&self, width: usize, height: usize, out: *mut u8, pitch: usize) -> bool {
        let header = self.header();
        let before = header.seq.load(Ordering::SeqCst);
        if before % 2 == 1 || unpack(header.size.load(Ordering::SeqCst)) != (width, height)
            || now_ms().saturating_sub(header.app_beat.load(Ordering::SeqCst)) > GONE_AFTER_MS {
            return false;
        }
        unsafe {
            let from = self.view.add(HEADER);
            for row in 0..height * 3 / 2 {
                std::ptr::copy_nonoverlapping(from.add(row * width), out.add(row * pitch), width);
            }
        }
        header.seq.load(Ordering::SeqCst) == before
    }

    /// The app: whether a program watches the camera now, and at which size.
    pub fn wanted(&self) -> Option<(usize, usize)> {
        let header = self.header();
        let fresh = now_ms().saturating_sub(header.camera_beat.load(Ordering::SeqCst)) <= GONE_AFTER_MS;
        (fresh && header.watching.load(Ordering::SeqCst) == 1).then(|| unpack(header.wanted.load(Ordering::SeqCst)))
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        unsafe {
            let _ = UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: self.view as *mut _ });
            let _ = CloseHandle(self.handle);
        }
    }
}
