//! Who is who on Windows, as plusone/link/trust.py on Linux: this PC's
//! identity (an EC P-256 key and a self-signed certificate, made on first
//! use) and the tablets the user paired with (paired.json: {fingerprint:
//! {"name": ...}}), in %APPDATA%\Plus One.

use serde_json::{json, Map, Value};
use std::path::PathBuf;

pub const MAX_NAME: usize = 64;

pub fn folder() -> PathBuf {
    let base = std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    base.join("Plus One")
}

pub fn hostname() -> String {
    std::env::var("COMPUTERNAME").unwrap_or_else(|_| "Windows PC".into())
}

/// (certificate PEM path, key PEM path), made on first use.
pub fn identity_files() -> Result<(PathBuf, PathBuf), String> {
    let dir = folder();
    let (cert, key) = (dir.join("cert.pem"), dir.join("key.pem"));
    if !(cert.exists() && key.exists()) {
        std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let pair = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).map_err(|e| e.to_string())?;
        let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).map_err(|e| e.to_string())?;
        params.distinguished_name.push(rcgen::DnType::CommonName, format!("Plus One on {}", hostname()));
        params.not_before = rcgen::date_time_ymd(2024, 1, 1);
        params.not_after = rcgen::date_time_ymd(2054, 1, 1);
        let certificate = params.self_signed(&pair).map_err(|e| e.to_string())?;
        std::fs::write(&key, pair.serialize_pem()).map_err(|e| e.to_string())?;
        std::fs::write(&cert, certificate.pem()).map_err(|e| e.to_string())?;
    }
    Ok((cert, key))
}

pub fn identity() -> Result<plusone_link::Identity, String> {
    let (cert, key) = identity_files()?;
    plusone_link::Identity::from_pem_files(&cert.to_string_lossy(), &key.to_string_lossy())
}

fn paired_path() -> PathBuf {
    folder().join("paired.json")
}

/// {fingerprint: entry}, an entry {"name": ..., maybe "app_at": "ip:port"}.
pub fn paired() -> Map<String, Value> {
    std::fs::read(paired_path()).ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default()
}

pub fn paired_name(entry: &Value) -> String {
    entry.as_str().or_else(|| entry["name"].as_str()).unwrap_or("tablet").to_owned()
}

fn write_paired(entries: &Map<String, Value>) -> Result<(), String> {
    std::fs::create_dir_all(folder()).map_err(|e| e.to_string())?;
    let part = paired_path().with_extension("json.part");
    std::fs::write(&part, Value::Object(entries.clone()).to_string()).map_err(|e| e.to_string())?;
    std::fs::rename(&part, paired_path()).map_err(|e| e.to_string())
}

pub fn add_paired(fingerprint: &str, name: &str) -> Result<(), String> {
    let mut entries = paired();
    let mut entry = entries.get(fingerprint).and_then(|e| e.as_object().cloned()).unwrap_or_default();
    entry.insert("name".into(), json!(name));
    entries.insert(fingerprint.into(), Value::Object(entry));
    write_paired(&entries)
}

/// Where a paired tablet's link was last reached ("ip:port").
pub fn learn_address(fingerprint: &str, address: &str) {
    let mut entries = paired();
    if let Some(Value::Object(entry)) = entries.get_mut(fingerprint) {
        if entry.get("link_at").and_then(|v| v.as_str()) != Some(address) {
            entry.insert("link_at".into(), json!(address));
            let _ = write_paired(&entries);
        }
    }
}

pub fn forget(fingerprint: &str) -> Result<bool, String> {
    let mut entries = paired();
    let found = entries.remove(fingerprint).is_some();
    if found {
        write_paired(&entries)?;
    }
    Ok(found)
}
