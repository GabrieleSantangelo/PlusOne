//! Finding devices with mDNS (DNS-SD), no daemon needed: a query on
//! port 5353 (shared with Avahi, if it runs), on every interface, and
//! what answers within a moment. Android's responder answers this way, not
//! to a query from another port (legacy unicast).
// On Windows IPv6 is browsed on Linux and Android only: what is theirs alone goes unused there.
#![cfg_attr(windows, allow(unused_imports, dead_code))]

use std::collections::{HashMap, HashSet};
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6, UdpSocket};
#[cfg(unix)]
use std::os::fd::{AsRawFd, FromRawFd};
use std::time::{Duration, Instant};

const GROUP: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);
const GROUP6: Ipv6Addr = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 0xfb);
const PORT: u16 = 5353;
const PTR: u16 = 12;
const TXT: u16 = 16;
const SRV: u16 = 33;
const A: u16 = 1;
/// What one browse keeps at most: instances of the service, and the ones
/// it tells (anyone on the network can send any number of records).
const KEPT: usize = 32;

/// What the app announces instead of its id (SEC-15; plusone/link/tags.py,
/// Tags.kt): a tag per paired PC ("t"), only that PC recognises, a quarter
/// of an hour at a time:
///     tag = SHA-256(app's fingerprint ‖ PC's fingerprint ‖ epoch, 8 bytes BE)[:8]
///     epoch = Unix time / TAG_EPOCH
pub const TAG_EPOCH: u64 = 900;

/// The tag (16 hex digits) of the app and the PC (fingerprints in hex) for epoch.
pub fn tag(app: &str, pc: &str, epoch: u64) -> Option<String> {
    let bytes = |hex: &str| (0..hex.len() / 2).map(|i| u8::from_str_radix(hex.get(2 * i..2 * i + 2)?, 16).ok())
        .collect::<Option<Vec<u8>>>();
    let mut data = bytes(app)?;
    data.extend(bytes(pc)?);
    data.extend(epoch.to_be_bytes());
    let digest = ring::digest::digest(&ring::digest::SHA256, &data);
    Some(digest.as_ref()[..8].iter().map(|b| format!("{b:02x}")).collect())
}

/// Whether an announcement is the app's, for this PC, now (a quarter of an
/// hour either way: the two clocks need not agree); an app from before
/// tags says its id.
pub fn announces(found: &Found, app: &str, pc: &str, now: u64) -> bool {
    match found.txt.get("t") {
        Some(tags) => {
            let epoch = now / TAG_EPOCH;
            let tags: Vec<&str> = tags.split(',').collect();
            [epoch.saturating_sub(1), epoch, epoch + 1].iter()
                .any(|e| tag(app, pc, *e).is_some_and(|t| tags.contains(&t.as_str())))
                || found.txt.get("pair").is_some_and(|p| p == "1") && id_matches(found, app)
        }
        None => id_matches(found, app),
    }
}

fn id_matches(found: &Found, app: &str) -> bool {
    found.txt.get("id").is_some_and(|i| i.len() >= 8 && app.starts_with(i.as_str()))
}

/// A service found: its instance's name, where it listens, its TXT record.
#[derive(Clone, Debug, PartialEq)]
pub struct Found {
    pub instance: String,
    pub address: SocketAddr,
    pub txt: HashMap<String, String>,
}

/// The IPv4 addresses of the interfaces up, with multicast, not loopback.
#[cfg(unix)]
fn interfaces() -> Vec<Ipv4Addr> {
    let mut found = Vec::new();
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    if unsafe { libc::getifaddrs(&mut list) } != 0 {
        return found;
    }
    let mut at = list;
    while !at.is_null() {
        let entry = unsafe { &*at };
        let flags = entry.ifa_flags as libc::c_int;
        // Not this machine's own virtual ones (containers' bridges: dozens of them, where a socket may join
        // 20 groups only, and nobody there to answer).
        if !entry.ifa_addr.is_null() && unsafe { (*entry.ifa_addr).sa_family } as libc::c_int == libc::AF_INET
            && flags & libc::IFF_UP != 0 && flags & libc::IFF_MULTICAST != 0 && flags & libc::IFF_LOOPBACK == 0
            && !crate::sys::virtual_interface(&interface_name(entry)) {
            let address = unsafe { &*(entry.ifa_addr as *const libc::sockaddr_in) };
            found.push(Ipv4Addr::from(u32::from_be(address.sin_addr.s_addr)));
        }
        at = entry.ifa_next;
    }
    unsafe { libc::freeifaddrs(list) };
    found
}

#[cfg(unix)]
fn interface_name(entry: &libc::ifaddrs) -> String {
    if entry.ifa_name.is_null() {
        String::new()
    } else {
        unsafe { std::ffi::CStr::from_ptr(entry.ifa_name) }.to_string_lossy().into_owned()
    }
}

/// The indexes of the interfaces up, with multicast, with an IPv6 address, not loopback nor virtual.
#[cfg(unix)]
fn interfaces6() -> Vec<u32> {
    let mut found = Vec::new();
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    if unsafe { libc::getifaddrs(&mut list) } != 0 {
        return found;
    }
    let mut at = list;
    while !at.is_null() {
        let entry = unsafe { &*at };
        let flags = entry.ifa_flags as libc::c_int;
        if !entry.ifa_addr.is_null() && unsafe { (*entry.ifa_addr).sa_family } as libc::c_int == libc::AF_INET6
            && flags & libc::IFF_UP != 0 && flags & libc::IFF_MULTICAST != 0 && flags & libc::IFF_LOOPBACK == 0
            && !crate::sys::virtual_interface(&interface_name(entry)) {
            if let Ok(name) = std::ffi::CString::new(interface_name(entry)) {
                let index = unsafe { libc::if_nametoindex(name.as_ptr()) };
                if index != 0 && !found.contains(&index) {
                    found.push(index);
                }
            }
        }
        at = entry.ifa_next;
    }
    unsafe { libc::freeifaddrs(list) };
    found
}

/// The IPv6 side of the same: a network where the responder answers IPv6 queries and not IPv4 ones (a phone's
/// hotspot, a router that filters one) is found by this one; Avahi asks both.
#[cfg(unix)]
fn socket6() -> io::Result<UdpSocket> {
    let fd = unsafe { libc::socket(libc::AF_INET6, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let socket = unsafe { UdpSocket::from_raw_fd(fd) };
    crate::sys::set_int(fd, libc::SOL_SOCKET, libc::SO_REUSEADDR, 1);
    crate::sys::set_int(fd, libc::SOL_SOCKET, libc::SO_REUSEPORT, 1);
    crate::sys::set_int(fd, libc::IPPROTO_IPV6, libc::IPV6_V6ONLY, 1);
    let mut address: libc::sockaddr_in6 = unsafe { std::mem::zeroed() };
    address.sin6_family = libc::AF_INET6 as libc::sa_family_t;
    address.sin6_port = PORT.to_be();
    if unsafe { libc::bind(fd, &address as *const libc::sockaddr_in6 as *const libc::sockaddr,
                           std::mem::size_of::<libc::sockaddr_in6>() as libc::socklen_t) } != 0 {
        return Err(io::Error::last_os_error());
    }
    crate::sys::set_int(fd, libc::IPPROTO_IPV6, libc::IPV6_MULTICAST_HOPS, 255);
    Ok(socket)
}

#[cfg(unix)]
fn socket() -> io::Result<UdpSocket> {
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let socket = unsafe { UdpSocket::from_raw_fd(fd) };
    crate::sys::set_int(fd, libc::SOL_SOCKET, libc::SO_REUSEADDR, 1);
    crate::sys::set_int(fd, libc::SOL_SOCKET, libc::SO_REUSEPORT, 1);
    let address = libc::sockaddr_in {
        sin_family: libc::AF_INET as libc::sa_family_t,
        sin_port: PORT.to_be(),
        sin_addr: libc::in_addr { s_addr: 0 },
        sin_zero: [0; 8],
    };
    if unsafe { libc::bind(fd, &address as *const libc::sockaddr_in as *const libc::sockaddr,
                           std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t) } != 0 {
        return Err(io::Error::last_os_error());
    }
    crate::sys::set_int(fd, libc::IPPROTO_IP, libc::IP_MULTICAST_TTL, 255);
    Ok(socket)
}

fn query(service: &str) -> Vec<u8> {
    let mut message = vec![0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0];
    for label in service.trim_end_matches('.').split('.') {
        message.push(label.len() as u8);
        message.extend_from_slice(label.as_bytes());
    }
    message.extend_from_slice(&[0, 0, PTR as u8, 0, 1]);
    message
}

/// Who serves service ("_plusone-link._tcp.local"), within wait (KEPT at
/// most); done as soon as stop says so of one found.
#[cfg(unix)]
pub fn browse(service: &str, wait: Duration, stop: impl Fn(&Found) -> bool) -> io::Result<Vec<Found>> {
    let socket = socket()?;
    let fd = socket.as_raw_fd();
    let interfaces = interfaces();
    for interface in &interfaces {
        let _ = socket.join_multicast_v4(&GROUP, interface);
    }
    // IPv6 too, if there is any (not being there is no failure: IPv4 alone as before).
    let indexes = interfaces6();
    let socket6 = if indexes.is_empty() { None } else { socket6().ok() };
    if let Some(socket6) = &socket6 {
        for index in &indexes {
            let _ = socket6.join_multicast_v6(&GROUP6, *index);
        }
    }
    let message = query(service);
    let ask = || {
        for interface in &interfaces {
            let address = libc::in_addr { s_addr: u32::from(*interface).to_be() };
            unsafe {
                libc::setsockopt(fd, libc::IPPROTO_IP, libc::IP_MULTICAST_IF, &address as *const libc::in_addr as *const libc::c_void,
                                 std::mem::size_of::<libc::in_addr>() as libc::socklen_t);
            }
            let _ = socket.send_to(&message, SocketAddrV4::new(GROUP, PORT));
        }
        if let Some(socket6) = &socket6 {
            for index in &indexes {
                let value = *index as libc::c_uint;
                unsafe {
                    libc::setsockopt(socket6.as_raw_fd(), libc::IPPROTO_IPV6, libc::IPV6_MULTICAST_IF,
                                     &value as *const libc::c_uint as *const libc::c_void,
                                     std::mem::size_of::<libc::c_uint>() as libc::socklen_t);
                }
                let _ = socket6.send_to(&message, SocketAddrV6::new(GROUP6, PORT, 0, *index));
            }
        }
    };
    let started = Instant::now();
    // Asked again a little later: a first query can go unheard.
    let mut again = [Duration::from_millis(250), Duration::from_millis(1000)].into_iter();
    let mut next = again.next();
    ask();
    let mut records = Records::new(service);
    let mut found: Vec<Found> = Vec::new();
    let mut buf = [0u8; 9000];
    let mut polled = vec![libc::pollfd { fd, events: libc::POLLIN, revents: 0 }];
    if let Some(socket6) = &socket6 {
        polled.push(libc::pollfd { fd: socket6.as_raw_fd(), events: libc::POLLIN, revents: 0 });
    }
    while started.elapsed() < wait {
        if next.is_some_and(|at| started.elapsed() >= at) {
            ask();
            next = again.next();
        }
        for entry in polled.iter_mut() {
            entry.revents = 0;
        }
        if unsafe { libc::poll(polled.as_mut_ptr(), polled.len() as libc::nfds_t, 100) } <= 0 {
            continue;
        }
        for (i, entry) in polled.iter().enumerate() {
            if entry.revents & libc::POLLIN == 0 {
                continue;
            }
            let ready = if i == 0 { &socket } else { socket6.as_ref().unwrap_or(&socket) };
            let _ = ready.set_nonblocking(true);
            let Ok((length, from)) = ready.recv_from(&mut buf) else { continue };
            let Some(changed) = records.read(&buf[..length]) else { continue };
            for item in records.found(changed, from) {
                let done = stop(&item);
                found.push(item);
                if done {
                    return Ok(found);
                }
            }
        }
    }
    Ok(found)
}

/// browse() on Windows: IPv4, port 5353 shared (SO_REUSEADDR) with
/// Windows' own responder, as Chrome does; the same query, again a little
/// later, and what answers within wait.
#[cfg(windows)]
pub fn browse(service: &str, wait: Duration, stop: impl Fn(&Found) -> bool) -> io::Result<Vec<Found>> {
    use socket2::{Domain, Protocol, SockAddr, Socket, Type};
    let interfaces: Vec<Ipv4Addr> = if_addrs::get_if_addrs().unwrap_or_default().into_iter()
        .filter(|i| !i.is_loopback() && !crate::sys::virtual_interface(&i.name))
        .filter_map(|i| match i.addr { if_addrs::IfAddr::V4(a) => Some(a.ip), _ => None })
        .collect();
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_reuse_address(true)?;
    socket.bind(&SockAddr::from(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, PORT)))?;
    let _ = socket.set_multicast_ttl_v4(255);
    for interface in &interfaces {
        let _ = socket.join_multicast_v4(&GROUP, interface);
    }
    let socket: UdpSocket = socket.into();
    socket.set_read_timeout(Some(Duration::from_millis(100)))?;
    let message = query(service);
    let ask = || {
        for interface in &interfaces {
            let raw = socket2::SockRef::from(&socket);
            let _ = raw.set_multicast_if_v4(interface);
            let _ = socket.send_to(&message, SocketAddrV4::new(GROUP, PORT));
        }
    };
    let started = Instant::now();
    let mut again = [Duration::from_millis(250), Duration::from_millis(1000)].into_iter();
    let mut next = again.next();
    ask();
    let mut records = Records::new(service);
    let mut found: Vec<Found> = Vec::new();
    let mut buf = [0u8; 9000];
    while started.elapsed() < wait {
        if next.is_some_and(|at| started.elapsed() >= at) {
            ask();
            next = again.next();
        }
        let Ok((length, from)) = socket.recv_from(&mut buf) else { continue };
        let Some(changed) = records.read(&buf[..length]) else { continue };
        for item in records.found(changed, from) {
            let done = stop(&item);
            found.push(item);
            if done {
                return Ok(found);
            }
        }
    }
    Ok(found)
}

/// What one browse heard of the service's instances (KEPT at most, the
/// first ones), by lowercase name; nothing of anything else.
struct Records {
    service: String,
    /// Each instance as it is named.
    ptr: HashMap<String, String>,
    srv: HashMap<String, (String, u16)>,
    txt: HashMap<String, HashMap<String, String>>,
    /// The addresses of the hosts the instances are on.
    a: HashMap<String, Ipv4Addr>,
    /// What found() told already: each instance once where it is.
    told: HashSet<(String, SocketAddr)>,
}

impl Records {
    fn new(service: &str) -> Records {
        Records { service: service.trim_end_matches('.').to_lowercase(), ptr: HashMap::new(), srv: HashMap::new(),
                  txt: HashMap::new(), a: HashMap::new(), told: HashSet::new() }
    }

    /// A response's records: the instances it changed; None if it is not
    /// one, or is broken.
    fn read(&mut self, message: &[u8]) -> Option<Vec<String>> {
        if message.len() < 12 || message[2] & 0x80 == 0 {
            return None;
        }
        let count = |i: usize| u16::from_be_bytes([message[i], message[i + 1]]) as usize;
        let (questions, records) = (count(4), count(6) + count(8) + count(10));
        let mut at = 12;
        for _ in 0..questions {
            at = name(message, at)?.1 + 4;
        }
        // (kind, owner, where its data is, its length)
        let mut heard = Vec::new();
        for _ in 0..records {
            let (owner, after) = name(message, at)?;
            let header = message.get(after..after + 10)?;
            let kind = u16::from_be_bytes([header[0], header[1]]);
            let length = u16::from_be_bytes([header[8], header[9]]) as usize;
            let data = after + 10;
            message.get(data..data + length)?;
            heard.push((kind, owner.to_lowercase(), data, length));
            at = data + length;
        }
        let mut changed = Vec::new();
        // The service's instances first, then what is of them alone.
        for &(kind, ref owner, data, _) in &heard {
            if kind == PTR && *owner == self.service {
                let instance = name(message, data)?.0;
                let key = instance.to_lowercase();
                if self.ptr.len() < KEPT && !self.ptr.contains_key(&key) {
                    self.ptr.insert(key.clone(), instance);
                    changed.push(key);
                }
            }
        }
        for &(kind, ref owner, data, length) in &heard {
            match kind {
                SRV if length >= 7 && self.ptr.contains_key(owner) => {
                    let port = u16::from_be_bytes([message[data + 4], message[data + 5]]);
                    let srv = (name(message, data + 6)?.0.to_lowercase(), port);
                    if self.srv.get(owner) != Some(&srv) {
                        self.srv.insert(owner.clone(), srv);
                        changed.push(owner.clone());
                    }
                }
                TXT if self.ptr.contains_key(owner) => {
                    let mut entries = HashMap::new();
                    let mut i = data;
                    while i < data + length {
                        let size = message[i] as usize;
                        let text = String::from_utf8_lossy(message.get(i + 1..i + 1 + size)?).into_owned();
                        if let Some((key, value)) = text.split_once('=') {
                            entries.insert(key.to_owned(), value.to_owned());
                        }
                        i += 1 + size;
                    }
                    if self.txt.get(owner) != Some(&entries) {
                        self.txt.insert(owner.clone(), entries);
                        changed.push(owner.clone());
                    }
                }
                _ => {}
            }
        }
        // The addresses of the hosts the instances are on now, no other.
        let srv = &self.srv;
        self.a.retain(|host, _| srv.values().any(|(h, _)| h == host));
        for &(kind, ref owner, data, length) in &heard {
            if kind == A && length == 4 && self.srv.values().any(|(host, _)| host == owner) {
                let ip = Ipv4Addr::new(message[data], message[data + 1], message[data + 2], message[data + 3]);
                if self.a.insert(owner.clone(), ip) != Some(ip) {
                    changed.extend(self.srv.iter().filter(|(_, (host, _))| host == owner).map(|(key, _)| key.clone()));
                }
            }
        }
        Some(changed)
    }

    /// Of the instances changed, the ones complete enough to reach (the
    /// host's address unknown: the responder's, from) and not told yet
    /// there; KEPT in all at most.
    fn found(&mut self, changed: Vec<String>, from: SocketAddr) -> Vec<Found> {
        let mut found = Vec::new();
        for key in changed {
            let (Some(instance), Some((host, port))) = (self.ptr.get(&key), self.srv.get(&key)) else { continue };
            let ip = self.a.get(host).copied().or(match from {
                SocketAddr::V4(v4) => Some(*v4.ip()),
                SocketAddr::V6(_) => None,
            });
            let Some(ip) = ip else { continue };
            let address = SocketAddr::new(ip.into(), *port);
            if self.told.len() < KEPT && self.told.insert((key.clone(), address)) {
                found.push(Found { instance: instance.clone(), address, txt: self.txt.get(&key).cloned().unwrap_or_default() });
            }
        }
        found
    }
}

/// What one response tells of service (link/fuzz: a stranger's packet).
#[cfg(fuzzing)]
pub fn read_response(service: &str, message: &[u8]) -> Vec<Found> {
    let mut records = Records::new(service);
    let changed = records.read(message).unwrap_or_default();
    records.found(changed, SocketAddr::from(([192, 0, 2, 1], 5353)))
}

/// A name at at (compression followed): it, and where the record goes on.
fn name(message: &[u8], mut at: usize) -> Option<(String, usize)> {
    let mut labels: Vec<String> = Vec::new();
    let mut after = None;
    for _ in 0..128 {
        let length = *message.get(at)? as usize;
        if length == 0 {
            return Some((labels.join("."), after.unwrap_or(at + 1)));
        }
        if length & 0xc0 == 0xc0 {
            let pointer = ((length & 0x3f) << 8) | *message.get(at + 1)? as usize;
            after.get_or_insert(at + 2);
            at = pointer;
            continue;
        }
        labels.push(String::from_utf8_lossy(message.get(at + 1..at + 1 + length)?).into_owned());
        at += 1 + length;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn label(out: &mut Vec<u8>, name: &str) {
        for part in name.split('.') {
            out.push(part.len() as u8);
            out.extend_from_slice(part.as_bytes());
        }
        out.push(0);
    }

    #[test]
    fn a_response_read() {
        // PTR, then SRV, TXT and A in the additional section, names compressed.
        let mut m = vec![0, 0, 0x84, 0, 0, 0, 0, 1, 0, 0, 0, 3];
        let service_at = m.len();
        label(&mut m, "_plusone-link._tcp.local");
        m.extend_from_slice(&[0, 12, 0, 1, 0, 0, 0, 120]);
        let instance_at = m.len() + 2;
        let mut instance = vec![3];
        instance.extend_from_slice(b"Tab");
        instance.extend_from_slice(&[0xc0, service_at as u8]);
        m.extend_from_slice(&(instance.len() as u16).to_be_bytes());
        m.extend_from_slice(&instance);
        m.extend_from_slice(&[0xc0, instance_at as u8, 0, 33, 0x80, 1, 0, 0, 0, 120]);
        let mut srv = vec![0, 0, 0, 0, 0xa9, 0x43];
        let host_at = m.len() + 2 + srv.len();
        label(&mut srv, "Android_X.local");
        m.extend_from_slice(&(srv.len() as u16).to_be_bytes());
        m.extend_from_slice(&srv);
        m.extend_from_slice(&[0xc0, instance_at as u8, 0, 16, 0x80, 1, 0, 0, 0, 120]);
        let txt = b"\x05v=910\x13id=6a2665bcebe1984c";
        m.extend_from_slice(&(txt.len() as u16).to_be_bytes());
        m.extend_from_slice(txt);
        m.extend_from_slice(&[0xc0, host_at as u8, 0, 1, 0x80, 1, 0, 0, 0, 120, 0, 4, 10, 0, 0, 7]);
        let mut records = Records::new("_plusone-link._tcp.local");
        let changed = records.read(&m).unwrap();
        let found = records.found(changed, "10.9.9.9:5353".parse().unwrap());
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].instance, "Tab._plusone-link._tcp.local");
        assert_eq!(found[0].address, "10.0.0.7:43331".parse().unwrap());
        assert_eq!(found[0].txt["id"], "6a2665bcebe1984c");
        assert_eq!(found[0].txt["v"], "910");
        // Heard again: nothing new.
        let changed = records.read(&m).unwrap();
        assert!(changed.is_empty() && records.found(changed, "10.9.9.9:5353".parse().unwrap()).is_empty());
    }

    /// One response: count PTR records to instances of its own (seed), each
    /// with an SRV, as anyone on the network can send.
    fn flood(seed: u32, count: usize) -> Vec<u8> {
        let mut m = vec![0, 0, 0x84, 0, 0, 0];
        m.extend_from_slice(&((2 * count) as u16).to_be_bytes());
        m.extend_from_slice(&[0, 0, 0, 0]);
        let service_at = m.len();
        for i in 0..count {
            if i == 0 {
                label(&mut m, "_plusone-link._tcp.local");
                m.extend_from_slice(&[0, 12, 0, 1, 0, 0, 0, 120, 0, 11]);
            } else {
                m.extend_from_slice(&[0xc0, service_at as u8, 0, 12, 0, 1, 0, 0, 0, 120, 0, 11]);
            }
            let instance_at = m.len();
            m.push(8);
            m.extend_from_slice(format!("{:08x}", seed * 1000 + i as u32).as_bytes());
            m.extend_from_slice(&[0xc0, service_at as u8]);
            m.extend_from_slice(&[0xc0 | (instance_at >> 8) as u8, instance_at as u8, 0, 33, 0, 1, 0, 0, 0, 120, 0, 8,
                                  0, 0, 0, 0, 0x1f, 0x90, 0xc0, service_at as u8]);
        }
        m
    }

    #[test]
    fn a_flood_of_instances_kept_to_a_few() {
        let mut records = Records::new("_plusone-link._tcp.local");
        let from: SocketAddr = "10.9.9.9:5353".parse().unwrap();
        let mut told = 0;
        for seed in 0..30 {
            let changed = records.read(&flood(seed, 200)).unwrap();
            assert!(changed.len() <= 2 * KEPT, "{} changed", changed.len());
            told += records.found(changed, from).len();
        }
        assert_eq!(told, KEPT);
        assert!(records.ptr.len() <= KEPT && records.srv.len() <= KEPT && records.told.len() <= KEPT);
        // Each port another place: still told KEPT in all.
        let mut m = flood(0, 1);
        let port = m.len() - 4;
        for p in 0..1000u16 {
            m[port..port + 2].copy_from_slice(&p.to_be_bytes());
            let changed = records.read(&m).unwrap();
            assert!(records.found(changed, from).is_empty());
        }
    }

    #[test]
    fn the_shared_tag_vector() {  // as plusone/link/tags.py's and Tags.kt's tests
        let (app, pc) = ("aa".repeat(32), "bb".repeat(32));
        assert_eq!(tag(&app, &pc, 2_000_000).as_deref(), Some("19ab5569a757519b"));
        assert_eq!(tag(&app, &pc, 2_000_001).as_deref(), Some("c2cc4faea63bb065"));
        let found = |txt: &[(&str, &str)]| Found {
            instance: "Plus One 1a2b".into(), address: "10.0.0.2:47101".parse().unwrap(),
            txt: txt.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
        };
        let now = 2_000_000 * TAG_EPOCH + 5;
        assert!(announces(&found(&[("t", "0123456789abcdef,c2cc4faea63bb065")]), &app, &pc, now));
        assert!(!announces(&found(&[("t", "0123456789abcdef")]), &app, &pc, now));
        assert!(!announces(&found(&[("t", ""), ("id", "aaaaaaaaaaaaaaaa")]), &app, &pc, now));  // an id alone, no pairing
        assert!(announces(&found(&[("id", "aaaaaaaaaaaaaaaa")]), &app, &pc, now));  // an app from before tags
    }

    #[test]
    fn a_query_built() {
        let q = query("_plusone-link._tcp.local");
        assert_eq!(&q[..12], &[0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0]);
        assert_eq!(name(&q, 12).unwrap(), ("_plusone-link._tcp.local".into(), q.len() - 4));
    }
}
