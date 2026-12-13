//! A monitor's picture, through DXGI's Desktop Duplication (Windows 8 and
//! later): each new frame of the desktop copied to the CPU as BGRA, the
//! mouse pointer drawn on it (duplication leaves it out).
//!
//! The tablet as an extended display needs a monitor there to duplicate:
//! a virtual display driver's (an Indirect Display Driver, IddCx), until
//! Plus One has one of its own. Without one, a real monitor is shown
//! (a mirror).

use windows::core::Interface;
use windows::Win32::Foundation::{HMODULE, RECT};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_CPU_ACCESS_READ,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_SDK_VERSION,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory1, IDXGIOutput1, IDXGIOutputDuplication, IDXGIResource,
    DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_NOT_FOUND, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
};

/// A monitor as DXGI lists it: its adapter's and its own index, its name,
/// where it is on the desktop (physical pixels), whether it is the primary.
#[derive(Clone, Debug)]
pub struct Monitor {
    pub adapter: u32,
    pub output: u32,
    pub name: String,
    pub rect: RECT,
    pub primary: bool,
}

impl Monitor {
    pub fn width(&self) -> u32 {
        (self.rect.right - self.rect.left) as u32
    }

    pub fn height(&self) -> u32 {
        (self.rect.bottom - self.rect.top) as u32
    }
}

pub fn monitors() -> Result<Vec<Monitor>, String> {
    let mut found = Vec::new();
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().map_err(|e| e.to_string())?;
        let mut a = 0;
        loop {
            let adapter: IDXGIAdapter1 = match factory.EnumAdapters1(a) {
                Ok(adapter) => adapter,
                Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(e) => return Err(e.to_string()),
            };
            let mut o = 0;
            loop {
                let output = match adapter.EnumOutputs(o) {
                    Ok(output) => output,
                    Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                    Err(e) => return Err(e.to_string()),
                };
                let desc = output.GetDesc().map_err(|e| e.to_string())?;
                if desc.AttachedToDesktop.as_bool() {
                    let name = String::from_utf16_lossy(&desc.DeviceName).trim_end_matches('\0').to_owned();
                    let rect = desc.DesktopCoordinates;
                    found.push(Monitor { adapter: a, output: o, name, rect, primary: rect.left == 0 && rect.top == 0 });
                }
                o += 1;
            }
            a += 1;
        }
    }
    Ok(found)
}

/// A frame: BGRA, `stride` bytes a row.
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub stride: usize,
    pub data: Vec<u8>,
}

pub struct Capture {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    output: IDXGIOutput1,
    duplication: Option<IDXGIOutputDuplication>,
    staging: Option<ID3D11Texture2D>,
    frame: Frame,
    /// The pointer: where on the monitor, whether shown.
    pointer: (i32, i32, bool),
}

impl Capture {
    pub fn new(monitor: Monitor) -> Result<Capture, String> {
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1().map_err(|e| e.to_string())?;
            let adapter = factory.EnumAdapters1(monitor.adapter).map_err(|e| e.to_string())?;
            let output: IDXGIOutput1 = adapter.EnumOutputs(monitor.output).map_err(|e| e.to_string())?
                .cast().map_err(|e| e.to_string())?;
            let mut device = None;
            let mut context = None;
            D3D11CreateDevice(&adapter, D3D_DRIVER_TYPE_UNKNOWN, HMODULE::default(), D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                              None, D3D11_SDK_VERSION, Some(&mut device), None, Some(&mut context))
                .map_err(|e| format!("Direct3D 11: {e}"))?;
            let (device, context) = (device.ok_or("no Direct3D device")?, context.ok_or("no Direct3D context")?);
            let (width, height) = (monitor.width(), monitor.height());
            let mut capture = Capture {
                device, context, output, duplication: None, staging: None,
                frame: Frame { width, height, stride: width as usize * 4, data: vec![0; width as usize * height as usize * 4] },
                pointer: (0, 0, false),
            };
            capture.duplicate()?;
            Ok(capture)
        }
    }

    fn duplicate(&mut self) -> Result<(), String> {
        self.duplication = None;
        let duplication = unsafe { self.output.DuplicateOutput(&self.device) }
            .map_err(|e| format!("the desktop cannot be duplicated ({e}); another program may hold it, or it is a secure desktop"))?;
        self.duplication = Some(duplication);
        Ok(())
    }

    /// The next frame, if the desktop changed within timeout_ms (None: it
    /// did not; the last one still stands).
    pub fn next(&mut self, timeout_ms: u32) -> Result<Option<&Frame>, String> {
        if self.duplication.is_none() {
            self.duplicate()?;
        }
        let duplication = self.duplication.clone().unwrap();
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource: Option<IDXGIResource> = None;
        match unsafe { duplication.AcquireNextFrame(timeout_ms, &mut info, &mut resource) } {
            Ok(()) => {}
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(None),
            Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => {
                // A mode change, a full-screen program, the lock screen: duplicated anew.
                self.duplication = None;
                return Ok(None);
            }
            Err(e) => return Err(format!("AcquireNextFrame: {e}")),
        }
        let result = self.copy(&info, resource);
        unsafe {
            let _ = duplication.ReleaseFrame();
        }
        result?;
        if info.LastPresentTime == 0 && info.LastMouseUpdateTime == 0 {
            return Ok(None);  // nothing new
        }
        Ok(Some(&self.frame))
    }

    fn copy(&mut self, info: &DXGI_OUTDUPL_FRAME_INFO, resource: Option<IDXGIResource>) -> Result<(), String> {
        if info.LastMouseUpdateTime != 0 {
            let p = info.PointerPosition;
            self.pointer = (p.Position.x, p.Position.y, p.Visible.as_bool());
        }
        if info.LastPresentTime != 0 {
            let texture: ID3D11Texture2D = resource.ok_or("no frame")?.cast().map_err(|e| e.to_string())?;
            unsafe {
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                texture.GetDesc(&mut desc);
                if self.staging.is_none() || desc.Width != self.frame.width || desc.Height != self.frame.height {
                    let staging_desc = D3D11_TEXTURE2D_DESC {
                        Width: desc.Width, Height: desc.Height, MipLevels: 1, ArraySize: 1,
                        Format: DXGI_FORMAT_B8G8R8A8_UNORM, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                        Usage: D3D11_USAGE_STAGING, BindFlags: 0, CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32, MiscFlags: 0,
                    };
                    let mut staging = None;
                    self.device.CreateTexture2D(&staging_desc, None, Some(&mut staging)).map_err(|e| e.to_string())?;
                    self.staging = staging;
                    self.frame.width = desc.Width;
                    self.frame.height = desc.Height;
                    self.frame.stride = desc.Width as usize * 4;
                    self.frame.data = vec![0; self.frame.stride * desc.Height as usize];
                }
                let staging = self.staging.as_ref().unwrap();
                self.context.CopyResource(staging, &texture);
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                self.context.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)).map_err(|e| e.to_string())?;
                let row = self.frame.stride;
                for y in 0..self.frame.height as usize {
                    let from = std::slice::from_raw_parts((mapped.pData as *const u8).add(y * mapped.RowPitch as usize), row);
                    self.frame.data[y * row..(y + 1) * row].copy_from_slice(from);
                }
                self.context.Unmap(staging, 0);
            }
        }
        Ok(())
    }

    /// The pointer drawn onto the frame (an arrow, white with a black
    /// edge): what the next frame sent shows.
    pub fn draw_pointer(frame: &mut Frame, x: i32, y: i32) {
        const ARROW: [&str; 16] = [
            "X           ", "XX          ", "X.X         ", "X..X        ", "X...X       ", "X....X      ",
            "X.....X     ", "X......X    ", "X.......X   ", "X........X  ", "X.....XXXXX ", "X..X..X     ",
            "X.X X..X    ", "XX  X..X    ", "X    X..X   ", "     XXX    ",
        ];
        for (dy, row) in ARROW.iter().enumerate() {
            for (dx, c) in row.bytes().enumerate() {
                let color = match c { b'X' => 0u8, b'.' => 255, _ => continue };
                let (px, py) = (x + dx as i32, y + dy as i32);
                if px < 0 || py < 0 || px >= frame.width as i32 || py >= frame.height as i32 {
                    continue;
                }
                let at = py as usize * frame.stride + px as usize * 4;
                frame.data[at..at + 3].fill(color);
            }
        }
    }

    pub fn pointer(&self) -> (i32, i32, bool) {
        self.pointer
    }
}
