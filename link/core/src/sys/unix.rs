//! sys.rs on Linux and Android: message sockets, poll, eventfd, sending
//! without waiting.

use std::io;
pub use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
pub use std::os::unix::net::UnixStream as LocalStream;
use std::time::Duration;

fn check(result: libc::c_int) -> io::Result<libc::c_int> {
    if result < 0 { Err(io::Error::last_os_error()) } else { Ok(result) }
}

pub fn set_int(fd: RawFd, level: libc::c_int, name: libc::c_int, value: libc::c_int) -> bool {
    unsafe {
        libc::setsockopt(fd, level, name, &value as *const libc::c_int as *const libc::c_void,
                         std::mem::size_of::<libc::c_int>() as libc::socklen_t) == 0
    }
}

/// Two connected message sockets (one write, one message), each with room
/// for this many bytes queued.
pub fn seqpacket_pair(buffer: usize) -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0; 2];
    check(unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0, fds.as_mut_ptr()) })?;
    let pair = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    for fd in [&pair.0, &pair.1] {
        set_int(fd.as_raw_fd(), libc::SOL_SOCKET, libc::SO_SNDBUF, buffer as libc::c_int);
        set_int(fd.as_raw_fd(), libc::SOL_SOCKET, libc::SO_RCVBUF, buffer as libc::c_int);
    }
    Ok(pair)
}

/// One message; with wait false, WouldBlock when there is no room.
pub fn send(fd: RawFd, data: &[u8], wait: bool) -> io::Result<usize> {
    let flags = libc::MSG_NOSIGNAL | if wait { 0 } else { libc::MSG_DONTWAIT };
    loop {
        let sent = unsafe { libc::send(fd, data.as_ptr() as *const libc::c_void, data.len(), flags) };
        if sent >= 0 {
            return Ok(sent as usize);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// One datagram to an address, never waiting (WouldBlock: no room).
pub fn send_to(fd: RawFd, data: &[u8], to: &std::net::SocketAddr) -> io::Result<usize> {
    let (address, length) = sockaddr(to);
    let sent = unsafe {
        libc::sendto(fd, data.as_ptr() as *const libc::c_void, data.len(), libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
                     &address as *const libc::sockaddr_storage as *const libc::sockaddr, length)
    };
    if sent < 0 { Err(io::Error::last_os_error()) } else { Ok(sent as usize) }
}

pub(crate) fn sockaddr(address: &std::net::SocketAddr) -> (libc::sockaddr_storage, libc::socklen_t) {
    let mut storage: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
    let length = match address {
        std::net::SocketAddr::V4(a) => {
            let sin = unsafe { &mut *(&mut storage as *mut libc::sockaddr_storage as *mut libc::sockaddr_in) };
            sin.sin_family = libc::AF_INET as libc::sa_family_t;
            sin.sin_port = a.port().to_be();
            sin.sin_addr = libc::in_addr { s_addr: u32::from_ne_bytes(a.ip().octets()) };
            std::mem::size_of::<libc::sockaddr_in>()
        }
        std::net::SocketAddr::V6(a) => {
            let sin6 = unsafe { &mut *(&mut storage as *mut libc::sockaddr_storage as *mut libc::sockaddr_in6) };
            sin6.sin6_family = libc::AF_INET6 as libc::sa_family_t;
            sin6.sin6_port = a.port().to_be();
            sin6.sin6_addr = libc::in6_addr { s6_addr: a.ip().octets() };
            sin6.sin6_flowinfo = a.flowinfo();
            sin6.sin6_scope_id = a.scope_id();
            std::mem::size_of::<libc::sockaddr_in6>()
        }
    };
    (storage, length as libc::socklen_t)
}

/// One message, waiting for it: its whole length (more than buf holds: it
/// was cut), 0 at the end (the other end closed).
pub fn recv(fd: RawFd, buf: &mut [u8]) -> io::Result<usize> {
    loop {
        let got = unsafe { libc::recv(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len(), libc::MSG_TRUNC) };
        if got >= 0 {
            return Ok(got as usize);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// Whether fd has room for a message within timeout.
pub fn writable(fd: RawFd, timeout: Duration) -> io::Result<bool> {
    let mut fds = [libc::pollfd { fd, events: libc::POLLOUT, revents: 0 }];
    Ok(poll(&mut fds, Some(timeout))? > 0)
}

/// Whether fd has something to read (or its end) within timeout (None:
/// as long as it takes).
pub fn readable(fd: RawFd, timeout: Option<Duration>) -> io::Result<bool> {
    let mut fds = [libc::pollfd { fd, events: libc::POLLIN, revents: 0 }];
    Ok(poll(&mut fds, timeout)? > 0)
}

pub fn poll(fds: &mut [libc::pollfd], timeout: Option<Duration>) -> io::Result<usize> {
    let ms = timeout.map(|t| t.as_millis().min(i32::MAX as u128) as libc::c_int).unwrap_or(-1);
    loop {
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, ms) };
        if ready >= 0 {
            return Ok(ready as usize);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// Both directions of a socket ended: whoever waits on it wakes to its end.
pub fn shutdown(fd: RawFd) {
    unsafe { libc::shutdown(fd, libc::SHUT_RDWR) };
}

/// A thread waiting in poll() woken by another (an eventfd).
pub struct Wake(OwnedFd);

impl Wake {
    pub fn new() -> io::Result<Wake> {
        let fd = check(unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) })?;
        Ok(Wake(unsafe { OwnedFd::from_raw_fd(fd) }))
    }

    pub fn wake(&self) {
        let one: u64 = 1;
        unsafe { libc::write(self.0.as_raw_fd(), &one as *const u64 as *const libc::c_void, 8) };
    }

    pub fn clear(&self) {
        let mut count: u64 = 0;
        unsafe { libc::read(self.0.as_raw_fd(), &mut count as *mut u64 as *mut libc::c_void, 8) };
    }

    pub fn fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }
}

/// Whether an interface is one of this machine's own virtual networks (a Docker or
/// libvirt bridge, a veth): no tablet is on those, and their wide ranges (Docker's
/// /20 pools) took a Wi-Fi Direct group's address (192.168.49.1) for a network this PC
/// is on, and dialled it (20/11: two timeouts a try).
pub fn virtual_interface(name: &str) -> bool {
    name.starts_with("veth") || name.starts_with("docker") || name.starts_with("virbr")
        || std::path::Path::new(&format!("/sys/class/net/{name}/bridge")).exists()
}

/// The networks of this machine's interfaces that are up (not loopback, not its
/// own virtual ones): each as one of its addresses and its netmask.
pub fn networks() -> Vec<(std::net::IpAddr, std::net::IpAddr)> {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
    let mut found = Vec::new();
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    if unsafe { libc::getifaddrs(&mut list) } != 0 {
        return found;
    }
    let ip = |at: *const libc::sockaddr| -> Option<IpAddr> {
        if at.is_null() {
            return None;
        }
        match unsafe { (*at).sa_family } as libc::c_int {
            libc::AF_INET => Some(IpAddr::V4(Ipv4Addr::from(u32::from_be(
                unsafe { &*(at as *const libc::sockaddr_in) }.sin_addr.s_addr)))),
            libc::AF_INET6 => Some(IpAddr::V6(Ipv6Addr::from(
                unsafe { &*(at as *const libc::sockaddr_in6) }.sin6_addr.s6_addr))),
            _ => None,
        }
    };
    let mut at = list;
    while !at.is_null() {
        let entry = unsafe { &*at };
        let flags = entry.ifa_flags as libc::c_int;
        let name = if entry.ifa_name.is_null() { String::new() } else {
            unsafe { std::ffi::CStr::from_ptr(entry.ifa_name) }.to_string_lossy().into_owned()
        };
        if flags & libc::IFF_UP != 0 && flags & libc::IFF_LOOPBACK == 0 && !virtual_interface(&name) {
            if let (Some(address), Some(mask)) = (ip(entry.ifa_addr), ip(entry.ifa_netmask)) {
                found.push((address, mask));
            }
        }
        at = entry.ifa_next;
    }
    unsafe { libc::freeifaddrs(list) };
    found
}


/// What poll() is given of a socket: polled(fd, POLLIN | POLLOUT).
pub type PollFd = libc::pollfd;
pub const POLLIN: i16 = libc::POLLIN;
pub const POLLOUT: i16 = libc::POLLOUT;
pub const POLLERR: i16 = libc::POLLERR;
pub const POLLHUP: i16 = libc::POLLHUP;

pub fn polled(fd: RawFd, events: i16) -> PollFd {
    libc::pollfd { fd, events, revents: 0 }
}

/// Room each way in a socket (the system caps it).
pub fn set_buffers(fd: RawFd, bytes: usize) {
    set_int(fd, libc::SOL_SOCKET, libc::SO_SNDBUF, bytes as libc::c_int);
    set_int(fd, libc::SOL_SOCKET, libc::SO_RCVBUF, bytes as libc::c_int);
}

/// Room for what is sent, alone.
pub fn set_send_buffer(fd: RawFd, bytes: usize) {
    set_int(fd, libc::SOL_SOCKET, libc::SO_SNDBUF, bytes as libc::c_int);
}

/// The IP header's TOS (IPv4) or traffic class (IPv6).
pub fn set_tos(fd: RawFd, ipv4: bool, tos: libc::c_int) {
    if ipv4 {
        set_int(fd, libc::IPPROTO_IP, libc::IP_TOS, tos);
    } else {
        set_int(fd, libc::IPPROTO_IPV6, libc::IPV6_TCLASS, tos);
    }
}

/// No more than this not yet sent waits in the kernel (TCP_NOTSENT_LOWAT).
pub fn set_not_sent_lowat(fd: RawFd, bytes: usize) {
    const TCP_NOTSENT_LOWAT: libc::c_int = 25;  // linux/tcp.h (Android's too)
    set_int(fd, libc::IPPROTO_TCP, TCP_NOTSENT_LOWAT, bytes as libc::c_int);
}

/// What waits in a socket to go out (TIOCOUTQ), bytes.
pub fn outq(fd: RawFd) -> usize {
    let mut queued: libc::c_int = 0;
    unsafe { libc::ioctl(fd, libc::TIOCOUTQ, &mut queued) };
    queued.max(0) as usize
}

/// An accept() error that no retry mends: its socket is gone.
pub fn listener_gone(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(libc::EBADF | libc::EINVAL | libc::ENOTSOCK | libc::EFAULT))
}

/// A listener stopped: its accept() returns at once.
pub fn stop_listener(listener: &std::net::TcpListener) {
    shutdown(listener.as_raw_fd());
}

/// Two connected byte streams (a QUIC stream's bridge, a test's).
pub fn stream_pair() -> io::Result<(LocalStream, LocalStream)> {
    LocalStream::pair()
}

/// The same, for tokio (non-blocking already).
pub fn tokio_stream(stream: LocalStream) -> io::Result<tokio::net::UnixStream> {
    tokio::net::UnixStream::from_std(stream)
}
