//! plus-one-link: Plus One's link as a program of its own (docs/LINK.md).
//! It keeps the sessions with the paired tablets; apps (Plus One's
//! features, in any language) ask it for channels through its socket.
//!
//!   plus-one-link [--socket PATH] [--config DIR] [--state FILE] [--name NAME] [--listen ADDRESS]
//!
//! The socket: $XDG_RUNTIME_DIR/plus-one/link (or systemd's). The identity
//! and the paired tablets: what Plus One keeps in ~/.config/plus-one/companion
//! (cert.pem, key.pem, paired.json), read as they are.
//!
//! Requests, each answered {"ok": true, ...} or {"ok": false, "error"}:
//!   {"op": "devices"}            the paired tablets: id, name, connected,
//!                                features, rtt_ms, path, quic (its path a
//!                                QUIC one), transport ("quic", "tcp",
//!                                "stream": a cable's, Bluetooth's; null
//!                                with no path), rate_kbps (its
//!                                controller's, or what Bluetooth's or a
//!                                cable's stream drains), dropped, paths (each, the
//!                                one in use first: id, kind,
//!                                transport, state "active" (in use),
//!                                "standby" (a reserve), "suspect",
//!                                "failed" or "closed" (its last),
//!                                rtt_ms, silent_ms, budget_bps,
//!                                budget_from)
//!   {"op": "connect", "address": "IP:PORT"|"device": ID[, "timeout": S]
//!    [, "kind": "p2p"|"ap"]}     a session with the tablet there (or with
//!                                that one, wherever it is): its id; "p2p",
//!                                "ap": the address is in a Wi-Fi Direct
//!                                group with it, on the PC's own access
//!                                point (a better path, not remembered)
//!   {"op": "stream", "kind": "bt"} with a stream socket's descriptor: a
//!                                path on it (a Bluetooth socket BlueZ gave
//!                                the app), the session made on it
//!   {"op": "browse"[, "wait": S]}  the tablets announcing the link nearby
//!                                (mDNS): id (its start), name, address
//!   {"op": "pairing_scan"[, "wait": S]}  the tablets whose user holds pairing
//!                                open, heard over Bluetooth LE for S seconds
//!                                (3; 1 to 8; one scan at a time, "busy"
//!                                for another asking): id, name, address
//!   {"op": "queued", "device"}   bytes on their way to it, not yet sent;
//!                                dropped, as devices' (one call each frame)
//!   {"op": "rediscover"}         the app's word that the PC resumed or changed
//!                                network (the daemon finds out itself too: its
//!                                resume detector and netlink): the sessions
//!                                with no path closed (a later open makes
//!                                a new one), the remembered addresses of
//!                                networks the PC is not on forgotten, the
//!                                Bluetooth LE rate limit reset, every path
//!                                of every session tried at once (lost
//!                                within about a second unless heard) and
//!                                the tablets reached for again; answers at
//!                                once: {"ok": true, "dropped": sessions
//!                                closed, "forgot": addresses forgotten}
//!   {"op": "close", "device"}    its session over (its channels with it)
//!   {"op": "usb"[, "use": false]}  any Android tablet plugged in asked to be
//!                                Plus One's accessory (usb.rs), from now on;
//!                                one reached by cable before always is
//!   {"op": "open", "device", "feature", "channel", "class"}
//!                                a channel, its descriptor with the answer
//!                                (the session made first if there is none)
//!   {"op": "serve", "feature"[, "version"]}
//!                                the tablet's channels for this feature, from
//!                                then on, as {"event": "incoming", "device",
//!                                "feature", "channel", "class", "id"} with
//!                                each one's descriptor; until this
//!                                connection closes
//!   {"op": "watch"}              {"event": "up"|"moved"|"detached"|"gone",
//!                                "device", ...} from then on (up and moved
//!                                with "path" and "transport", as devices';
//!                                a TCP path moved to QUIC: "moved"); and
//!                                {"event": "budget", "device", "kbps"}: what
//!                                its path's congestion controller allows,
//!                                as it moves (past 10 %, a cut at once:
//!                                architecture §3.11; on Bluetooth what its
//!                                stream drains), null on a path with none
//!                                of its own (TCP, a cable); and
//!                                {"event": "path", "device", ...} as a
//!                                path's state changes (as devices' paths)
//! A connection that served or watched carries only events after that.
//!
//! Sessions are made when an app needs one, where the tablet was last
//! reached or where mDNS finds it, and closed after IDLE with no channel:
//! nothing wakes the tablet's Wi-Fi while nothing is in use.

mod addresses;
mod api;
mod bluez;
mod netlink;
mod usb;
mod watchdog;

use plusone_link::{log, Class, Event, Identity, Node};
use serde_json::{json, Value};
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const REQUEST: usize = 64 << 10;
const SERVICE: &str = "_plusone-link._tcp.local";
/// A session with no channel this long: closed.
const IDLE: Duration = Duration::from_secs(60);
/// A channel the tablet opened, offered to the app that serves its
/// feature: this long at most for the app to take it.
const OFFER_STALL: Duration = Duration::from_secs(1);

struct Daemon {
    node: Node,
    config: PathBuf,
    /// This PC's fingerprint: the tags the apps announce are for it (mdns::tag).
    ours: String,
    /// Where each tablet was last reached: {id: "IP:PORT"}.
    state: PathBuf,
    /// Held while state is read, changed and written again.
    changing: Mutex<()>,
    /// A scan for tablets holding pairing open is running (pairing_scan()).
    pairing_scanning: std::sync::atomic::AtomicBool,
    /// When each tablet was last looked for over Bluetooth LE (by_ble()).
    scanned: Mutex<std::collections::HashMap<String, std::time::Instant>>,
    /// A tablet's addresses being tried (verify()), each tablet's own.
    verifying: Mutex<std::collections::HashMap<String, Arc<Verifying>>>,
    /// Held while a tablet is reached (reach()): each tablet's its own.
    finding: Mutex<std::collections::HashMap<String, Arc<Mutex<()>>>>,
    usb: usb::Watcher,
    /// The USB serial of the device last asked to be an accessory: its
    /// session, when it comes, remembers it.
    switched: Mutex<Option<String>>,
    watchers: Mutex<Vec<Arc<OwnedFd>>>,
    /// The tablets reached for again now (come_back), each by one thread.
    coming_back: Mutex<std::collections::HashSet<String>>,
    /// Who serves each feature now (a serial: the last one to ask).
    serving: Mutex<std::collections::HashMap<String, u64>>,
    serial: AtomicU64,
    /// The machine slept since the daemon last looked (check_resume()), and
    /// since the BLE rate limit did (ble_due()): each its own news.
    resume: plusone_link::clock::Resume,
    resume_ble: plusone_link::clock::Resume,
    /// Tablets whose session was detached with a channel open: if it ends
    /// for want of a path, they are reached for again (recover()).
    in_use: Mutex<std::collections::HashSet<String>>,
    recovering: Mutex<std::collections::HashSet<String>>,
    /// Counts the nudges (rediscover, resume) a recovery's wait ends at.
    nudges: (Mutex<u64>, std::sync::Condvar),
    /// Where the daemon listens (--listen), for listening again.
    listening: Mutex<Option<std::net::SocketAddr>>,
    /// When the idle thread (reap) last came round: the watchdog's.
    reaped: Mutex<Instant>,
}

/// What a tablet's addresses being tried needs (verify()): one trying at a
/// time, and one more waiting at most (it reads the newest addresses).
#[derive(Default)]
struct Verifying {
    running: Mutex<()>,
    queued: std::sync::atomic::AtomicBool,
}

/// A scan of Bluetooth LE for a tablet (bluez.rs) lasts this long at most...
const BLE_WINDOW: Duration = Duration::from_secs(5);
/// ...and is made for a tablet this often at most (a tablet away is reached for each second).
const BLE_EVERY: Duration = Duration::from_secs(30);

/// A tablet whose session in use ended for want of a path (the PC and the
/// tablet moved to other networks, one woke long after the other) is reached
/// for again: first after this, twice as long after each failure up to
/// RECOVER_MOST, for RECOVER_FOR in all (awake time: a suspend is not counted).
const RECOVER_FIRST: Duration = Duration::from_secs(1);
const RECOVER_MOST: Duration = Duration::from_secs(30);
const RECOVER_FOR: Duration = Duration::from_secs(10 * 60);
/// How long `open` and `connect` with a device wait for it to be found
/// (retried meanwhile: its addresses of before may be the only ones known, and
/// mDNS may not hear it yet) unless the request says ("timeout").
const REACH_WITHIN: Duration = Duration::from_secs(5);

/// The most of the addresses a tablet tells that are dialled at once.
const VERIFIED: usize = 4;

/// Whether a session's end is one to be reached for again: it was in use
/// and ended for want of a path, not closed on purpose (by us, by the
/// tablet's bye, by unpairing).
fn wants_recovery(was_in_use: bool, reason: &str) -> bool {
    was_in_use && reason.starts_with(plusone_link::session::NO_PATH)
}

fn paired(config: &Path) -> serde_json::Map<String, Value> {
    std::fs::read(config.join("paired.json")).ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default()
}

fn paired_name(entry: &Value) -> &str {
    entry.as_str().or_else(|| entry["name"].as_str()).unwrap_or("")
}

impl Daemon {
    fn new(node: Node, config: PathBuf, ours: String, state: PathBuf) -> Daemon {
        Daemon { node, config, ours, state, changing: Mutex::default(), pairing_scanning: Default::default(), scanned: Mutex::default(), verifying: Mutex::default(), finding: Mutex::default(), usb: usb::Watcher::new(),
                 switched: Mutex::default(), watchers: Mutex::default(), coming_back: Mutex::default(),
                 serving: Mutex::default(), serial: AtomicU64::new(0), resume: Default::default(),
                 resume_ble: Default::default(), in_use: Mutex::default(), recovering: Mutex::default(),
                 nudges: (Mutex::new(0), std::sync::Condvar::new()), listening: Mutex::default(),
                 reaped: Mutex::new(Instant::now()) }
    }

    fn devices(&self) -> Value {
        let mut devices = Vec::new();
        let sessions = self.node.sessions();
        for (id, entry) in paired(&self.config) {
            let session = sessions.iter().find(|s| s.peer == id);
            devices.push(json!({
                "id": id,
                "name": session.map(|s| s.name.as_str()).filter(|n| !n.is_empty()).unwrap_or(paired_name(&entry)),
                "connected": session.is_some(),
                "features": session.map(|s| s.features()).unwrap_or(json!({})),
                "rtt_ms": session.and_then(|s| s.rtt()).map(|r| r.as_secs_f64() * 1000.0),
                "path": session.and_then(|s| s.path()),
                "quic": session.is_some_and(|s| s.by_quic()),
                "transport": session.and_then(|s| s.transport()),
                "rate_kbps": session.and_then(|s| s.rate()).map(|r| r * 8 / 1000),
                "dropped": session.map(|s| s.dropped()).unwrap_or(0),
                "paths": session.map(|s| s.paths()).unwrap_or_default().iter().map(|p| p.json()).collect::<Vec<_>>(),
            }));
        }
        json!({"ok": true, "devices": devices})
    }

    fn connect(&self, request: &Value) -> Result<Value, String> {
        let timeout = request["timeout"].as_f64().filter(|t| t.is_finite()).unwrap_or(5.0).clamp(0.1, 60.0);
        let timeout = Duration::from_secs_f64(timeout);
        let session = match (request["address"].as_str(), request["device"].as_str()) {
            (Some(address), _) => {
                let address = address.parse().map_err(|e| format!("the address: {e}"))?;
                if let Some(kind @ ("p2p" | "ap")) = request["kind"].as_str() {
                    self.node.connect_as(address, timeout, kind)?
                } else {
                    let session = self.node.connect(address, timeout)?;
                    self.reached(&session.peer, address);
                    session
                }
            }
            (None, Some(device)) => self.session_within(device, timeout)?,
            (None, None) => return Err("no address or device".into()),
        };
        Ok(json!({"ok": true, "device": session.peer, "name": session.name}))
    }

    /// A path on a stream an app made and hands over (its descriptor with
    /// the request): a Bluetooth socket ("bt"), the PC making the session.
    fn stream(&self, request: &Value, given: Option<OwnedFd>) -> Result<Value, String> {
        let fd = given.ok_or("no descriptor")?;
        let kind = match request["kind"].as_str() {
            Some(kind @ "bt") => kind,
            _ => return Err("not a kind of stream path".into()),
        };
        let stream = std::os::unix::net::UnixStream::from(fd);  // read, write, shut down: any stream socket
        stream.set_nonblocking(false).map_err(|e| e.to_string())?;  // as it came: the handshake waits on it
        let session = self.node.connect_stream(Box::new(stream), kind)?;
        Ok(json!({"ok": true, "device": session.peer, "name": session.name}))
    }

    fn remembered(&self) -> serde_json::Map<String, Value> {
        std::fs::read(&self.state).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .and_then(|v| v.as_object().cloned()).unwrap_or_default()
    }

    /// Where a tablet was reached (an address we dialled): one more of its addresses.
    fn reached(&self, device: &str, address: std::net::SocketAddr) {
        self.learn(device, &[address]);
    }

    /// Whether a tablet is due to be looked for over Bluetooth LE: not
    /// within BLE_EVERY of the last time (noted now, if it is).
    fn ble_due(&self, device: &str, now: std::time::Instant) -> bool {
        let mut scanned = self.scanned.lock().unwrap();
        // Slept since: the last look (monotonic time stood still) is of another place.
        if self.resume_ble.slept().is_some() {
            scanned.clear();
        }
        if scanned.get(device).is_some_and(|last| now.duration_since(*last) < BLE_EVERY) {
            return false;
        }
        scanned.insert(device.to_owned(), now);
        true
    }

    /// Where the tablet advertises that it can be dialled (ble.rs), read in a
    /// scan of Bluetooth LE for BLE_WINDOW at most: BlueZ and an adapter on
    /// are needed, and the tablet within reach.
    fn by_ble(&self, device: &str) -> Option<std::net::SocketAddr> {
        if !self.ble_due(device, std::time::Instant::now()) {
            return None;
        }
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let found = bluez::scan(BLE_WINDOW, plusone_link::ble::COMPANY,
                                |data| plusone_link::ble::read(device, &self.ours, now, data));
        match found {
            Some(address) => log!("{}: advertises {address} over Bluetooth LE", &device[..8.min(device.len())]),
            None => log!("{}: not heard over Bluetooth LE", &device[..8.min(device.len())]),
        }
        found
    }

    /// The addresses a tablet told (its "net" message), on a network we are
    /// on, tried one by one on a thread: kept only those that answer, as the
    /// tablet itself (its certificate). A network of another place with the
    /// same addresses (192.168.1.x are in every other home), or one where
    /// clients cannot reach each other, answers nothing, or another device:
    /// kept, it would cost a try every time the cable is out.
    fn verify(self: &Arc<Self>, session: Arc<plusone_link::Session>) {
        let verifying = self.verifying.lock().unwrap().entry(session.peer.clone()).or_default().clone();
        if verifying.queued.swap(true, Ordering::SeqCst) {
            return;  // one waits already: it reads what is told by then
        }
        let (daemon, waiting) = (self.clone(), verifying.clone());
        let spawned = std::thread::Builder::new().name("link-verify".into()).spawn(move || {
            let _one_at_a_time = waiting.running.lock().unwrap();
            waiting.queued.store(false, Ordering::SeqCst);
            daemon.verified(&session, |address| daemon.answers(&session.peer, address));
        });
        if spawned.is_err() {
            verifying.queued.store(false, Ordering::SeqCst);
        }
    }

    /// The addresses the session's tablet told that answer (answers), not
    /// known yet, kept.
    fn verified(&self, session: &plusone_link::Session, answers: impl Fn(std::net::SocketAddr) -> bool) {
        let known = addresses::read(self.remembered().get(&session.peer));
        let told: Vec<_> = session.addresses().into_iter()
            .filter(|a| plusone_link::sys::on_link(a.ip()) && !known.contains(a)).take(VERIFIED).collect();
        let mut found = Vec::new();
        for address in told {
            if session.is_closed() {
                return;
            }
            if answers(address) {
                found.push(address);
            }
        }
        if !found.is_empty() {
            log!("{}: reachable at {}", session.name,
                 found.iter().map(|a| a.to_string()).collect::<Vec<_>>().join(", "));
            self.learn(&session.peer, &found);
        }
    }

    /// Whether the device answers at address: a session's path made there
    /// (the one it has is kept if it is the better: a cable), by its certificate.
    fn answers(&self, device: &str, address: std::net::SocketAddr) -> bool {
        match self.node.connect(address, Duration::from_millis(1500)) {
            Ok(session) if session.peer == device => true,
            Ok(session) => {
                log!("{address}: {} answered, not the tablet that told it", &session.peer[..8]);
                false
            }
            Err(e) => {
                log!("{address}: told by the tablet, no answer ({e}): not kept");
                false
            }
        }
    }

    /// Addresses of a tablet, known now: kept with those it had on other
    /// networks, the ones of the same network they replace (addresses.rs).
    fn learn(&self, device: &str, new: &[std::net::SocketAddr]) {
        let networks = plusone_link::sys::networks();
        self.change(|state| {
            let before = addresses::read(state.get(device));
            let merged = addresses::merge(&before, new, &networks);
            if merged == before {
                return false;
            }
            state.insert(device.to_owned(), addresses::write(&merged));
            true
        });
    }

    /// The session with a paired tablet: the one up, or a new one where it
    /// was last reached and wherever mDNS finds it, at once (the first to
    /// answer wins).
    fn session(&self, device: &str) -> Result<Arc<plusone_link::Session>, String> {
        // One up, or waiting for its next path (what is opened on it waits too).
        if let Some(session) = self.node.session(device).filter(|s| !s.is_closed()) {
            return Ok(session);
        }
        self.reach(device)
    }

    /// As session(), retried for up to within when the tablet is not found
    /// (not paired: at once): the addresses known may all be of a network
    /// the PC left, and mDNS may not hear the tablet yet (it woke after
    /// the PC, say), which is no reason to fail for good.
    fn session_within(&self, device: &str, within: Duration) -> Result<Arc<plusone_link::Session>, String> {
        let until = Instant::now() + within;
        loop {
            match self.session(device) {
                Ok(session) => return Ok(session),
                Err(e) => {
                    if !paired(&self.config).contains_key(device) || Instant::now() >= until {
                        return Err(e);
                    }
                    std::thread::sleep(Duration::from_millis(300));
                }
            }
        }
    }

    /// The tablet, reached anew: where it was last reached, else wherever
    /// mDNS finds it (looked for meanwhile, connected to only if the first
    /// failed: never two at once). A session it has with us goes on there.
    fn reach(&self, device: &str) -> Result<Arc<plusone_link::Session>, String> {
        if !paired(&self.config).contains_key(device) {
            return Err("not a paired tablet".into());
        }
        // One at a time for each tablet, not for all: one behind a host
        // slow to answer (up to 8 s of handshake, 3 of mDNS) holds up none
        // of the others.
        let finding = self.finding.lock().unwrap().entry(device.to_owned()).or_default().clone();
        let _one_at_a_time = finding.lock().unwrap();
        if let Some(session) = self.node.session(device).filter(|s| !s.is_closed() && s.path().is_some()) {
            return Ok(session);  // reached while this waited
        }
        let (id, ours) = (device.to_owned(), self.ours.clone());
        let mut why = Vec::new();
        // Where it was reached before, or told it can be (over a cable, say),
        // on the networks this PC is on now; those of others stay for later.
        let remembered = addresses::to_dial(&addresses::read(self.remembered().get(device)),
                                            &plusone_link::sys::networks());
        let attempt = |address: std::net::SocketAddr, why: &mut Vec<String>| match self.node.connect(address, Duration::from_millis(1500)) {
            Ok(session) if session.peer == device => {
                self.reached(device, address);
                Some(session)
            }
            Ok(session) => {
                why.push(format!("{} answered at {address}", &session.peer[..8]));
                None
            }
            Err(e) => {
                why.push(e);
                None
            }
        };
        // All at once, the first to answer taken: where it was reached before
        // (each up to its 1.5 s: a tablet at the second of two addresses
        // waited for the first's timeout), and wherever mDNS finds it, which
        // is looked for meanwhile (not after: addresses of a network left
        // answer nothing, and each waited its timeout before the tablet,
        // there all along, was looked for).
        let (tried, results) = std::sync::mpsc::channel();
        let found = Arc::new(std::sync::atomic::AtomicBool::new(false));
        for address in remembered.iter().copied() {
            let (node, tried) = (self.node.clone(), tried.clone());
            let _ = std::thread::Builder::new().name("link-dial".into()).spawn(move || {
                let _ = tried.send((Some(address), node.connect(address, Duration::from_millis(1500))));
            });
        }
        {
            // A name of its own (unnamed, it took its caller's: come_back's).
            let (node, tried, found, remembered) = (self.node.clone(), tried.clone(), found.clone(), remembered.clone());
            let looking = std::thread::Builder::new().name("link-find".into()).spawn(move || {
                let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
                let mine = |f: &plusone_link::mdns::Found| plusone_link::mdns::announces(f, &id, &ours, now);
                let heard = plusone_link::mdns::browse(SERVICE, Duration::from_secs(3), mine).map_err(|e| e.to_string())
                    .and_then(|all| match all.iter().find(|f| mine(f)) {
                        Some(found) => Ok(found.address),
                        None => {
                            // What is there that is not this tablet: a lab's other tablets, say.
                            let seen: Vec<String> = all.iter().map(|f| format!("{} at {}",
                                f.txt.get("name").map_or("a tablet", |n| n.as_str()), f.address.ip())).collect();
                            Err(if seen.is_empty() { "not found nearby".to_owned() }
                                else { format!("not found nearby (others there: {})", seen.join(", ")) })
                        }
                    });
                match heard {
                    // Where one of the tries was: that one's.
                    Ok(address) if remembered.contains(&address) => {}
                    // One already taken: not another path to it.
                    Ok(_) if found.load(Ordering::SeqCst) => {}
                    Ok(address) => {
                        let _ = tried.send((Some(address), node.connect(address, Duration::from_millis(1500))));
                    }
                    Err(e) => {
                        let _ = tried.send((None, Err(e)));
                    }
                }
            });
            if looking.is_err() {
                why.push("mDNS failed".into());
            }
        }
        drop(tried);
        while let Ok((address, result)) = results.recv() {
            match result {
                Ok(session) if session.peer == device => {
                    found.store(true, Ordering::SeqCst);
                    if let Some(address) = address {
                        self.reached(device, address);
                    }
                    return Ok(session);
                }
                Ok(session) => why.push(format!("{} answered at {}", &session.peer[..8],
                                                address.map_or(String::new(), |a| a.to_string()))),
                Err(e) => why.push(e),
            }
        }
        // Where multicast does not go and the last addresses no longer hold:
        // the tablet's own advertisement, which only this PC can read.
        match self.by_ble(device) {
            Some(address) if !remembered.contains(&address) => {
                if let Some(session) = attempt(address, &mut why) {
                    return Ok(session);
                }
            }
            Some(_) => {}  // where one of the tries was
            None => why.push("not heard over Bluetooth LE".into()),
        }
        Err(if why.is_empty() { "not reached".into() } else { why.join("; ") })
    }

    fn browse(&self, request: &Value) -> Result<Value, String> {
        let wait = request["wait"].as_f64().filter(|w| w.is_finite()).unwrap_or(1.5).clamp(0.1, 10.0);
        let wait = Duration::from_secs_f64(wait);
        let found = plusone_link::mdns::browse(SERVICE, wait, |_| false).map_err(|e| e.to_string())?;
        let tablets: Vec<Value> = found.iter().map(|f| json!({
            "id": f.txt.get("id"), "name": f.txt.get("name"), "version": f.txt.get("v"),
            "address": f.address.to_string()})).collect();
        Ok(json!({"ok": true, "tablets": tablets}))
    }

    /// The tablets heard holding pairing open over Bluetooth LE (ble.rs), one
    /// scan at a time: for another that asks meanwhile, none and "busy".
    fn pairing_scan(&self, request: &Value) -> Value {
        let wait = request["wait"].as_f64().filter(|w| w.is_finite()).unwrap_or(3.0).clamp(1.0, 8.0);
        if self.pairing_scanning.swap(true, Ordering::SeqCst) {
            return json!({"ok": true, "tablets": [], "busy": true});
        }
        // Let go however the scan ends (a panic in it too): the next may scan.
        struct Scanning<'a>(&'a std::sync::atomic::AtomicBool);
        impl Drop for Scanning<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::SeqCst);
            }
        }
        let scanning = Scanning(&self.pairing_scanning);
        let found = bluez::pairing(Duration::from_secs_f64(wait));
        drop(scanning);
        let tablets: Vec<Value> = found.iter().map(|t| json!({
            "id": t.id, "name": t.name, "address": t.address.ip().to_string(), "port": t.address.port()})).collect();
        json!({"ok": true, "tablets": tablets})
    }

    /// The cable, every usb::EVERY.
    fn watch_usb(self: &Arc<Self>) {
        let me = self.clone();
        let connect: Arc<dyn Fn(std::os::unix::net::UnixStream, &usb::Device) -> Result<String, String> + Send + Sync> =
            Arc::new(move |stream, device| me.by_cable(stream, device));
        loop {
            std::thread::sleep(usb::EVERY);
            let state = self.remembered();
            let serials: Vec<String> = state.get("usb").and_then(Value::as_array).into_iter().flatten()
                .filter_map(|s| s.as_str().map(str::to_owned)).collect();
            self.usb.look(&|serial| serials.iter().any(|s| s == serial),
                          &|device| *self.switched.lock().unwrap() = Some(device.serial.clone()),
                          connect.clone());
        }
    }

    /// A session made on the accessory's stream (or a path for the one
    /// there is): its device id. Taken to carry what the cable's speed
    /// says until what it drains is measured (usb::Device::prior; the
    /// session's own prior for a cable if not known), said once. The
    /// session goes on over the cable (the carrier or a reserve) until its
    /// stream on it ends: usb.rs waits for that before the cable carries
    /// the next. (Given up 5 s on with the session not on the cable, a
    /// reserve that stayed one was taken for over, and the accessory it
    /// held for free.)
    fn by_cable(&self, stream: std::os::unix::net::UnixStream, device: &usb::Device) -> Result<String, String> {
        let (stream, speed): (Box<dyn plusone_link::stream::Stream>, String) = match (device.prior(), device.speed) {
            (Some(prior), Some(speed)) => (Box::new(plusone_link::stream::Rated::new(stream, prior)),
                                           format!("{speed} Mbit/s, taken to carry {} until measured", prior * 8 / 1_000_000)),
            _ => (Box::new(stream), "its speed not known".into()),
        };
        let session = self.node.connect_stream(stream, "usb")?;
        log!("usb: a session with {} by cable ({speed})", session.name);
        if let Some(serial) = self.switched.lock().unwrap().take().filter(|s| !s.is_empty()) {
            self.remember_usb(&serial);
        }
        Ok(session.peer.clone())
    }

    fn remember_usb(&self, serial: &str) {
        self.change(|state| {
            let mut serials: Vec<Value> = state.get("usb").and_then(Value::as_array).cloned().unwrap_or_default();
            if serials.iter().any(|s| s.as_str() == Some(serial)) {
                return false;
            }
            serials.push(json!(serial));
            state.insert("usb".into(), Value::Array(serials));
            true
        });
    }

    /// The state as change leaves it (it says whether it changed it), one
    /// change at a time.
    fn change(&self, change: impl FnOnce(&mut serde_json::Map<String, Value>) -> bool) {
        let _one_at_a_time = self.changing.lock().unwrap();
        let mut state = self.remembered();
        if !change(&mut state) {
            return;
        }
        if let Some(parent) = self.state.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        // A file of each save's own (another plus-one-link may save too),
        // in its place whole.
        static SAVES: AtomicU64 = AtomicU64::new(0);
        let part = self.state.with_extension(format!("{}.{}.part", std::process::id(), SAVES.fetch_add(1, Ordering::Relaxed)));
        if std::fs::write(&part, Value::Object(state).to_string()).is_err() || std::fs::rename(&part, &self.state).is_err() {
            let _ = std::fs::remove_file(&part);
        }
    }

    fn queued(&self, request: &Value) -> Result<Value, String> {
        let session = self.node.session(request["device"].as_str().ok_or("no device")?).ok_or("not connected")?;
        Ok(json!({"ok": true, "queued": session.queued(), "dropped": session.dropped()}))
    }

    /// Sessions with no channel for IDLE: closed.
    fn reap(self: &Arc<Self>) {
        let mut idle: std::collections::HashMap<String, std::time::Instant> = std::collections::HashMap::new();
        loop {
            std::thread::sleep(IDLE / 4);
            let now = std::time::Instant::now();
            *self.reaped.lock().unwrap() = now;
            self.check_resume();
            // Forgotten by the user meanwhile: over now.
            self.node.check_paired();
            let sessions = self.node.sessions();
            idle.retain(|peer, _| sessions.iter().any(|s| &s.peer == peer));
            for session in sessions {
                // By cable: kept (the tablet charges; its Wi-Fi is not woken).
                if session.channels() > 0 || session.path().as_deref() == Some("usb") {
                    idle.remove(&session.peer);
                } else if now.duration_since(*idle.entry(session.peer.clone()).or_insert(now)) >= IDLE {
                    log!("{}: idle, closed", session.name);
                    session.close();
                }
            }
        }
    }

    fn open(&self, request: &Value) -> Result<(Value, OwnedFd), String> {
        let device = request["device"].as_str().ok_or("no device")?;
        let within = request["timeout"].as_f64().filter(|t| t.is_finite()).map_or(REACH_WITHIN, |t| Duration::from_secs_f64(t.clamp(0.1, 60.0)));
        let session = self.session_within(device, within)?;
        let class = request["class"].as_str().and_then(Class::parse).ok_or("no class")?;
        let feature = request["feature"].as_str().ok_or("no feature")?;
        let channel = session.open(feature, request["channel"].as_str().unwrap_or(""), class)?;
        Ok((json!({"ok": true, "id": channel.id}), channel.into_fd()))
    }

    /// The feature, and the serial it is served under for this app.
    fn serve(self: &Arc<Self>, request: &Value, client: Arc<OwnedFd>) -> Result<(String, u64), String> {
        let feature = request["feature"].as_str().filter(|f| !f.is_empty()).ok_or("no feature")?.to_owned();
        let version = request.get("version").map_or(Some(1), |v| v.as_u64().and_then(|v| u32::try_from(v).ok()))
            .ok_or("the version: a whole number under 2^32")?;
        // The serial and the node's handler of the same app, whoever comes last.
        let mut serving = self.serving.lock().unwrap();
        let serial = self.serial.fetch_add(1, Ordering::Relaxed);
        serving.insert(feature.clone(), serial);
        self.node.serve(&feature, version, move |incoming| {
            let channel = incoming.channel;
            let event = json!({"event": "incoming", "device": incoming.session.peer, "feature": channel.feature,
                               "channel": channel.name, "class": channel.class.name(), "id": channel.id});
            // The app gone meanwhile: the channel closes with ours. One
            // that takes nothing for OFFER_STALL (stuck, not reading) would
            // hold this thread, the channel and its session for as long as
            // it lives: it loses the channel and is hung up on, as a
            // watcher that cannot be told (it sees its end).
            if let Err(e) = api::send_within(client.as_raw_fd(), &event, Some(channel.into_fd()), OFFER_STALL) {
                if e.kind() == std::io::ErrorKind::TimedOut {
                    log!("an app serving {} took nothing for {} s: hung up on", event["feature"].as_str().unwrap_or(""),
                         OFFER_STALL.as_secs());
                }
                api::hang_up(client.as_raw_fd());
            }
        });
        Ok((feature, serial))
    }

    fn event(self: &Arc<Self>, event: Event) {
        // Not on QUIC, whose controller tells it soon: the path's budget
        // now (Bluetooth's, a cable's: what its stream drains, its prior
        // until measured), or none (TCP: the apps follow their own way).
        let budget = |session: &plusone_link::Session| {
            (!session.by_quic()).then(|| json!({"event": "budget", "device": session.peer,
                                               "kbps": session.rate().map(|rate| rate * 8 / 1000)}))
        };
        // What this daemon keeps of how a session went (recover()).
        match &event {
            Event::Detached(session) if session.channels() > 0 => {
                self.in_use.lock().unwrap().insert(session.peer.clone());
            }
            Event::Up(session) | Event::Moved(session) => {
                self.in_use.lock().unwrap().remove(&session.peer);
            }
            Event::Gone(device, reason) => {
                let was_in_use = self.in_use.lock().unwrap().remove(device);
                if wants_recovery(was_in_use, reason) {
                    self.recover(device.clone());
                }
            }
            _ => {}
        }
        let (message, also) = match event {
            Event::Up(session) => (json!({"event": "up", "device": session.peer, "name": session.name,
                                          "features": session.features(), "path": session.path(),
                                          "transport": session.transport()}),
                                   budget(&session)),
            Event::Moved(session) => (json!({"event": "moved", "device": session.peer, "path": session.path(),
                                             "transport": session.transport()}),
                                      budget(&session)),
            Event::Budget(session, rate) => {
                (json!({"event": "budget", "device": session.peer, "kbps": rate * 8 / 1000}), None)
            }
            Event::Path(session, path) => {
                let mut message = path.json();
                message["event"] = json!("path");
                message["device"] = json!(session.peer);
                (message, None)
            }
            Event::Detached(session) => {
                self.come_back(session.clone());
                (json!({"event": "detached", "device": session.peer}), None)
            }
            Event::Gone(device, reason) => (json!({"event": "gone", "device": device, "reason": reason}), None),
            Event::Net(session) => {
                self.verify(session);
                return;
            }
            Event::ListenerDown(kind) => {
                self.relisten(kind);
                return;
            }
        };
        for message in std::iter::once(message).chain(also) {
            self.tell(&message);
        }
    }

    /// The machine slept since this last looked (the daemon's own detector,
    /// beside each session's: sessions with no thread to look have none
    /// else): everything is tried again as for a rediscovery.
    fn check_resume(self: &Arc<Self>) {
        if let Some(slept) = self.resume.slept() {
            log!("the machine slept {:.0} s", slept.as_secs_f64());
            self.kicked();
        }
    }

    /// Every path tried at once (the sessions find a dead one lost within
    /// about a second), the BLE rate limit reset, the recoveries waiting
    /// woken and the tablets with no path reached for now: the one function
    /// a resume, a change of network and an app's word share.
    fn kicked(self: &Arc<Self>) {
        self.node.kick();
        self.scanned.lock().unwrap().clear();
        self.nudge();
        for session in self.node.sessions() {
            if !session.is_closed() && session.path().is_none() {
                self.come_back(session);
            }
        }
    }

    /// {"op": "rediscover"}: kicked(), the sessions with no path closed, the
    /// addresses of networks this PC is not on forgotten.
    fn rediscover(self: &Arc<Self>) -> Value {
        let mut dropped = 0;
        for session in self.node.sessions() {
            if !session.is_closed() && session.path().is_none() {
                session.close();  // no path: nothing to say bye on, at once
                dropped += 1;
            }
        }
        let networks = plusone_link::sys::networks();
        let forgot = std::cell::Cell::new(0usize);
        self.change(|state| {
            let mut changed = false;
            for (_, entry) in state.iter_mut().filter(|(key, _)| key.as_str() != "usb") {
                let known = addresses::read(Some(entry));
                let kept = addresses::on_networks(&known, &networks);
                if kept.len() != known.len() {
                    forgot.set(forgot.get() + known.len() - kept.len());
                    *entry = addresses::write(&kept);
                    changed = true;
                }
            }
            changed
        });
        log!("rediscovering: {dropped} sessions without a path closed, {} addresses forgotten", forgot.get());
        self.kicked();
        json!({"ok": true, "dropped": dropped, "forgot": forgot.get()})
    }

    /// Whoever waits in recover() woken.
    fn nudge(&self) {
        *self.nudges.0.lock().unwrap() += 1;
        self.nudges.1.notify_all();
    }

    /// Waits up to wait, looking at the clock for a sleep each few seconds:
    /// false if a nudge ended it early.
    fn pause(self: &Arc<Self>, wait: Duration) -> bool {
        let until = Instant::now() + wait;
        let seen = *self.nudges.0.lock().unwrap();
        loop {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return true;
            }
            let guard = self.nudges.0.lock().unwrap();
            let (guard, _) = self.nudges.1.wait_timeout_while(guard, left.min(Duration::from_secs(5)), |now| *now == seen).unwrap();
            if *guard != seen {
                return false;
            }
            drop(guard);
            self.check_resume();
        }
    }

    /// A tablet whose session in use ended for want of a path (they moved
    /// to other networks, and one woke long after the other: more than
    /// RESUME_WAIT_IN_USE) is reached for again, backing off, for
    /// RECOVER_FOR: the session made then is up for the apps that watch
    /// (they open their channels again), closed after IDLE if none do.
    fn recover(self: &Arc<Self>, device: String) {
        if !self.recovering.lock().unwrap().insert(device.clone()) {
            return;
        }
        let (me, id) = (self.clone(), device.clone());
        let spawned = std::thread::Builder::new().name("link-recover".into()).spawn(move || {
            let (until, mut wait) = (Instant::now() + RECOVER_FOR, RECOVER_FIRST);
            let label = id[..8.min(id.len())].to_owned();
            log!("{label}: its session in use ended for want of a path: reached for again");
            loop {
                if !me.pause(wait) {
                    wait = RECOVER_FIRST;  // nudged: what changed may mend it now
                }
                if me.node.is_closed() || !paired(&me.config).contains_key(&id) || Instant::now() >= until {
                    break;
                }
                // One made meanwhile (an app's open, come_back) is theirs now.
                if me.node.session(&id).is_some_and(|s| !s.is_closed()) {
                    break;
                }
                match me.reach(&id) {
                    Ok(session) => {
                        log!("{label}: reached again ({})", session.name);
                        break;
                    }
                    Err(e) => {
                        log!("{label}: not back yet ({e})");
                        wait = (wait * 2).min(RECOVER_MOST);
                    }
                }
            }
            me.recovering.lock().unwrap().remove(&id);
        });
        if spawned.is_err() {
            self.recovering.lock().unwrap().remove(&device);
        }
    }

    /// A listener of the node's died (Event::ListenerDown): the daemon's own
    /// (--listen) made again at the same address, tried each second (up to
    /// RECOVER_MOST) until it is.
    fn relisten(self: &Arc<Self>, kind: &'static str) {
        let Some(address) = *self.listening.lock().unwrap() else {
            return log!("the {kind} listener is down (the daemon listens for none)");
        };
        let me = self.clone();
        let _ = std::thread::Builder::new().name("link-relisten".into()).spawn(move || {
            let mut wait = Duration::from_secs(1);
            while !me.node.is_closed() {
                let made = if kind == "tcp" { me.node.listen(address) } else { me.node.listen_quic(address) };
                match made {
                    Ok(bound) => return log!("listening again at {bound} ({kind})"),
                    Err(e) => log!("cannot listen again at {address} ({kind}): {e}"),
                }
                std::thread::sleep(wait);
                wait = (wait * 2).min(RECOVER_MOST);
            }
        });
    }

    /// An event to the apps that watch, never waiting on one: one that does
    /// not read loses it; one that cannot be told (gone, broken) watches no
    /// more, and its connection is shut: the app sees its end.
    fn tell(&self, message: &Value) {
        self.watchers.lock().unwrap().retain(|watcher| match api::send_now(watcher.as_raw_fd(), message) {
            Err(e) if e.kind() != std::io::ErrorKind::WouldBlock => {
                api::hang_up(watcher.as_raw_fd());
                false
            }
            _ => true,
        });
    }

    /// A session's path lost: another made at once, the network's (the
    /// cable's, if it is plugged in, comes by itself: usb.rs), until it
    /// is on again or over. One thread for each tablet, however many
    /// times its session was detached meanwhile (each a thread of its
    /// own, a session flapping left several reaching for it each second).
    fn come_back(self: &Arc<Self>, session: Arc<plusone_link::Session>) {
        let (peer, name) = (session.peer.clone(), session.name.clone());
        drop(session);
        if !self.coming_back.lock().unwrap().insert(peer.clone()) {
            return;
        }
        let (me, device) = (self.clone(), peer.clone());
        let spawned = std::thread::Builder::new().name("link-come-back".into()).spawn(move || loop {
            // Its session (a newer one's too) while it waits for a path.
            let away = || me.node.session(&device).is_some_and(|s| !s.is_closed() && s.path().is_none());
            if !away() {
                let mut coming_back = me.coming_back.lock().unwrap();
                // Detached again meanwhile: that come_back found this one going.
                if !away() {
                    coming_back.remove(&device);
                    return;
                }
                continue;
            }
            if let Err(e) = me.reach(&device) {
                log!("{name}: not reached yet ({e})");
            }
            std::thread::sleep(Duration::from_secs(1));
        });
        if spawned.is_err() {
            self.coming_back.lock().unwrap().remove(&peer);
        }
    }

    /// One app's connection: its requests, until it goes.
    fn client(self: Arc<Self>, client: OwnedFd) {
        let client = Arc::new(client);
        let mut buf = vec![0u8; REQUEST];
        let mut served: Vec<(String, u64)> = Vec::new();
        while let Ok(Some(received)) = api::receive(client.as_raw_fd(), &mut buf) {
            let request = match received {
                Ok((length, given)) => serde_json::from_slice::<Value>(&buf[..length]).map(|r| (r, given)).map_err(|e| e.to_string()),
                Err(refused) => Err(refused.to_owned()),
            };
            let (request, given) = match request {
                Ok(request) => request,
                Err(e) => {
                    let _ = api::send(client.as_raw_fd(), &json!({"ok": false, "error": e}), None);
                    continue;
                }
            };
            let (reply, fd) = match request["op"].as_str().unwrap_or("") {
                "devices" => (Ok(self.devices()), None),
                "connect" => (self.connect(&request), None),
                "stream" => (self.stream(&request, given), None),
                "browse" => (self.browse(&request), None),
                "pairing_scan" => (Ok(self.pairing_scan(&request)), None),
                "queued" => (self.queued(&request), None),
                "usb" => match request.get("use").map_or(Some(true), Value::as_bool) {
                    Some(on) => {
                        self.usb.ask(on);
                        (Ok(json!({"ok": true})), None)
                    }
                    None => (Err("use: true or false".into()), None),
                },
                "rediscover" => (Ok(self.rediscover()), None),
                "close" => {
                    if let Some(session) = request["device"].as_str().and_then(|d| self.node.session(d)) {
                        session.close();
                    }
                    (Ok(json!({"ok": true})), None)
                }
                "open" => match self.open(&request) {
                    Ok((reply, fd)) => (Ok(reply), Some(fd)),
                    Err(e) => (Err(e), None),
                },
                "serve" => match self.serve(&request, client.clone()) {
                    Ok(serving) => {
                        served.push(serving);
                        (Ok(json!({"ok": true})), None)
                    }
                    Err(e) => (Err(e), None),
                },
                "watch" => {
                    self.watchers.lock().unwrap().push(client.clone());
                    (Ok(json!({"ok": true})), None)
                }
                other => (Err(format!("no such request: {other:?}")), None),
            };
            let reply = reply.unwrap_or_else(|e| json!({"ok": false, "error": e}));
            if api::send(client.as_raw_fd(), &reply, fd).is_err() {
                break;
            }
        }
        // Gone: what it served (unless another app took it over since), its events.
        for (feature, serial) in served {
            let mut serving = self.serving.lock().unwrap();
            if serving.get(&feature) == Some(&serial) {
                serving.remove(&feature);
                self.node.unserve(&feature);
            }
        }
        self.watchers.lock().unwrap().retain(|watcher| !Arc::ptr_eq(watcher, &client));
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let value = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned();
    let home = std::env::var("HOME").unwrap_or_default();
    let config = PathBuf::from(value("--config").unwrap_or_else(|| {
        let base = std::env::var("XDG_CONFIG_HOME").unwrap_or_else(|_| format!("{home}/.config"));
        format!("{base}/plus-one/companion")
    }));
    let socket = PathBuf::from(value("--socket").unwrap_or_else(|| {
        let runtime = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| format!("/run/user/{}", unsafe { libc::getuid() }));
        format!("{runtime}/plus-one/link")
    }));
    let name = value("--name").unwrap_or_else(|| {
        std::fs::read_to_string("/proc/sys/kernel/hostname").map(|h| h.trim().to_owned()).unwrap_or_default()
    });
    let identity = match Identity::from_pem_files(&config.join("cert.pem").to_string_lossy(),
                                                  &config.join("key.pem").to_string_lossy()) {
        Ok(identity) => identity,
        Err(e) => {
            log!("no identity ({e}): Plus One makes it on first use");
            std::process::exit(1);
        }
    };
    let paired_in = config.clone();
    let node = match Node::new(&name, &identity, Arc::new(move |fp: &str| paired(&paired_in).contains_key(fp))) {
        Ok(node) => node,
        Err(e) => {
            log!("{e}");
            std::process::exit(1);
        }
    };
    let state = PathBuf::from(value("--state").unwrap_or_else(|| {
        let base = std::env::var("XDG_STATE_HOME").unwrap_or_else(|_| format!("{home}/.local/state"));
        format!("{base}/plus-one/link.json")
    }));
    let daemon = Arc::new(Daemon::new(node.clone(), config, identity.fingerprint(), state));
    let cable = daemon.clone();
    std::thread::Builder::new().name("link-usb".into()).spawn(move || cable.watch_usb()).unwrap();
    let reaper = daemon.clone();
    std::thread::Builder::new().name("link-idle".into()).spawn(move || reaper.reap()).unwrap();
    let events = daemon.clone();
    node.on_event(move |event| events.event(event));
    // A TCP session moves to QUIC where the tablet takes it (its hello says
    // so): the video's frames in groups, one controller for all (0.11.0 on;
    // PLUSONE_LINK_QUIC=0 keeps it on TCP).
    if std::env::var("PLUSONE_LINK_QUIC").as_deref() != Ok("0") {
        node.upgrade_to_quic(true);
        log!("QUIC: TCP paths move to it where the tablet takes it");
    }
    if let Some(address) = value("--listen") {
        match address.parse().map_err(|e| format!("{e}")).and_then(|a| node.listen(a).map_err(|e| e.to_string())) {
            Ok(bound) => {
                log!("listening at {bound}");
                *daemon.listening.lock().unwrap() = Some(bound);
                match node.listen_quic(bound) {
                    Ok(quic) => log!("QUIC at {quic}"),
                    Err(e) => log!("no QUIC at {bound}: {e}"),
                }
            }
            Err(e) => log!("cannot listen at {address}: {e}"),
        }
    }
    let listener = match api::listen(&socket) {
        Ok(listener) => listener,
        Err(e) => {
            log!("{}: {e}", socket.display());
            std::process::exit(1);
        }
    };
    log!("apps at {}", socket.display());
    // The networks watched: a change of address wakes the rediscovery by itself.
    let networks = daemon.clone();
    let _ = std::thread::Builder::new().name("link-netlink".into()).spawn(move || watch_networks(networks));
    // systemd's watchdog, if the unit has one.
    let watched = daemon.clone();
    let watched_socket = socket.clone();
    let _ = std::thread::Builder::new().name("link-watchdog".into()).spawn(move || watch_daemon(watched, watched_socket));
    loop {
        match api::accept(&listener) {
            Ok(Some(client)) => {
                let daemon = daemon.clone();
                let _ = std::thread::Builder::new().name("link-app".into()).spawn(move || daemon.client(client));
            }
            Ok(None) => log!("an app of another user, shut out"),
            Err(e) => {
                log!("accept: {e}");
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

/// The kernel's word of a network changed (netlink.rs) rediscovers, if the
/// networks this PC is on are not what they were (virtual ones come and go
/// with each container: not the tablet's).
fn watch_networks(daemon: Arc<Daemon>) {
    let watch = match netlink::Watch::open() {
        Ok(watch) => watch,
        Err(e) => return log!("the networks are not watched: {e}"),
    };
    let mut known = netlink::snapshot(&plusone_link::sys::networks());
    loop {
        if let Err(e) = watch.changed() {
            return log!("the networks are not watched any more: {e}");
        }
        let now = netlink::snapshot(&plusone_link::sys::networks());
        if now != known {
            log!("the networks changed: {}", if now.is_empty() { "none".to_owned() } else { now.join(", ") });
            known = now;
            daemon.rediscover();
        }
    }
}

/// How long the idle thread may go without coming round before the daemon is
/// taken for stuck (it comes each IDLE / 4).
const REAP_STUCK: Duration = Duration::from_secs(3 * 15);

/// Whether the daemon is well: its idle thread came round lately and it
/// answers a request of its socket.
fn well(daemon: &Daemon, socket: &Path) -> Result<(), String> {
    let since = daemon.reaped.lock().unwrap().elapsed();
    if since > REAP_STUCK {
        return Err(format!("the idle thread has not come round in {} s", since.as_secs()));
    }
    watchdog::answers(socket, Duration::from_secs(5))
}

/// WATCHDOG=1 to systemd each half of its WatchdogSec while the daemon is
/// well: one that is not is killed and started again (watchdog.rs).
fn watch_daemon(daemon: Arc<Daemon>, socket: PathBuf) {
    let Some(period) = watchdog::period(std::env::var("WATCHDOG_USEC").ok().as_deref(),
                                        std::env::var("WATCHDOG_PID").ok().as_deref(), std::process::id()) else { return };
    let Ok(notify) = std::env::var("NOTIFY_SOCKET") else { return };
    loop {
        std::thread::sleep(period);
        match well(&daemon, &socket) {
            Ok(()) => {
                if let Err(e) = watchdog::notify(&notify, "WATCHDOG=1") {
                    log!("the watchdog is not told: {e}");
                }
            }
            Err(e) => log!("not well ({e}): the watchdog is left to bark"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::FromRawFd;

    fn identity() -> Identity {
        let made = rcgen::generate_simple_self_signed(vec!["plus-one".into()]).unwrap();
        Identity::new(made.cert.der().to_vec(), made.key_pair.serialize_der()).unwrap()
    }

    /// A folder of the test's own, empty.
    fn folder(name: &str) -> PathBuf {
        let folder = std::env::temp_dir().join(format!("plus-one-link-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        folder
    }

    /// A daemon in a folder of its own, with nothing paired.
    fn daemon(name: &str) -> Arc<Daemon> {
        let folder = folder(name);
        let identity = identity();
        let node = Node::new("pc", &identity, Arc::new(|_: &str| false)).unwrap();
        Arc::new(Daemon::new(node, folder.clone(), identity.fingerprint(), folder.join("link.json")))
    }

    /// A daemon in a folder of its own with a tablet paired, and the
    /// tablet.
    fn paired_daemon(name: &str) -> (Arc<Daemon>, Node) {
        let folder = folder(name);
        let (pc, tablet) = (identity(), identity());
        let (pc_fingerprint, tablet_fingerprint) = (pc.fingerprint(), tablet.fingerprint());
        std::fs::write(folder.join("paired.json"), json!({tablet_fingerprint: "tablet"}).to_string()).unwrap();
        let config = folder.clone();
        let node = Node::new("pc", &pc, Arc::new(move |fp: &str| paired(&config).contains_key(fp))).unwrap();
        let daemon = Arc::new(Daemon::new(node, folder.clone(), pc_fingerprint.clone(), folder.join("link.json")));
        let events = daemon.clone();
        daemon.node.on_event(move |event| events.event(event));
        let tablet = Node::new("tablet", &tablet, Arc::new(move |fp: &str| fp == pc_fingerprint)).unwrap();
        (daemon, tablet)
    }

    /// The tablet's session with the daemon over a stream an app hands it,
    /// as Bluetooth's: its id.
    fn by_bluetooth(daemon: &Arc<Daemon>, tablet: &Node) -> String {
        bluetooth(daemon, tablet).0
    }

    /// As by_bluetooth(), and the tablet's end of the stream, to cut it.
    fn bluetooth(daemon: &Arc<Daemon>, tablet: &Node) -> (String, std::os::unix::net::UnixStream) {
        let (app, _served) = app(daemon);
        let (ours, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
        let cut = theirs.try_clone().unwrap();
        let accepter = tablet.clone();
        std::thread::spawn(move || accepter.accept_stream(Box::new(theirs), "bt").map(|_| ()));
        api::send_fds(app.as_raw_fd(), br#"{"op": "stream", "kind": "bt"}"#, &[ours.as_raw_fd()]);
        drop(ours);
        let reply = heard(&app).expect("no reply");
        assert_eq!(reply["ok"], true, "{reply}");
        (reply["device"].as_str().unwrap().to_owned(), cut)
    }

    /// The events an app watching hears, until one of each kind in kinds
    /// came (the last of each).
    fn events_until(watching: &OwnedFd, kinds: &[&str]) -> std::collections::HashMap<String, Value> {
        let mut seen = std::collections::HashMap::new();
        while kinds.iter().any(|kind| !seen.contains_key(*kind)) {
            let event = heard(watching).unwrap_or_else(|| panic!("not all of {kinds:?} told: {seen:?}"));
            seen.insert(event["event"].as_str().unwrap_or("").to_owned(), event);
        }
        seen
    }

    /// An app's connection to it, served on a thread of its own.
    fn app(daemon: &Arc<Daemon>) -> (OwnedFd, std::thread::JoinHandle<()>) {
        let (app, ours) = connection();
        let daemon = daemon.clone();
        (app, std::thread::spawn(move || daemon.client(ours)))
    }

    /// An app's connection: (the app's end, reads waiting 5 s at most;
    /// the daemon's).
    fn connection() -> (OwnedFd, OwnedFd) {
        let mut pair = [0; 2];
        assert_eq!(unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0, pair.as_mut_ptr()) }, 0);
        let wait = libc::timeval { tv_sec: 5, tv_usec: 0 };
        unsafe {
            libc::setsockopt(pair[0], libc::SOL_SOCKET, libc::SO_RCVTIMEO, &wait as *const libc::timeval as *const libc::c_void,
                             std::mem::size_of::<libc::timeval>() as libc::socklen_t);
        }
        unsafe { (OwnedFd::from_raw_fd(pair[0]), OwnedFd::from_raw_fd(pair[1])) }
    }

    /// The next message the app reads (None: nothing within 5 s, or its end).
    fn heard(app: &OwnedFd) -> Option<Value> {
        let mut buf = vec![0u8; REQUEST];
        let (length, _) = api::receive(app.as_raw_fd(), &mut buf).ok()??.ok()?;
        serde_json::from_slice(&buf[..length]).ok()
    }

    fn ask(app: &OwnedFd, request: Value) -> Value {
        api::send(app.as_raw_fd(), &request, None).unwrap();
        heard(app).expect("no reply")
    }

    /// Whether the app's connection ended (within 5 s).
    fn ended(app: &OwnedFd) -> bool {
        let mut byte = 0u8;
        unsafe { libc::recv(app.as_raw_fd(), &mut byte as *mut u8 as *mut libc::c_void, 1, 0) == 0 }
    }

    /// How many of this process's threads are named so.
    fn threads(name: &str) -> usize {
        std::fs::read_dir("/proc/self/task").unwrap().flatten()
            .filter(|task| std::fs::read_to_string(task.path().join("comm")).is_ok_and(|comm| comm.trim_end() == name))
            .count()
    }

    /// Until done, or panics past within.
    fn until(what: &str, within: Duration, done: impl Fn() -> bool) {
        let started = std::time::Instant::now();
        while !done() {
            assert!(started.elapsed() < within, "{what}: not in {within:?}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn reaching_one_tablet_holds_up_no_other() {
        // One lock for every tablet, held through connecting, TLS and mDNS:
        // a tablet whose address answers and says nothing held up reaching
        // any other, here for 5 s (a read's timeout in the handshake).
        let daemon = daemon("finding");
        let (a, b) = ("a".repeat(64), "b".repeat(64));
        std::fs::write(daemon.config.join("paired.json"), json!({(a.clone()): "A", (b.clone()): "B"}).to_string()).unwrap();
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();  // takes the connection, says nothing
        daemon.reached(&a, silent.local_addr().unwrap());
        let held = {
            let (daemon, a) = (daemon.clone(), a.clone());
            std::thread::spawn(move || daemon.reach(&a).is_err())
        };
        std::thread::sleep(Duration::from_millis(200));
        let started = std::time::Instant::now();
        assert!(daemon.reach(&b).is_err());  // nowhere to be found
        let took = started.elapsed();
        assert!(took < Duration::from_millis(4500), "{took:?} behind another tablet's reaching");
        assert!(held.join().unwrap());
        drop(silent);
    }

    /// Held by the tests that count the threads named so, or leave one: the count is the process's.
    static COME_BACK: Mutex<()> = Mutex::new(());

    #[test]
    fn a_tablet_away_is_reached_for_by_one_thread() {
        let _alone = COME_BACK.lock().unwrap_or_else(|e| e.into_inner());
        // Each detach of a session started a thread reaching for the
        // tablet each second: a session flapping left several at once.
        let (daemon, tablet) = paired_daemon("away");
        let (device, cut) = bluetooth(&daemon, &tablet);
        cut.shutdown(std::net::Shutdown::Both).unwrap();
        until("the path lost", Duration::from_secs(2), || daemon.node.session(&device).is_some_and(|s| s.path().is_none()));
        until("reached for", Duration::from_secs(2), || threads("link-come-back") == 1);
        let session = daemon.node.session(&device).unwrap();
        for _ in 0..2 {
            daemon.event(Event::Detached(session.clone()));  // detached again, as a flapping path is
        }
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(threads("link-come-back"), 1, "threads reaching for one tablet");
        daemon.node.close();
        tablet.close();
    }

    #[test]
    fn an_app_that_reads_nothing_holds_no_channel_offered_to_it() {
        // An app serving a feature stops reading (its connection full):
        // each channel the tablet opened for it held a thread of the
        // link's core, the channel and its whole session, for as long as
        // the app lived. Now the channel is closed after OFFER_STALL and
        // the app hung up on.
        let (daemon, tablet) = paired_daemon("deaf");
        let (app, ours) = connection();
        let filling = ours.try_clone().unwrap();
        let served = {
            let daemon = daemon.clone();
            std::thread::spawn(move || daemon.client(ours))
        };
        assert_eq!(ask(&app, json!({"op": "serve", "feature": "deaf"}))["ok"], true);
        while api::send_now(filling.as_raw_fd(), &json!({"event": "filler"})).is_ok() {}
        by_bluetooth(&daemon, &tablet);
        // The PC's side is up when the tablet's may not be yet (its hellos end after).
        until("the tablet's session", Duration::from_secs(2), || !tablet.sessions().is_empty());
        let session = tablet.sessions().pop().unwrap();
        let channel = session.open("deaf", "c", Class::Control).unwrap();
        let mut buf = [0u8; 64];
        assert_eq!(channel.recv(&mut buf, Some(Duration::from_secs(3))).unwrap(), Some(0),
                   "the channel still open, offered to an app that takes nothing");
        until("the offer's thread over", Duration::from_secs(1), || threads("link-incoming") == 0);
        served.join().unwrap();
        let mut unread = 0;
        loop {
            let got = unsafe { libc::recv(app.as_raw_fd(), buf.as_mut_ptr() as *mut libc::c_void, buf.len(), libc::MSG_DONTWAIT) };
            if got <= 0 {
                assert_eq!(got, 0, "the app not hung up on, after {unread} messages");
                break;
            }
            unread += 1;
        }
        daemon.node.close();
        tablet.close();
    }

    #[test]
    fn a_watcher_that_falls_behind_loses_events_not_its_watch() {
        let daemon = daemon("behind");
        let (app, _served) = app(&daemon);
        assert_eq!(ask(&app, json!({"op": "watch"}))["ok"], true);
        let budget = json!({"event": "budget", "device": "a".repeat(64), "kbps": 12345});
        for _ in 0..10_000 {  // far more than its connection holds
            daemon.tell(&budget);
        }
        assert_eq!(daemon.watchers.lock().unwrap().len(), 1);
        let mut buf = vec![0u8; REQUEST];
        let mut unread = 0;
        while unsafe { libc::recv(app.as_raw_fd(), buf.as_mut_ptr() as *mut libc::c_void, buf.len(), libc::MSG_DONTWAIT) } > 0 {
            unread += 1;
        }
        assert!(unread > 0 && unread < 10_000, "{unread}");
        let gone = json!({"event": "gone", "device": "a".repeat(64), "reason": "bye"});
        daemon.tell(&gone);
        assert_eq!(heard(&app), Some(gone));
    }

    #[test]
    fn a_watcher_that_cannot_be_told_sees_its_end() {
        let daemon = daemon("broken");
        let (app, served) = app(&daemon);
        assert_eq!(ask(&app, json!({"op": "watch"}))["ok"], true);
        daemon.tell(&json!({"event": "budget", "device": "a".repeat(1 << 20)}));  // more than a connection ever holds
        assert!(daemon.watchers.lock().unwrap().is_empty());
        assert!(ended(&app));
        served.join().unwrap();
    }

    #[test]
    fn a_request_with_too_many_descriptors_refused() {
        let daemon = daemon("descriptors");
        let (app, _served) = app(&daemon);
        let null = std::fs::File::open("/dev/null").unwrap();
        api::send_fds(app.as_raw_fd(), br#"{"op": "devices"}"#, &[null.as_raw_fd(); 8]);
        let reply = heard(&app).expect("no reply");
        assert_eq!(reply["ok"], false);
        assert_eq!(reply["error"], "too many descriptors");
        assert_eq!(ask(&app, json!({"op": "devices"}))["ok"], true);
    }

    #[test]
    fn each_app_serving_a_feature_leaves_it_once() {
        let daemon = daemon("serving");
        let start = std::sync::Barrier::new(2);
        for _ in 0..300 {
            let apps = [app(&daemon), app(&daemon)];
            std::thread::scope(|scope| {
                for (app, _) in &apps {
                    let start = &start;
                    scope.spawn(move || {
                        start.wait();
                        assert_eq!(ask(app, json!({"op": "serve", "feature": "x"}))["ok"], true);
                    });
                }
            });
            // Each app's leaving, the feature served as the last one asked
            // before it: the last one takes it away, the other not.
            let last = daemon.serving.lock().unwrap()["x"];
            let mut taken = 0;
            for (app, served) in apps {
                daemon.serving.lock().unwrap().insert("x".into(), last);
                drop(app);
                served.join().unwrap();
                taken += usize::from(!daemon.serving.lock().unwrap().contains_key("x"));
            }
            assert_eq!(taken, 1);
            daemon.serving.lock().unwrap().clear();
        }
    }

    #[test]
    fn a_version_that_is_no_u32_refused() {
        let daemon = daemon("version");
        let (app, _served) = app(&daemon);
        for version in [json!(1u64 << 32), json!(-1), json!("2"), json!(1.5)] {
            let reply = ask(&app, json!({"op": "serve", "feature": "x", "version": version}));
            assert_eq!(reply["ok"], false, "{version}");
        }
        assert!(daemon.serving.lock().unwrap().is_empty());
        assert_eq!(ask(&app, json!({"op": "serve", "feature": "x", "version": 3}))["ok"], true);
    }

    #[test]
    fn usb_use_only_true_or_false() {
        let daemon = daemon("usb");
        let (app, _served) = app(&daemon);
        for given in [json!("false"), json!(0), json!(null)] {
            assert_eq!(ask(&app, json!({"op": "usb", "use": given}))["ok"], false, "{given}");
            assert!(!daemon.usb.asked.load(Ordering::Relaxed), "{given}");
        }
        assert_eq!(ask(&app, json!({"op": "usb", "use": true}))["ok"], true);
        assert!(daemon.usb.asked.load(Ordering::Relaxed));
        assert_eq!(ask(&app, json!({"op": "usb", "use": false}))["ok"], true);
        assert!(!daemon.usb.asked.load(Ordering::Relaxed));
        assert_eq!(ask(&app, json!({"op": "usb"}))["ok"], true);
        assert!(daemon.usb.asked.load(Ordering::Relaxed));
    }

    #[test]
    fn every_tablet_reached_at_once_remembered() {
        let daemon = daemon("state");
        std::thread::scope(|scope| {
            for thread in 0..8 {
                let daemon = &daemon;
                scope.spawn(move || {
                    for i in 0..25 {
                        daemon.reached(&format!("tablet-{thread}-{i}"), format!("10.0.{thread}.{i}:47101").parse().unwrap());
                    }
                });
            }
        });
        daemon.remember_usb("R52X");
        let state = daemon.remembered();
        assert_eq!(state.len(), 8 * 25 + 1);
        assert_eq!(state["tablet-7-24"], json!(["10.0.7.24:47101"]));
        assert_eq!(state["usb"], json!(["R52X"]));
        let folder = daemon.state.parent().unwrap();
        assert_eq!(std::fs::read_dir(folder).unwrap().count(), 1, "the temporary files left");
    }

    /// An address of this PC's own network (any, if it cannot tell), and another of the same.
    fn here_and_there() -> (std::net::IpAddr, std::net::IpAddr) {
        let here = plusone_link::sys::networks().into_iter().map(|(address, _)| address)
            .find(|a| matches!(a, std::net::IpAddr::V4(v4) if !v4.is_link_local()))
            .unwrap_or("192.168.7.7".parse().unwrap());
        let std::net::IpAddr::V4(v4) = here else { unreachable!() };
        let [a, b, c, d] = v4.octets();
        (here, std::net::IpAddr::V4(std::net::Ipv4Addr::new(a, b, c, if d == 99 { 98 } else { 99 })))
    }

    #[test]
    fn a_tablet_on_a_cable_tells_its_wifi_and_the_pc_keeps_only_what_answers() {
        // Said over a stream that is no IP path (a cable's, Bluetooth's), each
        // address is tried: kept if the tablet answers there, not if nothing
        // does (another place's network, clients that cannot reach each other).
        let (daemon, tablet) = paired_daemon("net");
        let port = tablet.listen("127.0.0.1:0".parse().unwrap()).unwrap().port();
        let (here, there) = here_and_there();
        tablet.set_addresses(vec![here, there]);
        let device = by_bluetooth(&daemon, &tablet);
        let session = daemon.node.session(&device).unwrap();
        until("told", Duration::from_secs(2), || session.addresses().len() == 2);
        // The tries the event started find nothing at these (the tablet listens on loopback): none kept.
        until("tried", Duration::from_secs(5), || threads("link-verify") == 0);
        assert!(addresses::read(daemon.remembered().get(&device)).is_empty());
        // One answers.
        let (one, two) = (std::net::SocketAddr::new(here, port), std::net::SocketAddr::new(there, port));
        daemon.verified(&session, |address| address == one);
        assert_eq!(addresses::read(daemon.remembered().get(&device)), vec![one]);
        // Known ones are not asked again; the other still is, and now answers.
        let asked = Mutex::new(Vec::new());
        daemon.verified(&session, |address| { asked.lock().unwrap().push(address); true });
        assert_eq!(*asked.lock().unwrap(), vec![two]);
        let known = addresses::read(daemon.remembered().get(&device));
        // (Of one network, the newer replaces the older; with no networks up to tell, both stay.)
        assert_eq!(known, if plusone_link::sys::networks().is_empty() { vec![two, one] } else { vec![two] });
        daemon.node.close();
        tablet.close();
    }

    #[test]
    fn the_tablets_holding_pairing_open_are_asked_for_one_scan_at_a_time() {
        let daemon = daemon("pairing-scan");
        let (app, _served) = app(&daemon);
        // No BlueZ here (the build's container) or none in range: none, and no error.
        let told = ask(&app, json!({"op": "pairing_scan", "wait": 1}));
        assert_eq!((&told["ok"], told["tablets"].as_array().map(Vec::len)), (&json!(true), Some(0)), "{told}");
        // One scanning already: the other is told so at once.
        daemon.pairing_scanning.store(true, Ordering::SeqCst);
        let busy = ask(&app, json!({"op": "pairing_scan"}));
        assert_eq!((&busy["busy"], &busy["ok"]), (&json!(true), &json!(true)), "{busy}");
        // A wait that is no number, or far too long, is a short one.
        daemon.pairing_scanning.store(false, Ordering::SeqCst);
        let started = std::time::Instant::now();
        assert_eq!(ask(&app, json!({"op": "pairing_scan", "wait": "x"}))["ok"], true);
        assert!(started.elapsed() < Duration::from_secs(9));
    }

    #[test]
    fn a_tablet_is_looked_for_over_bluetooth_le_once_in_a_while() {
        let daemon = daemon("ble");
        let now = std::time::Instant::now();
        assert!(daemon.ble_due("a", now));
        assert!(!daemon.ble_due("a", now + Duration::from_secs(1)), "each second");
        assert!(daemon.ble_due("b", now + Duration::from_secs(1)), "another tablet");
        assert!(!daemon.ble_due("a", now + BLE_EVERY - Duration::from_millis(1)));
        assert!(daemon.ble_due("a", now + BLE_EVERY));
    }

    #[test]
    fn an_address_answers_if_the_tablet_is_there_by_its_certificate() {
        let (daemon, tablet) = paired_daemon("answers");
        let address = tablet.listen("127.0.0.1:0".parse().unwrap()).unwrap();
        let device = by_bluetooth(&daemon, &tablet);
        assert!(daemon.answers(&device, address));
        assert!(!daemon.answers(&"a".repeat(64), address), "a tablet that is not the one told");
        let nowhere = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();  // closed again
        assert!(!daemon.answers(&device, nowhere));
        daemon.node.close();
        tablet.close();
    }

    #[test]
    fn a_tablets_paths_are_told_and_listed() {
        let (daemon, tablet) = paired_daemon("paths");
        let (watching, _watched) = app(&daemon);
        assert_eq!(ask(&watching, json!({"op": "watch"}))["ok"], true);
        let device = by_bluetooth(&daemon, &tablet);
        let told = events_until(&watching, &["up", "path"]);
        let path = &told["path"];
        assert_eq!((&path["device"], &path["id"], &path["kind"], &path["transport"], &path["state"]),
                   (&json!(device), &json!(1), &json!("bt"), &json!("stream"), &json!("active")), "{path}");
        let (app, _served) = app(&daemon);
        let devices = ask(&app, json!({"op": "devices"}));
        let listed = &devices["devices"][0]["paths"];
        assert_eq!(listed.as_array().map(Vec::len), Some(1), "{devices}");
        assert_eq!((&listed[0]["id"], &listed[0]["kind"], &listed[0]["state"]), (&json!(1), &json!("bt"), &json!("active")));
        assert!(listed[0]["silent_ms"].is_u64() && listed[0]["budget_from"].is_string(), "{listed}");
        daemon.node.close();
        tablet.close();
    }

    #[test]
    fn a_bluetooth_path_has_a_budget() {
        // What its stream drains, its prior (0.9 Mbit/s) until measured,
        // not null as on a path with no controller of its own: the
        // speakers go in Opus on it, not PCM's 1.7 Mbit/s.
        let (daemon, tablet) = paired_daemon("budget");
        let (watching, _watched) = app(&daemon);
        assert_eq!(ask(&watching, json!({"op": "watch"}))["ok"], true);
        by_bluetooth(&daemon, &tablet);
        let told = events_until(&watching, &["up", "budget"]);
        assert_eq!(told["budget"]["kbps"], 900, "{}", told["budget"]);
        let (app, _served) = app(&daemon);
        let device = &ask(&app, json!({"op": "devices"}))["devices"][0];
        assert_eq!(device["rate_kbps"], 900, "{device}");
        let path = &device["paths"][0];
        assert_eq!((&path["budget_bps"], &path["budget_from"]), (&json!(900_000), &json!("prior")), "{path}");
        daemon.node.close();
        tablet.close();
    }

    #[test]
    fn a_cable_path_has_a_budget() {
        // Its prior until what its stream drains is measured, told with up
        // as Bluetooth's: a fifth of its USB speed (96 Mbit/s at USB 2's
        // high speed), or the session's own for a cable (80 Mbit/s) with
        // its speed not known. The desktop follows it, at its most. (null:
        // the desktop followed its own reports, a third off at each frame
        // lost, 3-11 Mbit/s on a cable that carries tens of MB/s.)
        let (daemon, tablet) = paired_daemon("cable-budget");
        let (watching, _watched) = app(&daemon);
        assert_eq!(ask(&watching, json!({"op": "watch"}))["ok"], true);
        for (speed, kbps) in [(Some(480.0), 96_000), (None, 80_000)] {
            let (ours, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
            let accepter = tablet.clone();
            std::thread::spawn(move || accepter.accept_stream(Box::new(theirs), "usb").map(|_| ()));
            let id = daemon.by_cable(ours, &usb::accessory_at(speed)).unwrap();
            let told = events_until(&watching, &["up", "budget"]);
            assert_eq!((&told["up"]["path"], &told["budget"]["kbps"]), (&json!("usb"), &json!(kbps)), "{speed:?}: {told:?}");
            let (app, _served) = app(&daemon);
            let device = &ask(&app, json!({"op": "devices"}))["devices"][0];
            assert_eq!(device["rate_kbps"], kbps, "{speed:?}: {device}");
            let path = &device["paths"][0];
            assert_eq!((&path["budget_bps"], &path["budget_from"]), (&json!(kbps * 1000), &json!("prior")), "{path}");
            assert_eq!(ask(&app, json!({"op": "close", "device": id}))["ok"], true);
            events_until(&watching, &["gone"]);
        }
        daemon.node.close();
        tablet.close();
    }

    #[test]
    fn only_a_session_in_use_that_ended_for_want_of_a_path_is_reached_for_again() {
        let no_path = format!("{} 60 s", plusone_link::session::NO_PATH);
        assert!(wants_recovery(true, &no_path));
        assert!(!wants_recovery(false, &no_path), "idle: nothing wakes the tablet's Wi-Fi");
        for reason in ["closed here", "closed by the other side", "over as it began"] {
            assert!(!wants_recovery(true, reason), "{reason}: on purpose");
        }
    }

    #[test]
    fn a_tablet_whose_session_ended_in_use_is_reached_for_again_where_it_is() {
        // The PC and the tablet moved, the tablet woke minutes after the PC:
        // the session ended after RESUME_WAIT_IN_USE and no thread of the daemon
        // reached for the tablet any more, till an app asked (and the app was gone
        // too: all restarted by hand).
        let (daemon, tablet) = paired_daemon("recover");
        let device = daemon.node.session("x").map_or_else(
            || paired(&daemon.config).keys().next().unwrap().clone(), |s| s.peer.clone());
        let address = tablet.listen("127.0.0.1:0".parse().unwrap()).unwrap();
        daemon.reached(&device, address);
        daemon.recover(device.clone());
        daemon.recover(device.clone());  // once
        assert_eq!(daemon.recovering.lock().unwrap().len(), 1);
        until("reached again", Duration::from_secs(10), || daemon.node.session(&device).is_some_and(|s| s.path().is_some()));
        until("the recovery over", Duration::from_secs(2), || daemon.recovering.lock().unwrap().is_empty());
        daemon.node.close();
        tablet.close();
    }

    #[test]
    fn a_session_in_use_losing_its_path_for_good_starts_the_recovery_and_one_closed_does_not() {
        let _alone = COME_BACK.lock().unwrap_or_else(|e| e.into_inner());
        let (daemon, tablet) = paired_daemon("in-use");
        tablet.serve("sink", 1, |_| {});
        let (device, cut) = bluetooth(&daemon, &tablet);
        std::thread::sleep(Duration::from_millis(400));  // the session's own events (up, path) told first
        let session = daemon.node.session(&device).unwrap();
        let _channel = session.open("sink", "c", Class::Control).unwrap();
        daemon.event(Event::Detached(session.clone()));
        assert!(daemon.in_use.lock().unwrap().contains(&device));
        daemon.event(Event::Moved(session.clone()));
        assert!(daemon.in_use.lock().unwrap().is_empty(), "a path again");
        daemon.event(Event::Detached(session.clone()));
        daemon.event(Event::Gone(device.clone(), "closed here".into()));
        assert!(daemon.recovering.lock().unwrap().is_empty(), "closed on purpose");
        daemon.event(Event::Detached(session.clone()));
        daemon.event(Event::Gone(device.clone(), format!("{} 60 s", plusone_link::session::NO_PATH)));
        assert!(daemon.recovering.lock().unwrap().contains(&device), "no recovery");
        drop(cut);
        daemon.node.close();  // the recovery ends at its next look
        tablet.close();
        until("the recovery over", Duration::from_secs(15), || daemon.recovering.lock().unwrap().is_empty());
    }

    #[test]
    fn rediscovering_closes_the_sessions_with_no_path_and_forgets_nothing_it_cannot_tell() {
        let _alone = COME_BACK.lock().unwrap_or_else(|e| e.into_inner());
        let (daemon, tablet) = paired_daemon("rediscover");
        let (device, cut) = bluetooth(&daemon, &tablet);
        let (app, _served) = app(&daemon);
        // A path alive is kept (the kick tries it: the tablet answers).
        let reply = ask(&app, json!({"op": "rediscover"}));
        assert_eq!((reply["ok"].clone(), reply["dropped"].clone()), (json!(true), json!(0)), "{reply}");
        assert!(daemon.node.session(&device).is_some_and(|s| !s.is_closed()));
        cut.shutdown(std::net::Shutdown::Both).unwrap();
        until("the path lost", Duration::from_secs(2), || daemon.node.session(&device).is_some_and(|s| s.path().is_none()));
        // Tells nothing of an address it cannot say is of another network (none up here).
        daemon.reached(&device, "10.151.253.132:47101".parse().unwrap());
        let started = std::time::Instant::now();
        let reply = ask(&app, json!({"op": "rediscover"}));
        assert!(started.elapsed() < Duration::from_secs(2), "answered after {:?}", started.elapsed());
        assert_eq!(reply["dropped"], 1, "{reply}");
        assert!(daemon.node.session(&device).is_none_or(|s| s.is_closed()), "a session with no path kept");
        assert!(daemon.remembered().get(&device).is_some(), "an address forgotten with no network to tell");
        daemon.node.close();
        tablet.close();
    }

    #[test]
    fn a_kick_resets_the_ble_rate_limit_and_so_does_a_sleep() {
        let daemon = daemon("kick-ble");
        let now = std::time::Instant::now();
        assert!(daemon.ble_due("a", now) && !daemon.ble_due("a", now));
        daemon.kicked();
        assert!(daemon.ble_due("a", now), "a kick leaves the rate limit");
        assert!(!daemon.ble_due("a", now));
        daemon.resume_ble.pretend(Duration::from_secs(3 * 24 * 3600));
        assert!(daemon.ble_due("a", now), "the machine slept: the last look is of another place");
        daemon.resume.pretend(Duration::from_secs(10));
        daemon.check_resume();
        assert!(daemon.resume.slept().is_none(), "told once");
        daemon.node.close();
    }

    #[test]
    fn opening_waits_for_a_tablet_that_is_not_found_yet_instead_of_failing_for_good() {
        // Only an address of a network left is known (here: nothing listens
        // there yet) and mDNS hears nothing: the tablet comes up a moment later.
        let (daemon, tablet) = paired_daemon("within");
        let device = paired(&daemon.config).keys().next().unwrap().clone();
        let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = free.local_addr().unwrap();
        drop(free);
        daemon.reached(&device, address);
        let asking = {
            let daemon = daemon.clone();
            let device = device.clone();
            std::thread::spawn(move || daemon.session_within(&device, Duration::from_secs(12)).map(|s| s.peer.clone()))
        };
        std::thread::sleep(Duration::from_millis(1500));
        tablet.listen(address).unwrap();
        assert_eq!(asking.join().unwrap(), Ok(device.clone()));
        // And not for ever, nor for what is not paired.
        daemon.node.close();
        let started = std::time::Instant::now();
        assert!(daemon.session_within(&"c".repeat(64), Duration::from_secs(30)).is_err());
        assert!(started.elapsed() < Duration::from_secs(2), "a device not paired waited for");
        tablet.close();
    }

    #[test]
    fn a_listener_that_died_is_made_again_at_its_address() {
        let (daemon, tablet) = paired_daemon("relisten");
        let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = free.local_addr().unwrap();
        drop(free);
        *daemon.listening.lock().unwrap() = Some(address);
        daemon.event(Event::ListenerDown("tcp"));
        until("listening again", Duration::from_secs(5), || std::net::TcpStream::connect(address).is_ok());
        let session = tablet.connect(address, Duration::from_secs(2)).unwrap();
        assert!(!session.peer.is_empty());
        daemon.node.close();
        tablet.close();
    }

    #[test]
    fn the_watchdog_hears_a_daemon_that_answers_and_not_a_stuck_one() {
        let (daemon, tablet) = paired_daemon("well");
        let folder = folder("well-socket");
        let path = folder.join("link");
        let listener = api::listen(&path).unwrap();
        let serving = daemon.clone();
        std::thread::spawn(move || {
            while let Ok(Some(client)) = api::accept(&listener) {
                let daemon = serving.clone();
                std::thread::spawn(move || daemon.client(client));
            }
        });
        assert_eq!(well(&daemon, &path), Ok(()));
        *daemon.reaped.lock().unwrap() = std::time::Instant::now() - REAP_STUCK - Duration::from_secs(5);
        assert!(well(&daemon, &path).is_err_and(|e| e.contains("idle thread")), "an idle thread stuck taken for well");
        daemon.node.close();
        tablet.close();
    }
}
