//! The kernel's word that an address or a link changed (rtnetlink: a
//! socket joined to RTMGRP_LINK and RTMGRP_IPV4_IFADDR), for the daemon to
//! rediscover the tablets at once: the user may not run an app at the
//! moment the PC changes network. The thread reading it sleeps in poll():
//! nothing runs while the networks stay as they are.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::time::Duration;

const RTMGRP_LINK: u32 = 1;
const RTMGRP_IPV4_IFADDR: u32 = 0x10;
/// Changes come in bursts (a link up, its address, its route): one answer
/// for each burst, this long after its last.
pub const QUIET: Duration = Duration::from_secs(1);

pub struct Watch(OwnedFd);

impl Watch {
    pub fn open() -> io::Result<Watch> {
        let fd = unsafe { libc::socket(libc::AF_NETLINK, libc::SOCK_RAW | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK, libc::NETLINK_ROUTE) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let socket = unsafe { OwnedFd::from_raw_fd(fd) };
        let mut address: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
        address.nl_family = libc::AF_NETLINK as libc::sa_family_t;
        address.nl_groups = RTMGRP_LINK | RTMGRP_IPV4_IFADDR;
        let bound = unsafe {
            libc::bind(fd, &address as *const libc::sockaddr_nl as *const libc::sockaddr,
                       std::mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t)
        };
        if bound < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Watch(socket))
    }

    /// Whether something came within timeout (None: as long as it takes),
    /// all that was there read. Too much for the socket (ENOBUFS: some was
    /// lost) is news too.
    pub fn wait(&self, timeout: Option<Duration>) -> io::Result<bool> {
        let mut fds = [libc::pollfd { fd: self.0.as_raw_fd(), events: libc::POLLIN, revents: 0 }];
        if plusone_link::sys::poll(&mut fds, timeout)? == 0 {
            return Ok(false);
        }
        let mut buf = [0u8; 8192];
        loop {
            let got = unsafe { libc::recv(self.0.as_raw_fd(), buf.as_mut_ptr() as *mut libc::c_void, buf.len(), libc::MSG_DONTWAIT) };
            if got < 0 {
                let error = io::Error::last_os_error();
                return match error.kind() {
                    io::ErrorKind::WouldBlock => Ok(true),
                    io::ErrorKind::Interrupted => continue,
                    _ if error.raw_os_error() == Some(libc::ENOBUFS) => Ok(true),
                    _ => Err(error),
                };
            }
            if got == 0 {
                return Ok(true);
            }
        }
    }

    /// Until the networks stopped changing: the first change, then QUIET
    /// without another.
    pub fn changed(&self) -> io::Result<()> {
        while !self.wait(None)? {}
        while self.wait(Some(QUIET))? {}
        Ok(())
    }
}

/// The networks this machine is on, as what a change of is told from
/// another: each IPv4 address with its mask (a new address on the same
/// network breaks the connections from the old), each IPv6 network by its
/// prefix (its temporary addresses come and go all day).
pub fn snapshot(networks: &[(std::net::IpAddr, std::net::IpAddr)]) -> Vec<String> {
    use std::net::IpAddr;
    let mut found: Vec<String> = networks.iter().map(|(address, mask)| match (address, mask) {
        (IpAddr::V6(a), IpAddr::V6(m)) => format!("{}/{}", Into::<std::net::Ipv6Addr>::into(u128::from(*a) & u128::from(*m)), m),
        _ => format!("{address}/{mask}"),
    }).collect();
    found.sort();
    found.dedup();
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_change_of_address_is_a_change_but_a_new_temporary_ipv6_address_is_not() {
        let v4 = |a: &str| (a.parse().unwrap(), "255.255.255.0".parse().unwrap());
        let v6 = |a: &str| (a.parse().unwrap(), "ffff:ffff:ffff:ffff::".parse().unwrap());
        let before = snapshot(&[v4("192.168.1.5"), v6("2a01:e11:4002:66a0::5")]);
        assert_eq!(before, snapshot(&[v6("2a01:e11:4002:66a0:aaaa:bbbb:cccc:dddd"), v4("192.168.1.5"), v6("2a01:e11:4002:66a0::6")]));
        assert_ne!(before, snapshot(&[v4("192.168.1.6"), v6("2a01:e11:4002:66a0::5")]), "a new lease");
        assert_ne!(before, snapshot(&[v4("10.0.0.5")]), "another network");
        assert_ne!(before, snapshot(&[]), "none");
    }

    #[test]
    fn nothing_comes_while_the_networks_stay() {
        // (Where netlink is allowed at all: a sandbox may refuse the socket.)
        let Ok(watch) = Watch::open() else { return };
        // Anything this machine changes meanwhile is a change: only drained here.
        let _ = watch.wait(Some(Duration::from_millis(20)));
        let started = std::time::Instant::now();
        let _ = watch.wait(Some(Duration::from_millis(100)));
        assert!(started.elapsed() < Duration::from_secs(2));
    }
}
