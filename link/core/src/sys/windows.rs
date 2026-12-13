//! sys.rs on Windows. Winsock has no message socket pair (AF_UNIX there is
//! a stream only): a channel's two ends are UDP sockets on the loopback,
//! each connected to the other (one write, one message, as SOCK_SEQPACKET;
//! a connected UDP socket takes datagrams from its peer alone). Its end is
//! an empty datagram, as a SOCK_SEQPACKET's end reads 0: sent by
//! shutdown() and as an end is dropped, never a message of a channel
//! (nothing sends an empty one). The eventfd is such a pair too.
//!
//! Sockets are polled with WSAPoll. A message socket is non-blocking, and
//! sending to it with wait waits in WSAPoll for room.

use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpListener, TcpStream, UdpSocket};
use std::time::Duration;
use windows_sys::Win32::Networking::WinSock as ws;

pub use std::os::windows::io::{AsRawSocket, FromRawSocket, OwnedSocket, RawSocket};

/// A socket as Unix's file descriptors are named across the link's code.
pub type RawFd = RawSocket;
pub type LocalStream = TcpStream;

/// A socket's raw handle (Unix's AsRawFd, for every socket of std's).
pub trait AsRawFd {
    fn as_raw_fd(&self) -> RawFd;
}

impl<T: AsRawSocket> AsRawFd for T {
    fn as_raw_fd(&self) -> RawFd {
        self.as_raw_socket()
    }
}

pub trait FromRawFd {
    /// # Safety
    /// fd is an open socket, owned by no one else.
    unsafe fn from_raw_fd(fd: RawFd) -> Self;
}

impl<T: FromRawSocket> FromRawFd for T {
    unsafe fn from_raw_fd(fd: RawFd) -> T {
        T::from_raw_socket(fd)
    }
}

/// A socket owned: closed when dropped, its peer told the end first (an
/// empty datagram: a message socket's end, as a SOCK_SEQPACKET's close).
pub struct OwnedFd(OwnedSocket);

impl OwnedFd {
    pub fn try_clone(&self) -> io::Result<OwnedFd> {
        Ok(OwnedFd(self.0.try_clone()?))
    }
}

impl AsRawSocket for OwnedFd {
    fn as_raw_socket(&self) -> RawSocket {
        self.0.as_raw_socket()
    }
}

impl FromRawSocket for OwnedFd {
    unsafe fn from_raw_socket(socket: RawSocket) -> OwnedFd {
        OwnedFd(OwnedSocket::from_raw_socket(socket))
    }
}

impl From<UdpSocket> for OwnedFd {
    fn from(udp: UdpSocket) -> OwnedFd {
        OwnedFd(udp.into())
    }
}

impl From<OwnedFd> for UdpSocket {
    fn from(fd: OwnedFd) -> UdpSocket {
        let fd = std::mem::ManuallyDrop::new(fd);
        unsafe { UdpSocket::from_raw_socket(fd.0.as_raw_socket()) }
    }
}

impl Drop for OwnedFd {
    fn drop(&mut self) {
        if is_datagram(self.as_raw_socket()) {
            unsafe { ws::send(self.as_raw_socket() as ws::SOCKET, std::ptr::null(), 0, 0) };
        }
    }
}

fn socket(fd: RawFd) -> ws::SOCKET {
    fd as ws::SOCKET
}

fn last_error() -> io::Error {
    io::Error::from_raw_os_error(unsafe { ws::WSAGetLastError() })
}

fn is_datagram(fd: RawFd) -> bool {
    let mut kind: i32 = 0;
    let mut length = std::mem::size_of::<i32>() as i32;
    let got = unsafe { ws::getsockopt(socket(fd), ws::SOL_SOCKET, ws::SO_TYPE, &mut kind as *mut i32 as *mut u8, &mut length) };
    got == 0 && kind == ws::SOCK_DGRAM as i32
}

pub fn set_int(fd: RawFd, level: i32, name: i32, value: i32) -> bool {
    unsafe {
        ws::setsockopt(socket(fd), level, name, &value as *const i32 as *const u8, std::mem::size_of::<i32>() as i32) == 0
    }
}

fn set_nonblocking(fd: RawFd) -> io::Result<()> {
    let mut on: u32 = 1;
    if unsafe { ws::ioctlsocket(socket(fd), ws::FIONBIO, &mut on) } != 0 {
        return Err(last_error());
    }
    Ok(())
}

/// A UDP socket's sends to a port that is not there make its next receive
/// fail (WSAECONNRESET): not on these, whose end is told otherwise.
fn no_connreset(fd: RawFd) {
    const SIO_UDP_CONNRESET: u32 = 0x9800000C;
    let mut off: u32 = 0;
    let mut returned: u32 = 0;
    unsafe {
        ws::WSAIoctl(socket(fd), SIO_UDP_CONNRESET, &mut off as *mut u32 as *mut core::ffi::c_void, 4,
                     std::ptr::null_mut(), 0, &mut returned, std::ptr::null_mut(), None);
    }
}

fn loopback_pair(buffer: usize) -> io::Result<(UdpSocket, UdpSocket)> {
    let any = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0);
    let (a, b) = (UdpSocket::bind(any)?, UdpSocket::bind(any)?);
    a.connect(b.local_addr()?)?;
    b.connect(a.local_addr()?)?;
    for udp in [&a, &b] {
        set_buffers(udp.as_raw_fd(), buffer);
        set_nonblocking(udp.as_raw_fd())?;
        no_connreset(udp.as_raw_fd());
    }
    Ok((a, b))
}

/// Two connected message sockets (one write, one message), each with room
/// for this many bytes queued.
pub fn seqpacket_pair(buffer: usize) -> io::Result<(OwnedFd, OwnedFd)> {
    let (a, b) = loopback_pair(buffer)?;
    Ok((OwnedFd::from(a), OwnedFd::from(b)))
}

/// One message; with wait false, WouldBlock when there is no room.
pub fn send(fd: RawFd, data: &[u8], wait: bool) -> io::Result<usize> {
    loop {
        let sent = unsafe { ws::send(socket(fd), data.as_ptr(), data.len().min(i32::MAX as usize) as i32, 0) };
        if sent >= 0 {
            return Ok(sent as usize);
        }
        let error = last_error();
        match error.raw_os_error() {
            Some(ws::WSAEWOULDBLOCK) if wait => {
                writable(fd, Duration::from_millis(100))?;
            }
            Some(ws::WSAEINTR) => {}
            _ => return Err(error),
        }
    }
}

/// One datagram to an address (a UDP path's socket: Winsock's sendto does
/// not wait for room on UDP; what finds none is dropped, as on Linux).
pub fn send_to(fd: RawFd, data: &[u8], to: &SocketAddr) -> io::Result<usize> {
    let (address, length) = sockaddr(to);
    let sent = unsafe {
        ws::sendto(socket(fd), data.as_ptr(), data.len() as i32, 0,
                   &address as *const ws::SOCKADDR_STORAGE as *const ws::SOCKADDR, length)
    };
    if sent < 0 { Err(last_error()) } else { Ok(sent as usize) }
}

pub(crate) fn sockaddr(address: &SocketAddr) -> (ws::SOCKADDR_STORAGE, i32) {
    let mut storage: ws::SOCKADDR_STORAGE = unsafe { std::mem::zeroed() };
    let length = match address {
        SocketAddr::V4(a) => {
            let sin = unsafe { &mut *(&mut storage as *mut ws::SOCKADDR_STORAGE as *mut ws::SOCKADDR_IN) };
            sin.sin_family = ws::AF_INET;
            sin.sin_port = a.port().to_be();
            sin.sin_addr.S_un.S_addr = u32::from_ne_bytes(a.ip().octets());
            std::mem::size_of::<ws::SOCKADDR_IN>()
        }
        SocketAddr::V6(a) => {
            let sin6 = unsafe { &mut *(&mut storage as *mut ws::SOCKADDR_STORAGE as *mut ws::SOCKADDR_IN6) };
            sin6.sin6_family = ws::AF_INET6;
            sin6.sin6_port = a.port().to_be();
            sin6.sin6_addr.u.Byte = a.ip().octets();
            sin6.sin6_flowinfo = a.flowinfo();
            sin6.Anonymous.sin6_scope_id = a.scope_id();
            std::mem::size_of::<ws::SOCKADDR_IN6>()
        }
    };
    (storage, length as i32)
}

/// One message, waiting for it: its whole length (more than buf holds: it
/// was cut), 0 at the end (the other end closed).
pub fn recv(fd: RawFd, buf: &mut [u8]) -> io::Result<usize> {
    loop {
        let got = unsafe { ws::recv(socket(fd), buf.as_mut_ptr(), buf.len().min(i32::MAX as usize) as i32, 0) };
        if got >= 0 {
            return Ok(got as usize);
        }
        let error = last_error();
        match error.raw_os_error() {
            // Cut: more than buf holds (Linux's MSG_TRUNC says how much; here, more).
            Some(ws::WSAEMSGSIZE) => return Ok(buf.len() + 1),
            Some(ws::WSAEWOULDBLOCK) => {
                readable(fd, None)?;
            }
            Some(ws::WSAECONNRESET) | Some(ws::WSAESHUTDOWN) | Some(ws::WSAENOTSOCK) => return Ok(0),
            Some(ws::WSAEINTR) => {}
            _ => return Err(error),
        }
    }
}

/// Whether fd has room for a message within timeout.
pub fn writable(fd: RawFd, timeout: Duration) -> io::Result<bool> {
    let mut fds = [polled(fd, POLLOUT)];
    Ok(poll(&mut fds, Some(timeout))? > 0)
}

/// Whether fd has something to read (or its end) within timeout (None:
/// as long as it takes).
pub fn readable(fd: RawFd, timeout: Option<Duration>) -> io::Result<bool> {
    let mut fds = [polled(fd, POLLIN)];
    Ok(poll(&mut fds, timeout)? > 0)
}

/// What poll() is given of a socket: polled(fd, POLLIN | POLLOUT).
pub type PollFd = ws::WSAPOLLFD;
pub const POLLIN: i16 = ws::POLLRDNORM as i16;
pub const POLLOUT: i16 = ws::POLLWRNORM as i16;
pub const POLLERR: i16 = ws::POLLERR as i16;
pub const POLLHUP: i16 = ws::POLLHUP as i16;

pub fn polled(fd: RawFd, events: i16) -> PollFd {
    ws::WSAPOLLFD { fd: socket(fd), events, revents: 0 }
}

pub fn poll(fds: &mut [PollFd], timeout: Option<Duration>) -> io::Result<usize> {
    let ms = timeout.map(|t| t.as_millis().min(i32::MAX as u128) as i32).unwrap_or(-1);
    loop {
        let ready = unsafe { ws::WSAPoll(fds.as_mut_ptr(), fds.len() as u32, ms) };
        if ready >= 0 {
            return Ok(ready as usize);
        }
        let error = last_error();
        if error.raw_os_error() != Some(ws::WSAEINTR) {
            return Err(error);
        }
    }
}

/// Both directions of a socket ended: whoever waits on it wakes to its end
/// (a message socket's peer: an empty datagram; a listener: closed under
/// its accept(), which Winsock's shutdown does not wake).
pub fn shutdown(fd: RawFd) {
    if is_datagram(fd) {
        unsafe { ws::send(socket(fd), std::ptr::null(), 0, 0) };
    } else {
        unsafe { ws::shutdown(socket(fd), ws::SD_BOTH) };
    }
}

/// A thread waiting in poll() woken by another (one more loopback pair: a
/// byte to wake, read away to clear).
pub struct Wake(UdpSocket, UdpSocket);

impl Wake {
    pub fn new() -> io::Result<Wake> {
        let (a, b) = loopback_pair(64 << 10)?;
        Ok(Wake(a, b))
    }

    pub fn wake(&self) {
        let _ = self.1.send(&[1]);
    }

    pub fn clear(&self) {
        let mut buf = [0u8; 64];
        while self.0.recv(&mut buf).is_ok() {}
    }

    pub fn fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }
}

/// Whether an interface is one of this machine's own virtual networks
/// (Hyper-V's and WSL's switches, VirtualBox's, VMware's, Docker's): no
/// tablet is on those.
pub fn virtual_interface(name: &str) -> bool {
    let name = name.to_lowercase();
    ["vethernet", "virtualbox", "vmware", "hyper-v", "wsl", "docker", "loopback"].iter().any(|v| name.contains(v))
}

/// The networks of this machine's interfaces that are up (not loopback, not its
/// own virtual ones): each as one of its addresses and its netmask.
pub fn networks() -> Vec<(std::net::IpAddr, std::net::IpAddr)> {
    let Ok(interfaces) = if_addrs::get_if_addrs() else { return Vec::new() };
    interfaces.into_iter()
        .filter(|i| !i.is_loopback() && !virtual_interface(&i.name))
        .map(|i| match i.addr {
            if_addrs::IfAddr::V4(a) => (a.ip.into(), a.netmask.into()),
            if_addrs::IfAddr::V6(a) => (a.ip.into(), a.netmask.into()),
        })
        .collect()
}

/// Room each way in a socket.
pub fn set_buffers(fd: RawFd, bytes: usize) {
    set_int(fd, ws::SOL_SOCKET, ws::SO_SNDBUF, bytes as i32);
    set_int(fd, ws::SOL_SOCKET, ws::SO_RCVBUF, bytes as i32);
}

/// Room for what is sent, alone.
pub fn set_send_buffer(fd: RawFd, bytes: usize) {
    set_int(fd, ws::SOL_SOCKET, ws::SO_SNDBUF, bytes as i32);
}

/// The IP header's TOS (IPv4) or traffic class (IPv6): Windows ignores
/// IP_TOS from a program (its QoS policies set DSCP); asked all the same.
pub fn set_tos(fd: RawFd, ipv4: bool, tos: i32) {
    if ipv4 {
        set_int(fd, ws::IPPROTO_IP, ws::IP_TOS, tos);
    } else {
        set_int(fd, ws::IPPROTO_IPV6, ws::IPV6_TCLASS, tos);
    }
}

/// TCP_NOTSENT_LOWAT: none on Windows (its send buffer grows by itself;
/// what waits is told by the session's own queue).
pub fn set_not_sent_lowat(_fd: RawFd, _bytes: usize) {}

/// What waits in a socket to go out: Winsock does not say.
pub fn outq(_fd: RawFd) -> usize {
    0
}

/// An accept() error that no retry mends: its socket is gone.
pub fn listener_gone(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(ws::WSAENOTSOCK | ws::WSAEINVAL | ws::WSAEFAULT | ws::WSAEINTR))
}

/// A listener stopped: Winsock's shutdown does not wake its accept(), a
/// connection to it does (its loop then sees the node closed).
pub fn stop_listener(listener: &TcpListener) {
    shutdown(listener.as_raw_fd());
    if let Ok(mut address) = listener.local_addr() {
        if address.ip().is_unspecified() {
            address.set_ip(if address.is_ipv4() { Ipv4Addr::LOCALHOST.into() } else { std::net::Ipv6Addr::LOCALHOST.into() });
        }
        let _ = TcpStream::connect_timeout(&address, Duration::from_millis(200));
    }
}

/// Two connected byte streams (a QUIC stream's bridge, a test's): a TCP
/// connection on the loopback, its far end checked to be the one that
/// dialled (no other program's).
pub fn stream_pair() -> io::Result<(LocalStream, LocalStream)> {
    let listener = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))?;
    let dialled = TcpStream::connect(listener.local_addr()?)?;
    let ours = dialled.local_addr()?;
    loop {
        let (accepted, from) = listener.accept()?;
        if from == ours {
            let _ = accepted.set_nodelay(true);
            let _ = dialled.set_nodelay(true);
            return Ok((dialled, accepted));
        }
    }
}

/// The same, for tokio (non-blocking already).
pub fn tokio_stream(stream: LocalStream) -> io::Result<tokio::net::TcpStream> {
    tokio::net::TcpStream::from_std(stream)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pair_carries_messages_whole_and_its_end() {
        let (a, b) = seqpacket_pair(1 << 20).unwrap();
        send(a.as_raw_fd(), b"one", true).unwrap();
        send(a.as_raw_fd(), &[7u8; 1300], true).unwrap();
        let mut buf = [0u8; 2048];
        assert!(readable(b.as_raw_fd(), Some(Duration::from_secs(1))).unwrap());
        assert_eq!(recv(b.as_raw_fd(), &mut buf).unwrap(), 3);
        assert_eq!(&buf[..3], b"one");
        assert_eq!(recv(b.as_raw_fd(), &mut buf).unwrap(), 1300);
        // Cut: more than the buffer holds.
        send(a.as_raw_fd(), &[1u8; 100], true).unwrap();
        assert!(recv(b.as_raw_fd(), &mut buf[..10]).unwrap() > 10);
        // Dropped: the other end reads its end.
        drop(a);
        assert!(readable(b.as_raw_fd(), Some(Duration::from_secs(1))).unwrap());
        assert_eq!(recv(b.as_raw_fd(), &mut buf).unwrap(), 0);
    }

    #[test]
    fn shutdown_tells_the_end_too() {
        let (a, b) = seqpacket_pair(1 << 16).unwrap();
        shutdown(a.as_raw_fd());
        let mut buf = [0u8; 16];
        assert_eq!(recv(b.as_raw_fd(), &mut buf).unwrap(), 0);
    }

    #[test]
    fn a_wake_wakes_a_poll() {
        let wake = Wake::new().unwrap();
        let mut fds = [polled(wake.fd(), POLLIN)];
        assert_eq!(poll(&mut fds, Some(Duration::ZERO)).unwrap(), 0);
        wake.wake();
        wake.wake();
        let mut fds = [polled(wake.fd(), POLLIN)];
        assert_eq!(poll(&mut fds, Some(Duration::from_secs(1))).unwrap(), 1);
        wake.clear();
        let mut fds = [polled(wake.fd(), POLLIN)];
        assert_eq!(poll(&mut fds, Some(Duration::ZERO)).unwrap(), 0);
    }

    #[test]
    fn hyper_v_and_wsl_switches_are_no_network_of_a_tablet() {
        assert!(virtual_interface("vEthernet (WSL (Hyper-V firewall))") && virtual_interface("VirtualBox Host-Only Network"));
        assert!(!virtual_interface("Wi-Fi") && !virtual_interface("Ethernet 2"));
    }

    #[test]
    fn a_stream_pair_is_connected_both_ways() {
        use std::io::{Read, Write};
        let (mut a, mut b) = stream_pair().unwrap();
        a.write_all(b"hello").unwrap();
        let mut buf = [0u8; 5];
        b.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"hello");
    }
}
