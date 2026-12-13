//! What the window remembers (settings.json in %APPDATA%\Plus One), and
//! the few things Windows keeps for it (starting at sign-in).

use crate::config;
use serde_json::{json, Value};

/// The second screen's picture, by what it is for (gui.py QUALITY_BITRATES):
/// (English label, kbit/s at 1920x1200).
pub const QUALITIES: [(&str, u32); 3] = [("Balanced", 20000), ("Sharper text", 40000), ("For weak Wi-Fi", 10000)];

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    /// The paired tablet in use (its fingerprint), if several.
    pub tablet: Option<String>,
    /// The monitor shown (its DXGI name, \\.\DISPLAYn), else the automatic choice.
    pub monitor: Option<String>,
    pub quality: usize,
    pub fps: u32,
    pub touch: bool,
    /// Where the tablet is, when the network does not say (mDNS blocked).
    pub address: String,
    /// The PC's sound on the tablet's speakers whenever the tablet is there.
    pub speakers: bool,
    /// The tablet's camera as this PC's webcam (once installed).
    pub camera: bool,
    /// Which of its cameras: "front" or "back".
    pub camera_facing: String,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings { tablet: None, monitor: None, quality: 0, fps: 60, touch: true, address: String::new(), speakers: false, camera: false, camera_facing: "front".into() }
    }
}

fn path() -> std::path::PathBuf {
    config::folder().join("settings.json")
}

impl Settings {
    pub fn load() -> Settings {
        let v: Value = std::fs::read(path()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or(Value::Null);
        let d = Settings::default();
        Settings {
            tablet: v["tablet"].as_str().map(str::to_owned),
            monitor: v["monitor"].as_str().map(str::to_owned),
            quality: v["quality"].as_u64().map_or(d.quality, |q| (q as usize).min(QUALITIES.len() - 1)),
            fps: v["fps"].as_u64().map_or(d.fps, |f| if f <= 30 { 30 } else { 60 }),
            touch: v["touch"].as_bool().unwrap_or(d.touch),
            address: v["address"].as_str().unwrap_or("").to_owned(),
            speakers: v["speakers"].as_bool().unwrap_or(d.speakers),
            camera: v["camera"].as_bool().unwrap_or(d.camera),
            camera_facing: if v["camera_facing"].as_str() == Some("back") { "back".into() } else { d.camera_facing },
        }
    }

    pub fn save(&self) {
        let _ = std::fs::create_dir_all(config::folder());
        let v = json!({"tablet": self.tablet, "monitor": self.monitor, "quality": self.quality, "fps": self.fps,
                       "touch": self.touch, "address": self.address, "speakers": self.speakers,
                       "camera": self.camera, "camera_facing": self.camera_facing});
        let _ = std::fs::write(path(), v.to_string());
    }

    pub fn kbps(&self) -> u32 {
        QUALITIES[self.quality.min(QUALITIES.len() - 1)].1
    }
}

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_NAME: &str = "Plus One";

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Whether Plus One starts at sign-in (HKCU's Run key names it).
pub fn starts_at_login() -> bool {
    use windows::core::PCWSTR;
    use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_SZ};
    let (key, name) = (wide(RUN_KEY), wide(RUN_NAME));
    unsafe {
        RegGetValueW(HKEY_CURRENT_USER, PCWSTR(key.as_ptr()), PCWSTR(name.as_ptr()), RRF_RT_REG_SZ, None, None, None).is_ok()
    }
}

/// Plus One started at sign-in (in the tray, its window hidden), or not.
pub fn set_starts_at_login(on: bool) -> Result<(), String> {
    use windows::core::PCWSTR;
    use windows::Win32::System::Registry::{RegDeleteKeyValueW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_SZ};
    let (key, name) = (wide(RUN_KEY), wide(RUN_NAME));
    unsafe {
        if on {
            let exe = std::env::current_exe().map_err(|e| e.to_string())?;
            let command = wide(&format!("\"{}\" --background", exe.display()));
            RegSetKeyValueW(HKEY_CURRENT_USER, PCWSTR(key.as_ptr()), PCWSTR(name.as_ptr()), REG_SZ.0,
                            Some(command.as_ptr() as *const _), (command.len() * 2) as u32)
                .ok().map_err(|e| e.to_string())
        } else {
            let _ = RegDeleteKeyValueW(HKEY_CURRENT_USER, PCWSTR(key.as_ptr()), PCWSTR(name.as_ptr()));
            Ok(())
        }
    }
}
