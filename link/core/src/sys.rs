//! The few system calls std has no safe way to: message sockets, poll,
//! eventfd, sending without waiting. sys/unix.rs on Linux and Android;
//! sys/windows.rs on Windows, where a message socket is a connected UDP
//! pair on the loopback and the eventfd one more.

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub use unix::*;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::*;

/// The address is in one of these networks (address, netmask).
pub fn in_networks(address: std::net::IpAddr, networks: &[(std::net::IpAddr, std::net::IpAddr)]) -> bool {
    use std::net::IpAddr;
    networks.iter().any(|(local, mask)| match (address, local, mask) {
        (IpAddr::V4(a), IpAddr::V4(l), IpAddr::V4(m)) => {
            let m = u32::from(*m);
            u32::from(a) & m == u32::from(*l) & m
        }
        (IpAddr::V6(a), IpAddr::V6(l), IpAddr::V6(m)) => {
            let m = u128::from(*m);
            u128::from(a) & m == u128::from(*l) & m
        }
        _ => false,
    })
}

/// The address is on a network this machine is on now: one learnt on
/// another network is not dialled there (15/11: 10.151.253.132, from the
/// network of before, tried at home). True when there is no telling.
pub fn on_link(address: std::net::IpAddr) -> bool {
    let networks = networks();
    networks.is_empty() || in_networks(address, &networks)
}

#[cfg(test)]
mod network_tests {
    use super::*;

    #[test]
    fn an_address_of_another_network_is_not_on_link() {
        let home = [("192.168.1.155".parse().unwrap(), "255.255.255.0".parse().unwrap()),
                    ("2a01:e11:4002:66a0::5".parse().unwrap(), "ffff:ffff:ffff:ffff::".parse().unwrap())];
        assert!(in_networks("192.168.1.112".parse().unwrap(), &home));
        assert!(in_networks("2a01:e11:4002:66a0:1e4d::1".parse().unwrap(), &home));
        assert!(!in_networks("10.151.253.132".parse().unwrap(), &home));
        assert!(!in_networks("2a01:e11:4002:66a1::1".parse().unwrap(), &home));
        assert!(!in_networks("192.168.1.112".parse().unwrap(), &[]));
    }

    #[test]
    fn this_machines_networks_are_read() {
        // Whatever is up here: each address is on its own network.
        for (address, _mask) in networks() {
            assert!(on_link(address));
        }
    }

    #[test]
    #[cfg(unix)]
    fn a_dockers_bridge_or_a_veth_is_no_network_of_a_tablet() {
        assert!(virtual_interface("veth1a2b3c") && virtual_interface("docker0") && virtual_interface("virbr0"));
        assert!(!virtual_interface("wlan0") && !virtual_interface("p2p-wlan0-0") && !virtual_interface("enx3c52a17783d6"));
    }
}
