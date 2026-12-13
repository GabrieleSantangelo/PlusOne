//! This side of the link: who we are, what we serve, our sessions (one per
//! paired device). It listens, connects, and tells who comes and goes and
//! which way. A connection from a device we have a session with becomes
//! that session's path (both hellos name it), not a new session.

use crate::identity::{Identity, Paired};
use crate::session::{self, Incoming, PathInfo, Session};
use crate::stream::Stream;
use crate::log;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::net::{SocketAddr, TcpListener, TcpStream};
#[cfg(test)]
use crate::sys::AsRawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// A feature's code for the channels the other side opens for it.
pub type Handler = Arc<dyn Fn(Incoming) + Send + Sync>;

/// The other side says it takes QUIC (its hello): a QUIC path to it is
/// tried this long, beside the TCP one the session has already.
const QUIC_TRY: Duration = Duration::from_secs(3);
/// A QUIC path that did not come is tried again after each of these (the
/// other side may have been starting: an app just installed or restarted
/// listens a few seconds after its TCP, and a network that was not ready),
/// then TCP stays until the next session.
const QUIC_AGAIN: [Duration; 4] =
    [Duration::from_secs(4), Duration::from_secs(10), Duration::from_secs(30), Duration::from_secs(60)];

pub enum Event {
    /// A session with a paired device, up.
    Up(Arc<Session>),
    /// Its path lost, and no other left to take its place: it waits
    /// session::RESUME_WAIT for another (the dialer's to make).
    Detached(Arc<Session>),
    /// On another path now (session.path(): the carrier, with a peer that
    /// keeps several).
    Moved(Arc<Session>),
    /// Its path's budget moved (architecture §3.11; bytes a second): what
    /// realtime and bulk may use now, as a QUIC path's controller allows,
    /// or a Bluetooth path's stream drains (told as it begins too).
    Budget(Arc<Session>, u64),
    /// One of its paths changed state (session::PathState): taken (active,
    /// with Up or Moved; standby, a reserve), suspect, active or standby
    /// again, failed (before Detached, unless another takes over), closed
    /// (let go of on purpose).
    Path(Arc<Session>, PathInfo),
    /// A device's session over: (its fingerprint, why).
    Gone(String, String),
    /// The device said where it can be reached, or that it moved to other
    /// networks (session.addresses()).
    Net(Arc<Session>),
    /// A listener of ours died (not closed by us): "tcp" (its thread, on
    /// an error no retry mends) or "quic" (its endpoint's driver). The
    /// device that owns the node listens again (listen(), listen_quic()).
    ListenerDown(&'static str),
}

pub(crate) struct NodeInner {
    name: String,
    identity_fingerprint: String,  // ours (a relay's rendezvous is made of the two)
    client: Arc<rustls::ClientConfig>,
    server: Arc<rustls::ServerConfig>,
    paired: Paired,
    served: Mutex<HashMap<String, (u32, Handler)>>,
    sessions: Mutex<HashMap<String, Arc<Session>>>,
    events: Mutex<Option<Arc<dyn Fn(Event) + Send + Sync>>>,
    listeners: Mutex<Vec<(u64, TcpListener)>>,
    next_listener: std::sync::atomic::AtomicU64,
    /// The port the first listener took (0: none), where the other side
    /// dials us at the addresses we tell it (set_addresses).
    port: std::sync::atomic::AtomicU16,
    /// The addresses of the networks we are on now, told to every session.
    addresses: Mutex<Vec<std::net::IpAddr>>,
    /// Who may start a handshake, by TCP or QUIC (gate.rs).
    gate: Arc<crate::gate::Gate>,
    /// QUIC's endpoint: the listening one, or one to dial from.
    quic: Mutex<Option<crate::quic::Endpoint>>,
    /// Where we take QUIC (0: we do not), said in our hello.
    quic_port: std::sync::atomic::AtomicU16,
    /// Whether the QUIC endpoint listens (listen_quic()), not only dials.
    quic_listening: AtomicBool,
    /// Our TCP paths to a device that takes QUIC move to it (upgrade_to_quic).
    quic_upgrade: AtomicBool,
    /// Video's groups and the session's messages on QUIC streams of their
    /// own (said in our hello: lib.rs video_streams; off: as a device from
    /// before them).
    streams: AtomicBool,
    closed: AtomicBool,
}

impl NodeInner {
    pub(crate) fn handler(&self, feature: &str) -> Option<Handler> {
        self.served.lock().unwrap().get(feature).map(|(_, handler)| handler.clone())
    }

    fn features(&self) -> Value {
        let features: Map<String, Value> =
            self.served.lock().unwrap().iter().map(|(name, (version, _))| (name.clone(), json!(version))).collect();
        Value::Object(features)
    }

    fn hello(&self) -> Value {
        // flow: control channels flow-controlled (session.rs, WINDOW);
        // paths: several paths kept at once, the carrier and its reserves
        // (session.rs, MAX_PATHS; with both hellos saying it);
        // quic: the UDP port we take QUIC on, if we do (quic.rs);
        // groups: a Video channel's groups on QUIC streams, control: copies
        // of the session's messages on one of their own (groups.rs), each
        // way if both hellos say so.
        let mut hello = json!({"t": "hello", "name": self.name, "features": self.features(), "flow": 1, "paths": 1});
        let port = self.quic_port.load(Ordering::SeqCst);
        if port != 0 {
            hello["quic"] = json!(port);
        }
        if self.streams.load(Ordering::SeqCst) {
            hello["groups"] = json!(1);
            hello["control"] = json!(1);
        }
        hello
    }

    /// The session we have with peer, its id (a new path goes on with it),
    /// and whether it has no path now.
    fn ours(&self, peer: &str) -> Option<(String, bool)> {
        self.sessions.lock().unwrap().get(peer).filter(|s| !s.is_closed()).map(|s| (s.id.clone(), s.path().is_none()))
    }

    fn features_changed(&self) {
        let features = self.features();
        for session in self.sessions.lock().unwrap().values() {
            session.our_features(features.clone());
        }
    }

    fn event(&self, event: Event) {
        let listener = self.events.lock().unwrap().clone();
        if let Some(listener) = listener {
            listener(event);
        }
    }

    /// A session's end, from the session itself.
    pub(crate) fn gone(&self, session: &Session, reason: &str) {
        let mut sessions = self.sessions.lock().unwrap();
        if sessions.get(&session.peer).is_some_and(|s| std::ptr::eq(Arc::as_ptr(s), session)) {
            sessions.remove(&session.peer);
            drop(sessions);
            self.event(Event::Gone(session.peer.clone(), reason.to_owned()));
        }
    }

    pub(crate) fn detached(&self, session: &Arc<Session>) {
        self.event(Event::Detached(session.clone()));
    }

    pub(crate) fn moved(&self, session: &Arc<Session>) {
        self.event(Event::Moved(session.clone()));
    }

    pub(crate) fn network(&self, session: &Arc<Session>) {
        self.event(Event::Net(session.clone()));
    }

    /// Our addresses told to a session (none until a listener and addresses are set).
    fn tell_addresses(&self, session: &Session) {
        let port = self.port.load(Ordering::SeqCst);
        let addresses = self.addresses.lock().unwrap().clone();
        if port != 0 && !addresses.is_empty() {
            session.our_addresses(port, &addresses);
        }
    }

    pub(crate) fn budget(&self, session: &Arc<Session>, rate: u64) {
        self.event(Event::Budget(session.clone(), rate));
    }

    pub(crate) fn path(&self, session: &Arc<Session>, path: PathInfo) {
        self.event(Event::Path(session.clone(), path));
    }

    fn accept(self: &Arc<Self>, stream: Box<dyn Stream>, kind: &str) -> std::io::Result<Arc<Session>> {
        let conn = rustls::ServerConnection::new(self.server.clone()).map_err(|e| std::io::Error::other(e.to_string()))?;
        let established = session::establish(conn.into(), stream, false, self.hello(), kind, &|peer| self.ours(peer))?;
        self.add(established)
    }

    /// As accept(), on a QUIC connection's stream (its datagrams the path's).
    fn accept_quic(self: &Arc<Self>, stream: crate::sys::LocalStream, quic: crate::quic::Quic) -> std::io::Result<Arc<Session>> {
        let conn = rustls::ServerConnection::new(self.server.clone()).map_err(|e| std::io::Error::other(e.to_string()))?;
        let stream = addressed(stream, &quic);
        let mut established = match session::establish(conn.into(), stream, false, self.hello(), "lan", &|peer| self.ours(peer)) {
            Ok(established) => established,
            Err(e) => {
                quic.close();
                return Err(e);
            }
        };
        established.set_quic(quic);
        self.add(established)
    }

    /// The QUIC endpoint's driver is gone (quinn's I/O error ended it): the
    /// one kept is dropped, so the next dial makes another, and if it was
    /// the listening one, its owner is told.
    fn quic_down(&self, endpoint: &crate::quic::Endpoint) {
        if self.closed.load(Ordering::SeqCst) {
            return;
        }
        let was_listening = {
            let mut quic = self.quic.lock().unwrap();
            if !quic.as_ref().is_some_and(|kept| kept.same(endpoint)) {
                return;  // another has taken its place already (listened again)
            }
            *quic = None;
            self.quic_listening.swap(false, Ordering::SeqCst)
        };
        log!("the QUIC endpoint is down");
        if was_listening {
            self.event(Event::ListenerDown("quic"));
        }
    }

    fn connect_quic(self: &Arc<Self>, address: SocketAddr, timeout: Duration, kind: &str) -> Result<Arc<Session>, String> {
        let endpoint = self.quic_endpoint().map_err(|e| e.to_string())?;
        let dialed = match crate::quic::dial(&endpoint, &self.client, address, timeout) {
            // Its driver died under it (it kept the endpoint for ever, dead):
            // another, once.
            Err(e) if e == crate::quic::ENDPOINT_STOPPING => {
                self.quic_down(&endpoint);
                let endpoint = self.quic_endpoint().map_err(|e| e.to_string())?;
                crate::quic::dial(&endpoint, &self.client, address, timeout)
            }
            other => other,
        };
        let (stream, quic) = dialed?;
        let name = rustls::pki_types::ServerName::try_from("plus-one.invalid").unwrap();
        let conn = rustls::ClientConnection::new(self.client.clone(), name).map_err(|e| e.to_string())?;
        let mut established = match session::establish(conn.into(), addressed(stream, &quic), true, self.hello(), kind,
                                                       &|peer| self.ours(peer)) {
            Ok(established) => established,
            Err(e) => {
                quic.close();
                return Err(e.to_string());
            }
        };
        established.set_quic(quic);
        self.add(established).map_err(|e| e.to_string())
    }

    /// The endpoint QUIC dials from: the listening one, else one of its own.
    fn quic_endpoint(&self) -> std::io::Result<crate::quic::Endpoint> {
        let mut quic = self.quic.lock().unwrap();
        if let Some(endpoint) = quic.as_ref() {
            return Ok(endpoint.clone());
        }
        let endpoint = crate::quic::endpoint(([0, 0, 0, 0], 0).into(), None)?;
        *quic = Some(endpoint.clone());
        Ok(endpoint)
    }

    /// A connection made a session: a path for the one we have with the
    /// device (both hellos named it), or a new session, and the one
    /// before, if any, ends (the device forgot it: restarted, say).
    fn add(self: &Arc<Self>, established: session::Established) -> std::io::Result<Arc<Session>> {
        // A TCP path we made to a device that takes QUIC: a QUIC path to
        // it after, which takes over (QUIC over TCP, the same kind); only
        // from a path taken, not from one dropped for a better.
        let upgrade = established.quic_offer().filter(|_| self.quic_upgrade.load(Ordering::SeqCst))
            .map(|address| (address, established.kind().to_owned()));
        if let Some(id) = established.resumes.clone() {
            let existing = self.sessions.lock().unwrap().get(&established.peer).cloned();
            if let Some(existing) = existing.filter(|s| s.id == id) {
                let kind = established.kind().to_owned();
                if existing.adopt(established) {
                    self.upgrade(&existing, upgrade);
                } else {
                    log!("{}: a {kind} path not taken (a better one is up)", existing.name);
                }
                return Ok(existing);
            }
        }
        let session = Session::start(self, established)?;
        let (before, over) = {
            let mut sessions = self.sessions.lock().unwrap();
            // Made while the node closed (close() saw none of it): not kept.
            if self.closed.load(Ordering::SeqCst) {
                drop(sessions);
                session.close();
                return Err(std::io::Error::other("the node is closed"));
            }
            // Over already (the other side's bye right behind its hello):
            // its end found it nowhere to be taken out of. Not kept, and
            // the one before ends all the same (the device has no other).
            if session.is_closed() {
                (sessions.remove(&session.peer), true)
            } else {
                (sessions.insert(session.peer.clone(), session.clone()), false)
            }
        };
        if over {
            if let Some(before) = before {
                before.close();  // its end finds it nowhere either: Gone told here
            }
            self.event(Event::Gone(session.peer.clone(), "over as it began".into()));
            return Err(std::io::Error::other("the session was over as it began"));
        }
        // Served since the hello went (the session was not among them yet).
        session.our_features(self.features());
        self.tell_addresses(&session);
        if let Some(before) = before {
            before.close();
        }
        log!("{}: a session ({})", if session.name.is_empty() { &session.peer[..8] } else { &session.name },
             session.peer.get(..16).unwrap_or(""));
        self.event(Event::Up(session.clone()));
        self.upgrade(&session, upgrade);
        Ok(session)
    }

    /// The QUIC path add() asks for, on a thread: unless the session is on
    /// QUIC already by then (one dial, one QUIC path), or over.
    fn upgrade(self: &Arc<Self>, session: &Arc<Session>, upgrade: Option<(SocketAddr, String)>) {
        let Some((address, kind)) = upgrade else { return };
        let (node, session) = (self.clone(), session.clone());
        let _ = std::thread::Builder::new().name("link-quic-upgrade".into()).spawn(move || {
            if !session.begin_upgrade() {
                return;
            }
            let mut tried = 0;
            loop {
                if session.is_closed() || session.by_quic() || node.closed.load(Ordering::SeqCst) {
                    break;
                }
                match node.connect_quic(address, QUIC_TRY, &kind) {
                    Ok(_) => break,
                    Err(e) => match QUIC_AGAIN.get(tried) {
                        Some(wait) => {
                            log!("{address}: no QUIC path ({e}): again in {} s", wait.as_secs());
                            std::thread::sleep(*wait);
                            tried += 1;
                        }
                        None => {
                            log!("{address}: no QUIC path ({e}): TCP stays");
                            break;
                        }
                    },
                }
            }
            session.end_upgrade();
        });
    }
}

/// An accept() error that no retry mends: its socket is gone.
fn listener_gone(error: &std::io::Error) -> bool {
    crate::sys::listener_gone(error)
}

/// A TCP listener's thread ending: told, unless the node is closed.
struct TcpDown {
    node: Arc<NodeInner>,
    id: u64,
}

impl Drop for TcpDown {
    fn drop(&mut self) {
        if self.node.closed.load(Ordering::SeqCst) {
            return;
        }
        // Its dead socket let go of: the same address can be bound again.
        self.node.listeners.lock().unwrap_or_else(|e| e.into_inner()).retain(|(id, _)| *id != self.id);
        log!("the TCP listener is down");
        self.node.event(Event::ListenerDown("tcp"));
    }
}

#[derive(Clone)]
pub struct Node(Arc<NodeInner>);

impl Node {
    /// name: ours, as the other side shows it.
    pub fn new(name: &str, identity: &Identity, paired: Paired) -> Result<Node, String> {
        // Its QUIC paths' controller (PLUSONE_LINK_CC), read and said now.
        crate::cc::selected();
        Ok(Node(Arc::new(NodeInner {
            name: name.to_owned(),
            identity_fingerprint: identity.fingerprint(),
            client: identity.client_config(paired.clone())?,
            server: identity.server_config(paired.clone())?,
            paired,
            served: Mutex::default(),
            sessions: Mutex::default(),
            events: Mutex::default(),
            listeners: Mutex::default(),
            next_listener: std::sync::atomic::AtomicU64::new(0),
            port: std::sync::atomic::AtomicU16::new(0),
            addresses: Mutex::default(),
            gate: crate::gate::Gate::new(),
            quic: Mutex::default(),
            quic_port: std::sync::atomic::AtomicU16::new(0),
            quic_listening: AtomicBool::new(false),
            quic_upgrade: AtomicBool::new(false),
            streams: AtomicBool::new(crate::video_streams()),
            closed: AtomicBool::new(false),
        })))
    }

    /// A feature of ours, its version (the hellos say it, and the sessions
    /// up are told): the other side's channels for it go to handler, each
    /// on a thread of its own.
    pub fn serve(&self, feature: &str, version: u32, handler: impl Fn(Incoming) + Send + Sync + 'static) {
        self.0.served.lock().unwrap().insert(feature.to_owned(), (version, Arc::new(handler)));
        self.0.features_changed();
    }

    /// A feature no longer served: its channels from then on refused.
    pub fn unserve(&self, feature: &str) {
        if self.0.served.lock().unwrap().remove(feature).is_some() {
            self.0.features_changed();
        }
    }

    /// The addresses of the networks we are on (the app's Wi-Fi and
    /// Ethernet, not the mobile network), where the devices we are paired
    /// with may dial us on the port we listen on: told to every session up
    /// and to each that comes, over whatever path it is on. A device that
    /// is reached by a cable then has the Wi-Fi's address for when the
    /// cable is out, where mDNS does not go. Told again as they change.
    pub fn set_addresses(&self, addresses: Vec<std::net::IpAddr>) {
        {
            let mut ours = self.0.addresses.lock().unwrap();
            if *ours == addresses {
                return;
            }
            *ours = addresses;
        }  // not held while the sessions are: no lock taken in the other order anywhere, and none should be
        let sessions: Vec<_> = self.0.sessions.lock().unwrap().values().cloned().collect();
        for session in sessions {
            self.0.tell_addresses(&session);
        }
    }

    pub fn on_event(&self, listener: impl Fn(Event) + Send + Sync + 'static) {
        *self.0.events.lock().unwrap() = Some(Arc::new(listener));
    }

    pub fn sessions(&self) -> Vec<Arc<Session>> {
        self.0.sessions.lock().unwrap().values().cloned().collect()
    }

    pub fn session(&self, peer: &str) -> Option<Arc<Session>> {
        self.0.sessions.lock().unwrap().get(peer).cloned()
    }

    /// The sessions of devices no longer paired (forgotten by the user):
    /// over at once.
    pub fn check_paired(&self) {
        for session in self.sessions() {
            if !(self.0.paired)(&session.peer) {
                log!("{}: no longer paired", session.name);
                session.close();
            }
        }
    }

    /// Paired devices connect here: the address it took (port 0: any).
    pub fn listen(&self, address: SocketAddr) -> std::io::Result<SocketAddr> {
        let listener = TcpListener::bind(address)?;
        let bound = listener.local_addr()?;
        let id = self.0.next_listener.fetch_add(1, Ordering::SeqCst);
        self.0.listeners.lock().unwrap().push((id, listener.try_clone()?));
        let _ = self.0.port.compare_exchange(0, bound.port(), Ordering::SeqCst, Ordering::SeqCst);
        let node = self.0.clone();
        std::thread::Builder::new().name("link-listen".into()).spawn(move || {
            // However this ends but by close(): the listener is down (a
            // panic too), told, for its owner to listen again.
            let _down = TcpDown { node: node.clone(), id };
            for tcp in listener.incoming() {
                if node.closed.load(Ordering::SeqCst) {
                    break;
                }
                let tcp = match tcp {
                    Ok(tcp) => tcp,
                    // Its socket gone (EBADF, EINVAL: shut down, or closed
                    // under it): no accept will ever work again.
                    Err(e) if listener_gone(&e) => {
                        log!("{bound}: the listener failed ({e})");
                        break;
                    }
                    Err(_) => {
                        // Out of descriptors, say: the connection waits, and so
                        // does this, not spinning meanwhile.
                        std::thread::sleep(Duration::from_millis(100));
                        continue;
                    }
                };
                // Anyone on the network can connect: the gate says who may
                // now (dropped unanswered).
                let Some(handshake) = tcp.peer_addr().ok().and_then(|from| node.gate.start(from.ip())) else { continue };
                let node = node.clone();
                // Each on its own: a slow or hostile one holds up no other.
                // (The handshake goes back when the thread ends, or if it
                // never starts.)
                let _ = std::thread::Builder::new().name("link-accept".into()).spawn(move || {
                    let from = tcp.peer_addr().map(|a| a.to_string()).unwrap_or_default();
                    crate::stream::tune_tcp(&tcp);
                    // No session within HANDSHAKE_WHOLE: given up by
                    // establish() (each of its reads and writes under it).
                    let result = node.accept(Box::new(tcp), "lan");
                    drop(handshake);
                    if let Err(e) = result {
                        log!("{from}: no session ({e})");
                    }
                });
            }
        })?;
        Ok(bound)
    }

    /// Every path of every session tried at once (Session::kick): the
    /// machine slept, or the network changed under it.
    pub fn kick(&self) {
        for session in self.sessions() {
            session.kick();
        }
    }

    /// Our addresses told to every session again, though they did not
    /// change (set_addresses tells only a change): a PC that lost the way
    /// to the app asks to hear it, and a session with no path holds it for
    /// the next one.
    pub fn resend_addresses(&self) {
        for session in self.sessions() {
            self.0.tell_addresses(&session);
        }
    }

    /// Whether our hellos say we take Video's groups and the session's
    /// messages on QUIC streams of their own (lib.rs video_streams: on
    /// unless PLUSONE_LINK_VIDEO_STREAMS=0). Off, neither goes so either
    /// way, as with a device from before them.
    pub fn video_streams(&self, on: bool) {
        self.0.streams.store(on, Ordering::SeqCst);
    }

    /// Our TCP paths to a device whose hello says it takes QUIC are followed
    /// by a QUIC path to it, which takes over (off at first: QUIC is still
    /// measured against TCP on each network).
    pub fn upgrade_to_quic(&self, on: bool) {
        self.0.quic_upgrade.store(on, Ordering::SeqCst);
    }

    /// Paired devices connect here by QUIC too (UDP: the same port as
    /// listen()'s TCP, say): the address it took.
    pub fn listen_quic(&self, address: SocketAddr) -> std::io::Result<SocketAddr> {
        let endpoint = crate::quic::endpoint(address, Some(&self.0.server))?;
        let bound = endpoint.local_addr()?;
        // Takes the place of the one kept (a dead one's, or the dialing one's): not
        // closed, its connections (if it has any) go on.
        *self.0.quic.lock().unwrap() = Some(endpoint.clone());
        self.0.quic_port.store(bound.port(), Ordering::SeqCst);
        self.0.quic_listening.store(true, Ordering::SeqCst);
        let node = self.0.clone();
        let down = self.0.clone();
        let this = endpoint.clone();
        crate::quic::listen(endpoint, self.0.server.clone(), self.0.gate.clone(), session::HANDSHAKE_WHOLE,
                            move |stream, quic| {
            let from = quic.conn.remote_address();
            if node.closed.load(Ordering::SeqCst) {
                quic.close();
                return;
            }
            if let Err(e) = node.accept_quic(stream, quic) {
                log!("{from}: no session by QUIC ({e})");
            }
        }, move || down.quic_down(&this));
        Ok(bound)
    }

    /// A session (or a path for the one we have) with the device at the
    /// other end of stream, which connected to us (its TLS server: we).
    pub fn accept_stream(&self, stream: Box<dyn Stream>, kind: &str) -> Result<Arc<Session>, String> {
        self.0.accept(stream, kind).map_err(|e| e.to_string())
    }

    /// A session (or a path for the one we have) with the device at the
    /// other end of stream, which we reached (its TLS client: we).
    pub fn connect_stream(&self, stream: Box<dyn Stream>, kind: &str) -> Result<Arc<Session>, String> {
        let name = rustls::pki_types::ServerName::try_from("plus-one.invalid").unwrap();
        let conn = rustls::ClientConnection::new(self.0.client.clone(), name).map_err(|e| e.to_string())?;
        let established = session::establish(conn.into(), stream, true, self.0.hello(), kind, &|peer| self.0.ours(peer))
            .map_err(|e| e.to_string())?;
        self.0.add(established).map_err(|e| e.to_string())
    }

    /// Whether close() was called: nothing more is made on it.
    pub fn is_closed(&self) -> bool {
        self.0.closed.load(Ordering::SeqCst)
    }

    /// Everything over: no more listening, every session closed.
    pub fn close(&self) {
        // Under the sessions' lock: a session being added sees it, or is seen.
        let sessions = self.0.sessions.lock().unwrap();
        self.0.closed.store(true, Ordering::SeqCst);
        drop(sessions);
        for (_, listener) in self.0.listeners.lock().unwrap().drain(..) {
            // A listening socket shut down: its accept() returns at once.
            crate::sys::stop_listener(&listener);
        }
        if let Some(endpoint) = self.0.quic.lock().unwrap().take() {
            endpoint.close();
        }
        let sessions: Vec<Arc<Session>> = self.0.sessions.lock().unwrap().values().cloned().collect();
        for session in sessions {
            session.close();
        }
    }

    /// A session (or a path for the one we have) with the device listening
    /// at address.
    pub fn connect(&self, address: SocketAddr, timeout: Duration) -> Result<Arc<Session>, String> {
        self.connect_as(address, timeout, "lan")
    }

    /// A session (or a path for the one we have) with the paired device
    /// whose fingerprint is peer, through the relay at relay (the last path:
    /// both sides dial it). dialer: this side makes the session's TLS (the
    /// PC), the other takes it.
    pub fn relay(&self, relay: SocketAddr, peer: &str, dialer: bool, timeout: Duration) -> Result<Arc<Session>, String> {
        let ours = self.0.identity_fingerprint.clone();
        let stream = crate::relay::dial(relay, &crate::relay::rendezvous(&ours, peer), timeout)
            .map_err(|e| format!("the relay at {relay}: {e}"))?;
        if dialer {
            self.connect_stream(Box::new(stream), "relay")
        } else {
            self.accept_stream(Box::new(stream), "relay")
        }
    }

    /// As connect(), the path of that kind ("lan", "p2p": a Wi-Fi Direct
    /// group's, ranked above the LAN's).
    pub fn connect_as(&self, address: SocketAddr, timeout: Duration, kind: &str) -> Result<Arc<Session>, String> {
        let tcp = TcpStream::connect_timeout(&address, timeout).map_err(|e| format!("{address}: {e}"))?;
        crate::stream::tune_tcp(&tcp);
        self.connect_stream(Box::new(tcp), kind).map_err(|e| format!("{address}: {e}"))
    }

    /// As connect_as(), by QUIC alone.
    pub fn connect_quic(&self, address: SocketAddr, timeout: Duration, kind: &str) -> Result<Arc<Session>, String> {
        self.0.connect_quic(address, timeout, kind)
    }
}

/// A QUIC path's stream with the IP under it: the session's side socket
/// for small realtime datagrams (session.rs) goes to the same host.
/// PLUSONE_LINK_RAW=0: none (a live A/B).
fn addressed(stream: crate::sys::LocalStream, quic: &crate::quic::Quic) -> Box<dyn Stream> {
    if std::env::var_os("PLUSONE_LINK_RAW").is_some_and(|v| v == "0") {
        return Box::new(stream);
    }
    Box::new(crate::stream::Addressed::new(stream, quic.peer_ip()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use crate::sys::RawFd;
    use crate::sys::LocalStream as UnixStream;
    use std::sync::mpsc;
    use std::time::Instant;

    fn identity() -> (Identity, String) {
        let made = rcgen::generate_simple_self_signed(vec!["plus-one".into()]).unwrap();
        let identity = Identity::new(made.cert.der().to_vec(), made.key_pair.serialize_der()).unwrap();
        let fingerprint = identity.fingerprint();
        (identity, fingerprint)
    }

    fn trusting(fingerprint: String) -> Paired {
        Arc::new(move |seen: &str| seen == fingerprint)
    }

    /// A stream that, as its session takes it for its path (its timeouts
    /// off: prepare()), says so and waits for a word.
    struct Held {
        stream: UnixStream,
        taken: mpsc::Sender<()>,
        go: Mutex<mpsc::Receiver<()>>,
    }

    impl Read for Held {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.stream.read(buf)
        }
    }

    impl Write for Held {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.stream.write(buf)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            self.stream.flush()
        }
    }

    impl AsRawFd for Held {
        fn as_raw_fd(&self) -> RawFd {
            self.stream.as_raw_fd()
        }
    }

    impl Stream for Held {
        fn set_nonblocking(&self, on: bool) -> std::io::Result<()> {
            self.stream.set_nonblocking(on)
        }

        fn set_timeouts(&self, timeout: Option<Duration>) -> std::io::Result<()> {
            if timeout.is_none() {
                let _ = self.taken.send(());
                let _ = self.go.lock().unwrap().recv();
            }
            Stream::set_timeouts(&self.stream, timeout)
        }

        fn shutdown(&self) {
            Stream::shutdown(&self.stream)
        }

        fn try_clone(&self) -> std::io::Result<Box<dyn Stream>> {
            Ok(Box::new(self.stream.try_clone()?))
        }
    }

    #[test]
    fn a_session_over_before_it_is_kept_is_neither_kept_nor_told_up() {
        // A session ended (the other side's bye right behind its hello)
        // before add() kept it: kept all the same, closed, among the
        // node's for good (plus-one-link's devices showed it connected),
        // told Up and never Gone. Made sure of: the node's sessions held
        // from the moment the session has its path until it is over.
        let (pc_id, pc_fingerprint) = identity();
        let (tablet_id, tablet_fingerprint) = identity();
        let pc = Node::new("pc", &pc_id, trusting(tablet_fingerprint)).unwrap();
        let tablet = Node::new("tablet", &tablet_id, trusting(pc_fingerprint)).unwrap();
        let (tell, told) = mpsc::channel();
        let (path_of, running) = mpsc::channel();
        pc.on_event(move |event| match event {
            Event::Up(_) => drop(tell.send("up")),
            Event::Gone(..) => drop(tell.send("gone")),
            Event::Path(session, _) => drop(path_of.send(session)),
            _ => {}
        });
        let (ours, theirs) = crate::sys::stream_pair().unwrap();
        let accepter = tablet.clone();
        std::thread::spawn(move || accepter.accept_stream(Box::new(theirs), "usb").map(|_| ()));
        let (taken, has_path) = mpsc::channel();
        let (go, going) = mpsc::channel();
        let connecting = {
            let pc = pc.clone();
            let held = Held { stream: ours, taken, go: Mutex::new(going) };
            std::thread::spawn(move || pc.connect_stream(Box::new(held), "usb"))
        };
        has_path.recv_timeout(Duration::from_secs(5)).expect("no handshake");
        let sessions = pc.0.sessions.lock().unwrap();
        go.send(()).unwrap();
        let session = running.recv_timeout(Duration::from_secs(5)).expect("no session's thread");
        let closing = session.clone();
        std::thread::spawn(move || closing.close());
        let started = Instant::now();
        while !session.is_closed() {
            assert!(started.elapsed() < Duration::from_secs(5), "never over");
            std::thread::sleep(Duration::from_millis(1));
        }
        drop(sessions);
        let made = connecting.join().unwrap();
        let mut events = Vec::new();
        while let Ok(event) = told.recv_timeout(Duration::from_millis(300)) {
            events.push(event);
        }
        assert_eq!(events, ["gone"], "told of a session over before it was kept");
        assert!(made.is_err(), "a session over before it was kept, given as made");
        assert!(pc.sessions().is_empty(), "a session over, kept");
        pc.close();
        tablet.close();
    }

    /// What node tells of its listeners down.
    fn told_down(node: &Node) -> mpsc::Receiver<&'static str> {
        let (tell, told) = mpsc::channel();
        node.on_event(move |event| {
            if let Event::ListenerDown(kind) = event {
                let _ = tell.send(kind);
            }
        });
        told
    }

    #[test]
    #[cfg(unix)]  // Winsock's shutdown leaves accept() be: no listener dies so there
    fn a_tcp_listener_that_dies_is_told_and_can_listen_again() {
        // Its socket gone under it: accept() failed for ever, retried each 100 ms,
        // and the device was never reached again till the app restarted.
        let (id, fingerprint) = identity();
        let node = Node::new("pc", &id, trusting(fingerprint)).unwrap();
        let told = told_down(&node);
        let bound = node.listen("127.0.0.1:0".parse().unwrap()).unwrap();
        crate::sys::shutdown(node.0.listeners.lock().unwrap()[0].1.as_raw_fd());
        assert_eq!(told.recv_timeout(Duration::from_secs(3)), Ok("tcp"));
        assert!(node.0.listeners.lock().unwrap().is_empty(), "a dead listener kept");
        node.listen(bound).expect("the same address, again");
        // Closed by us: not down.
        node.close();
        assert_eq!(told.recv_timeout(Duration::from_millis(300)), Err(mpsc::RecvTimeoutError::Timeout));
    }

    #[test]
    fn a_quic_endpoint_that_dies_is_told_and_can_listen_again() {
        let (id, fingerprint) = identity();
        let node = Node::new("pc", &id, trusting(fingerprint)).unwrap();
        let told = told_down(&node);
        let bound = node.listen_quic("127.0.0.1:0".parse().unwrap()).unwrap();
        node.0.quic.lock().unwrap().as_ref().unwrap().close();  // as its driver's end would
        assert_eq!(told.recv_timeout(Duration::from_secs(3)), Ok("quic"));
        // Its socket let go of once quinn's driver is (a moment): tried till then.
        let started = Instant::now();
        while let Err(e) = node.listen_quic(bound) {
            assert!(started.elapsed() < Duration::from_secs(5), "the same address, again: {e}");
            std::thread::sleep(Duration::from_millis(50));
        }
        node.close();
        assert_eq!(told.recv_timeout(Duration::from_millis(300)), Err(mpsc::RecvTimeoutError::Timeout));
    }

    #[test]
    fn a_dead_endpoint_kept_for_dialing_is_made_again() {
        // The endpoint dialed from, made once and kept: its driver gone, every
        // QUIC dial after it failed (EndpointStopping) for the node's life.
        let (id, fingerprint) = identity();
        let node = Node::new("pc", &id, trusting(fingerprint)).unwrap();
        assert!(node.connect_quic("127.0.0.1:9".parse().unwrap(), Duration::from_millis(300), "lan").is_err());
        node.0.quic.lock().unwrap().as_ref().unwrap().close();
        let again = node.connect_quic("127.0.0.1:9".parse().unwrap(), Duration::from_millis(300), "lan");
        assert!(again.is_err_and(|e| !e.contains("stopping")), "a dead endpoint dialed from again");
        node.close();
    }
}
