//! The tablet over Plus One's link (link/core), in this process: what
//! plus-one-link (the daemon) does for the features on Linux, the few
//! parts of it this app needs: one node with this PC's identity, the paired
//! tablet found (where it was last, mDNS, an address given) and a session
//! with it, on TCP first, moving to QUIC where the tablet takes it.

use crate::config;
use plusone_link::{Node, Session};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The app's link (CompanionService.kt LINK_PORT), unless it was taken.
pub const LINK_PORT: u16 = 47101;
const SERVICE: &str = "_plusone-link._tcp.local";

pub fn node() -> Result<Node, String> {
    let identity = config::identity()?;
    let node = Node::new(&config::hostname(), &identity,
                         Arc::new(|fp: &str| config::paired().contains_key(fp)))?;
    // As plus-one-link: a TCP session moves to QUIC where the tablet takes
    // it (PLUSONE_LINK_QUIC=0 keeps it on TCP).
    if std::env::var("PLUSONE_LINK_QUIC").as_deref() != Ok("0") {
        node.upgrade_to_quic(true);
    }
    Ok(node)
}

/// "ip" or "ip:port" (the link's port by default).
pub fn parse_address(text: &str) -> Result<SocketAddr, String> {
    if let Ok(address) = text.parse::<SocketAddr>() {
        return Ok(address);
    }
    text.parse::<IpAddr>().map(|ip| SocketAddr::new(ip, LINK_PORT)).map_err(|_| format!("not an address: {text}"))
}

/// The paired tablet to use: the one whose fingerprint starts with `which`,
/// or the only one. (fingerprint, name).
pub fn tablet(which: Option<&str>) -> Result<(String, String), String> {
    let paired = config::paired();
    let found: Vec<(String, String)> = paired.iter()
        .filter(|(fp, _)| which.is_none_or(|w| fp.starts_with(w)))
        .map(|(fp, entry)| (fp.clone(), config::paired_name(entry)))
        .collect();
    match found.len() {
        0 if paired.is_empty() => Err("no tablet paired yet: run `plusone pair <tablet's address>` first".into()),
        0 => Err("no paired tablet has that fingerprint".into()),
        1 => Ok(found.into_iter().next().unwrap()),
        _ => Err(format!("{} tablets are paired: say which with --tablet-id (plusone tablets)", found.len())),
    }
}

/// A session with the paired tablet `fingerprint`: at `address` if given,
/// else where it was last, else wherever mDNS finds it.
pub fn connect(node: &Node, fingerprint: &str, address: Option<SocketAddr>) -> Result<Arc<Session>, String> {
    if let Some(session) = node.session(fingerprint).filter(|s| !s.is_closed()) {
        return Ok(session);
    }
    let mut tried = Vec::new();
    let mut candidates: Vec<SocketAddr> = address.into_iter().collect();
    if address.is_none() {
        if let Some(last) = config::paired().get(fingerprint).and_then(|e| e["link_at"].as_str()).and_then(|a| a.parse().ok()) {
            candidates.push(last);
        }
    }
    for candidate in candidates {
        match node.connect(candidate, Duration::from_secs(3)) {
            Ok(session) => return checked(session, fingerprint, candidate),
            Err(e) => tried.push(format!("{candidate}: {e}")),
        }
    }
    if address.is_none() {
        let ours = node_fingerprint()?;
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let mine = |f: &plusone_link::mdns::Found| plusone_link::mdns::announces(f, fingerprint, &ours, now);
        match plusone_link::mdns::browse(SERVICE, Duration::from_secs(3), mine) {
            Ok(found) => {
                for f in found.iter().filter(|f| mine(f)) {
                    match node.connect(f.address, Duration::from_secs(3)) {
                        Ok(session) => return checked(session, fingerprint, f.address),
                        Err(e) => tried.push(format!("{} (mDNS): {e}", f.address)),
                    }
                }
                if found.iter().all(|f| !mine(f)) {
                    tried.push("mDNS: not heard on this network".into());
                }
            }
            Err(e) => tried.push(format!("mDNS: {e}")),
        }
    }
    Err(format!("the tablet was not reached ({}); open Plus One on it, on the same network, or give its address with --address",
                tried.join("; ")))
}

fn checked(session: Arc<Session>, fingerprint: &str, address: SocketAddr) -> Result<Arc<Session>, String> {
    if session.peer != fingerprint {
        session.close();
        return Err(format!("{address} is another paired tablet"));
    }
    config::learn_address(fingerprint, &address.to_string());
    Ok(session)
}

fn node_fingerprint() -> Result<String, String> {
    Ok(config::identity()?.fingerprint())
}
