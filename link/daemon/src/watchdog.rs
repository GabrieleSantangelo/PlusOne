//! systemd's watchdog (WatchdogSec= in the unit): a daemon that is up but
//! stuck (a lock held for ever, no thread for an app, the accept loop
//! blocked: after a suspend or not) is killed and started again, which
//! Restart=on-failure does for a process that died only. systemd hears
//! WATCHDOG=1 on $NOTIFY_SOCKET from a thread here, which says it only
//! while the daemon answers a request of its own socket, and its idle
//! thread (reap) has come round lately. Both clocks are CLOCK_MONOTONIC:
//! a suspend counts for neither.

use std::io;
use std::path::Path;
use std::time::Duration;

/// How often to say it: half of WATCHDOG_USEC (systemd's advice), if it is
/// for this process (WATCHDOG_PID, when set).
pub fn period(usec: Option<&str>, pid: Option<&str>, ours: u32) -> Option<Duration> {
    if pid.is_some_and(|pid| pid.parse::<u32>().ok() != Some(ours)) {
        return None;
    }
    let usec: u64 = usec?.parse().ok().filter(|usec| *usec > 0)?;
    Some(Duration::from_micros(usec / 2))
}

/// message to the notification socket (a path, or "@name" for an abstract one).
pub fn notify(socket: &str, message: &str) -> io::Result<()> {
    use std::os::linux::net::SocketAddrExt;
    let address = match socket.strip_prefix('@') {
        Some(name) => std::os::unix::net::SocketAddr::from_abstract_name(name.as_bytes())?,
        None => std::os::unix::net::SocketAddr::from_pathname(socket)?,
    };
    std::os::unix::net::UnixDatagram::unbound()?.send_to_addr(message.as_bytes(), &address).map(|_| ())
}

/// Whether the daemon at socket answers a request (devices) within that long.
pub fn answers(socket: &Path, within: Duration) -> Result<(), String> {
    let app = crate::api::connect(socket, within).map_err(|e| format!("no connection: {e}"))?;
    crate::api::send(std::os::fd::AsRawFd::as_raw_fd(&app), &serde_json::json!({"op": "devices"}), None)
        .map_err(|e| format!("not taking a request: {e}"))?;
    let mut buf = vec![0u8; 64 << 10];
    match crate::api::receive(std::os::fd::AsRawFd::as_raw_fd(&app), &mut buf) {
        Ok(Some(Ok((length, _)))) => serde_json::from_slice::<serde_json::Value>(&buf[..length])
            .ok().filter(|reply| reply["ok"] == true).map(|_| ()).ok_or_else(|| "an answer that is none".to_owned()),
        Ok(_) => Err("hung up on".to_owned()),
        Err(e) => Err(format!("no answer in {} s: {e}", within.as_secs())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_period_is_half_the_watchdog_for_this_process() {
        assert_eq!(period(Some("60000000"), None, 7), Some(Duration::from_secs(30)));
        assert_eq!(period(Some("60000000"), Some("7"), 7), Some(Duration::from_secs(30)));
        assert_eq!(period(Some("60000000"), Some("8"), 7), None, "another process's");
        assert_eq!(period(None, None, 7), None);
        assert_eq!(period(Some("0"), None, 7), None);
        assert_eq!(period(Some("soon"), None, 7), None);
    }

    #[test]
    fn systemd_hears_it() {
        let folder = std::env::temp_dir().join(format!("plus-one-watchdog-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        let path = folder.join("notify");
        let systemd = std::os::unix::net::UnixDatagram::bind(&path).unwrap();
        systemd.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        notify(path.to_str().unwrap(), "WATCHDOG=1").unwrap();
        let mut buf = [0u8; 64];
        let got = systemd.recv(&mut buf).unwrap();
        assert_eq!(&buf[..got], b"WATCHDOG=1");
    }

    #[test]
    fn a_daemon_that_answers_is_well_and_one_that_does_not_is_not() {
        let folder = std::env::temp_dir().join(format!("plus-one-watchdog-api-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        let path = folder.join("link");
        let listener = crate::api::listen(&path).unwrap();
        // Accepts and says nothing: a daemon whose threads are stuck.
        let held = std::thread::spawn(move || crate::api::accept(&listener).ok().flatten());
        let started = std::time::Instant::now();
        let stuck = answers(&path, Duration::from_millis(400));
        assert!(stuck.is_err(), "a daemon that says nothing is well");
        assert!(started.elapsed() < Duration::from_secs(3));
        let _ = held.join();
        assert!(answers(&folder.join("nobody"), Duration::from_millis(400)).is_err());
    }
}
