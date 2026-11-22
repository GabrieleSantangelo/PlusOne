//! Two nodes on loopback: a PC and a tablet, paired with each other.

use plusone_link::{Class, Event, Identity, Node, Paired};
use std::net::SocketAddr;
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

const WAIT: Option<Duration> = Some(Duration::from_secs(5));

fn identity() -> (Identity, String) {
    let made = rcgen::generate_simple_self_signed(vec!["plus-one".into()]).unwrap();
    let identity = Identity::new(made.cert.der().to_vec(), made.key_pair.serialize_der()).unwrap();
    let fingerprint = identity.fingerprint();
    (identity, fingerprint)
}

fn trusting(fingerprint: &str) -> Paired {
    let fingerprint = fingerprint.to_owned();
    Arc::new(move |seen: &str| seen == fingerprint)
}

/// A tablet that echoes every message on "echo" channels, and a PC; the
/// tablet's address.
fn pair() -> (Node, Node, SocketAddr) {
    let (pc_id, pc_fp) = identity();
    let (tablet_id, tablet_fp) = identity();
    let tablet = Node::new("tablet", &tablet_id, trusting(&pc_fp)).unwrap();
    tablet.serve("echo", 1, |incoming| {
        let mut buf = vec![0u8; 1 << 20];
        while let Ok(Some(n)) = incoming.channel.recv(&mut buf, None) {
            if n == 0 || incoming.channel.send(&buf[..n]).is_err() {
                break;
            }
        }
    });
    let address = tablet.listen("127.0.0.1:0".parse().unwrap()).unwrap();
    let pc = Node::new("pc", &pc_id, trusting(&tablet_fp)).unwrap();
    (pc, tablet, address)
}

#[test]
fn hello_says_names_and_features() {
    let (pc, _tablet, address) = pair();
    let session = pc.connect(address, Duration::from_secs(2)).unwrap();
    assert_eq!(session.name, "tablet");
    assert_eq!(session.features()["echo"], 1);
}

#[test]
fn the_tablet_tells_where_it_can_be_dialled_and_when_that_changes() {
    let (pc, tablet, address) = pair();
    let (events, told) = mpsc::channel();
    pc.on_event(move |event| {
        if let Event::Net(session) = event {
            let _ = events.send(session.addresses());
        }
    });
    // Before the session: told with it. What cannot be dialled is dropped.
    tablet.set_addresses(vec!["192.168.7.7".parse().unwrap(), "127.0.0.1".parse().unwrap(), "fe80::1".parse().unwrap(),
                              "2001:db8::7".parse().unwrap()]);
    let session = pc.connect(address, Duration::from_secs(2)).unwrap();
    let port = address.port();
    let first = told.recv_timeout(Duration::from_secs(2)).expect("never told");
    assert_eq!(first, vec![SocketAddr::new("192.168.7.7".parse().unwrap(), port),
                           SocketAddr::new("2001:db8::7".parse().unwrap(), port)]);
    assert_eq!(session.addresses(), first);
    // Told again when the networks change, not when they do not.
    tablet.set_addresses(vec!["192.168.7.7".parse().unwrap(), "2001:db8::7".parse().unwrap()]);
    tablet.set_addresses(vec!["10.1.2.3".parse().unwrap()]);
    let second = told.recv_timeout(Duration::from_secs(2)).expect("the change never told");
    assert_eq!(second, vec![SocketAddr::new("10.1.2.3".parse().unwrap(), port)]);
    assert!(told.recv_timeout(Duration::from_millis(300)).is_err(), "told again with nothing changed");
    // On no network: nothing told (the PC keeps the old, which it dials only on a network it is on).
    tablet.set_addresses(Vec::new());
    assert!(told.recv_timeout(Duration::from_millis(300)).is_err());
    assert_eq!(session.addresses().len(), 1);
}

#[test]
fn a_device_that_never_says_has_no_addresses() {
    let (pc, _tablet, address) = pair();
    let session = pc.connect(address, Duration::from_secs(2)).unwrap();
    std::thread::sleep(Duration::from_millis(200));
    assert!(session.addresses().is_empty());
}

#[test]
fn features_served_later_are_told() {
    let (pc, tablet, address) = pair();
    let session = pc.connect(address, Duration::from_secs(2)).unwrap();
    tablet.serve("speakers", 3, |_| {});
    let started = Instant::now();
    while session.features()["speakers"] != 3 {
        assert!(started.elapsed() < Duration::from_secs(2), "never told");
        std::thread::sleep(Duration::from_millis(10));
    }
    tablet.unserve("speakers");
    std::thread::sleep(Duration::from_millis(200));
    assert!(session.features().get("speakers").is_none());
    assert!(session.open("speakers", "pcm", Class::Realtime).is_err());
}

#[test]
fn control_messages_both_ways_in_order() {
    let (pc, _tablet, address) = pair();
    let session = pc.connect(address, Duration::from_secs(2)).unwrap();
    let channel = session.open("echo", "test", Class::Control).unwrap();
    let big = vec![7u8; 200 << 10];
    let mut buf = vec![0u8; 1 << 20];
    for i in 0..50u8 {
        let message: &[u8] = if i == 25 { &big } else { std::slice::from_ref(&i) };
        channel.send(message).unwrap();
        let n = channel.recv(&mut buf, WAIT).unwrap().unwrap();
        assert_eq!(&buf[..n], message);
    }
}

#[test]
fn a_big_transfer_never_runs_ahead_of_the_stream() {
    let (pc, tablet, address) = pair();
    let (got, total) = mpsc::channel();
    tablet.serve("slow", 1, move |incoming| {
        let mut buf = vec![0u8; 1 << 20];
        let mut bytes = 0;
        while let Ok(Some(n)) = incoming.channel.recv(&mut buf, None) {
            if n == 0 {
                break;
            }
            bytes += n;
            std::thread::sleep(Duration::from_millis(5));  // a slow reader: the stream backs up
        }
        let _ = got.send(bytes);
    });
    let session = pc.connect(address, Duration::from_secs(2)).unwrap();
    let channel = session.open("slow", "control", Class::Control).unwrap();
    let chunk = vec![7u8; 64 << 10];
    let mut most = 0;
    for _ in 0..64 {
        channel.send(&chunk).unwrap();
        most = most.max(session.queued());
    }
    drop(channel);
    assert_eq!(total.recv_timeout(Duration::from_secs(10)).unwrap(), 64 * chunk.len());
    // Never more queued than a realtime packet may wait behind on a stream.
    assert!(most <= 256 << 10, "{most} bytes queued");
}

#[test]
fn a_transfer_backed_up_on_the_stream_is_no_wait_for_realtime_on_udp() {
    // Over datagrams, what is queued is what realtime waits behind: the
    // stream's backlog (a slow reader, up to a channel's allowance) is not.
    // Before this the desktop saw it, left every frame out until the
    // transfer was done, and no keyframe fitted.
    let (pc, tablet, address) = pair();
    tablet.serve("slow", 1, |incoming| {
        let mut buf = vec![0u8; 1 << 20];
        while let Ok(Some(n)) = incoming.channel.recv(&mut buf, None) {
            if n == 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    });
    let session = pc.connect(address, Duration::from_secs(2)).unwrap();
    until("UDP proven", || session.rtt().is_some());
    let channel = session.open("slow", "control", Class::Control).unwrap();
    let chunk = vec![7u8; 64 << 10];
    let mut most = 0;
    for _ in 0..48 {
        channel.send(&chunk).unwrap();
        most = most.max(session.queued());
    }
    assert!(most <= 32 << 10, "{most} bytes counted as queued behind a transfer, on UDP");
}

#[test]
fn realtime_goes_over_udp_once_proven() {
    let (pc, _tablet, address) = pair();
    let session = pc.connect(address, Duration::from_secs(2)).unwrap();
    let channel = session.open("echo", "video", Class::Realtime).unwrap();
    let mut buf = [0u8; 2048];
    // At once, before any pong: over the stream.
    channel.send(b"early").unwrap();
    assert_eq!(channel.recv(&mut buf, WAIT).unwrap(), Some(5));
    let started = Instant::now();
    while session.rtt().is_none() {
        assert!(started.elapsed() < Duration::from_secs(2), "UDP never proven");
        std::thread::sleep(Duration::from_millis(20));
    }
    let mut got = 0;
    for i in 0..500u32 {
        let mut packet = vec![0u8; 1200];
        packet[..4].copy_from_slice(&i.to_be_bytes());
        channel.send(&packet).unwrap();
        if let Some(n) = channel.recv(&mut buf, Some(Duration::from_millis(200))).unwrap() {
            assert_eq!(n, 1200);
            got += 1;
        }
    }
    assert!(got >= 495, "{got} of 500 came back");
    // Too big for a datagram: dropped, counted.
    channel.send(&[0u8; 1423]).unwrap();
    assert_eq!(channel.recv(&mut buf, Some(Duration::from_millis(300))).unwrap(), None);
    assert!(session.dropped() >= 1);
}

#[test]
fn a_feature_not_served_is_refused() {
    let (pc, _tablet, address) = pair();
    let session = pc.connect(address, Duration::from_secs(2)).unwrap();
    let error = session.open("camera", "video", Class::Realtime).err().unwrap();
    assert!(error.contains("not served"), "{error}");
}

#[test]
fn an_unpaired_device_gets_no_session() {
    let (_pc, _tablet, address) = pair();
    let (stranger_id, _) = identity();
    let stranger = Node::new("stranger", &stranger_id, Arc::new(|_: &str| true)).unwrap();
    assert!(stranger.connect(address, Duration::from_secs(2)).is_err());
}

#[test]
fn closing_a_channel_ends_it_on_the_other_side() {
    let (pc, tablet, address) = pair();
    let (opened, heard) = mpsc::channel();
    tablet.serve("sink", 1, move |incoming| {
        let mut buf = [0u8; 64];
        let mut ended = false;
        while let Ok(Some(n)) = incoming.channel.recv(&mut buf, WAIT) {
            if n == 0 {
                ended = true;
                break;
            }
        }
        opened.send(ended).unwrap();
    });
    let session = pc.connect(address, Duration::from_secs(2)).unwrap();
    let channel = session.open("sink", "x", Class::Control).unwrap();
    channel.send(b"one").unwrap();
    drop(channel);
    assert_eq!(heard.recv_timeout(Duration::from_secs(5)), Ok(true));
}

#[test]
fn a_session_closed_ends_its_channels_and_says_so() {
    let (pc, _tablet, address) = pair();
    let (events, gone) = mpsc::channel();
    pc.on_event(move |event| {
        if let Event::Gone(peer, reason) = event {
            let _ = events.send((peer, reason));
        }
    });
    let session = pc.connect(address, Duration::from_secs(2)).unwrap();
    let channel = session.open("echo", "x", Class::Realtime).unwrap();
    session.close();
    let mut buf = [0u8; 64];
    assert_eq!(channel.recv(&mut buf, WAIT).unwrap(), Some(0));
    let (peer, _) = gone.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(peer, session.peer);
    assert!(pc.session(&session.peer).is_none());
}

#[test]
fn the_tablet_hears_the_pc_go() {
    let (pc, tablet, address) = pair();
    let (events, gone) = mpsc::channel();
    tablet.on_event(move |event| {
        if let Event::Gone(_, reason) = event {
            let _ = events.send(reason);
        }
    });
    let session = pc.connect(address, Duration::from_secs(2)).unwrap();
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(tablet.sessions().len(), 1);
    session.close();
    gone.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(tablet.sessions().is_empty());
}

#[test]
fn a_second_connection_goes_on_with_the_session() {
    let (pc, tablet, address) = pair();
    let first = pc.connect(address, Duration::from_secs(2)).unwrap();
    std::thread::sleep(Duration::from_millis(100));
    let second = pc.connect(address, Duration::from_secs(2)).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    assert!(Arc::ptr_eq(&first, &second), "the same session");
    assert!(!first.is_closed());
    assert_eq!(tablet.sessions().len(), 1);
}

fn until(what: &str, done: impl Fn() -> bool) {
    let started = Instant::now();
    while !done() {
        assert!(started.elapsed() < Duration::from_secs(8), "{what}: not in time");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_transfer_one_way_on_a_stream_goes_as_fast_as_the_stream() {
    // The cable: a stream whose buffers fill at once. What is queued while
    // it is full goes as soon as there is room, not at the next ping.
    let (pc, tablet, _address) = pair();
    let (got, total) = mpsc::channel();
    tablet.serve("sink", 1, move |incoming| {
        let mut buf = vec![0u8; 1 << 20];
        let mut bytes = 0;
        while let Ok(Some(n)) = incoming.channel.recv(&mut buf, None) {
            if n == 0 {
                break;
            }
            bytes += n;
        }
        let _ = got.send(bytes);
    });
    let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
    for end in [&a, &b] {
        use std::os::unix::io::AsRawFd;
        plusone_link::sys::set_int(end.as_raw_fd(), libc::SOL_SOCKET, libc::SO_SNDBUF, 16 << 10);
        plusone_link::sys::set_int(end.as_raw_fd(), libc::SOL_SOCKET, libc::SO_RCVBUF, 16 << 10);
    }
    let accepter = tablet.clone();
    std::thread::spawn(move || accepter.accept_stream(Box::new(b), "usb").map(|_| ()));
    let session = pc.connect_stream(Box::new(a), "usb").unwrap();
    let channel = session.open("sink", "control", Class::Control).unwrap();
    let chunk = vec![7u8; 64 << 10];
    let started = Instant::now();
    for _ in 0..128 {
        channel.send(&chunk).unwrap();
    }
    drop(channel);
    assert_eq!(total.recv_timeout(Duration::from_secs(30)).unwrap(), 128 * chunk.len());
    assert!(started.elapsed() < Duration::from_secs(3), "8 MiB in {:?}", started.elapsed());
}

#[test]
fn realtime_goes_ahead_of_a_big_transfer_on_a_stream() {
    // A cable of about 20 MB/s one way (the PC's writes), a big transfer
    // on it: realtime and input go ahead of it, not behind its queue.
    let (pc, tablet, _address) = pair();
    tablet.serve("sink", 1, |incoming| {
        let mut buf = vec![0u8; 1 << 20];
        while let Ok(Some(n)) = incoming.channel.recv(&mut buf, None) {
            if n == 0 {
                break;
            }
        }
    });
    let (cable, far) = std::os::unix::net::UnixStream::pair().unwrap();
    cable.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
    let (mut reading, mut writing) = (cable.try_clone().unwrap(), cable);
    let pcs_end = plusone_link::stream::bridge(
        move |buf| {
            use std::io::Read;
            reading.read(buf).map_err(|e| if e.kind() == std::io::ErrorKind::WouldBlock {
                std::io::Error::from(std::io::ErrorKind::TimedOut)
            } else { e })
        },
        move |data| {
            use std::io::Write;
            std::thread::sleep(Duration::from_micros(data.len() as u64 / 20));  // 20 MB/s
            writing.write_all(data)
        },
        64 << 10).unwrap();
    let accepter = tablet.clone();
    std::thread::spawn(move || accepter.accept_stream(Box::new(far), "usb").map(|_| ()));
    let session = pc.connect_stream(Box::new(pcs_end), "usb").unwrap();
    let bulk = session.open("sink", "control", Class::Control).unwrap();
    let realtime = session.open("echo", "rt", Class::Realtime).unwrap();
    let sending = std::thread::spawn(move || {
        let chunk = vec![7u8; 64 << 10];
        for _ in 0..256 {
            if bulk.send(&chunk).is_err() {
                break;
            }
        }
    });
    std::thread::sleep(Duration::from_millis(200));  // the transfer under way
    let mut rtts = Vec::new();
    let mut buf = vec![0u8; 2048];
    for i in 0..60u32 {
        let started = Instant::now();
        let mut packet = vec![0u8; 1000];
        packet[..4].copy_from_slice(&i.to_be_bytes());
        realtime.send(&packet).unwrap();
        while let Ok(Some(n)) = realtime.recv(&mut buf, Some(Duration::from_millis(500))) {
            if n >= 4 && buf[..4] == i.to_be_bytes() {
                rtts.push(started.elapsed());
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    sending.join().unwrap();
    rtts.sort();
    assert!(rtts.len() >= 50, "{} of 60 came back", rtts.len());
    let p90 = rtts[rtts.len() * 9 / 10];
    assert!(p90 < Duration::from_millis(10), "realtime behind the transfer: p90 {p90:?}");
}

#[test]
fn a_slow_channel_is_neither_closed_nor_in_the_others_way() {
    // A feature that takes its time (two seconds before it reads): what is
    // sent to it waits (its window), the channel stays, and the session's
    // other channels go on meanwhile.
    let (pc, tablet, address) = pair();
    let (got, total) = mpsc::channel();
    tablet.serve("slow", 1, move |incoming| {
        std::thread::sleep(Duration::from_secs(2));
        let mut buf = vec![0u8; 1 << 20];
        let mut bytes = 0;
        while let Ok(Some(n)) = incoming.channel.recv(&mut buf, None) {
            if n == 0 {
                break;
            }
            bytes += n;
        }
        let _ = got.send(bytes);
    });
    let session = pc.connect(address, Duration::from_secs(2)).unwrap();
    let slow = session.open("slow", "control", Class::Control).unwrap();
    let sending = std::thread::spawn(move || {
        let chunk = vec![7u8; 64 << 10];
        for _ in 0..64 {
            slow.send(&chunk).unwrap();
        }
    });
    std::thread::sleep(Duration::from_millis(300));  // its window full by now
    let echo = session.open("echo", "c", Class::Control).unwrap();
    let mut buf = vec![0u8; 64];
    let started = Instant::now();
    echo.send(b"still here").unwrap();
    assert_eq!(echo.recv(&mut buf, WAIT).unwrap(), Some(10));
    assert!(started.elapsed() < Duration::from_millis(500), "the others waited {:?}", started.elapsed());
    sending.join().unwrap();
    assert_eq!(total.recv_timeout(Duration::from_secs(10)).unwrap(), 64 * (64 << 10));
}

#[test]
fn a_session_through_a_relay() {
    // Neither reaches the other: both dial a relay (here, on loopback), which
    // joins them and copies bytes; the session's TLS is end to end.
    let (pc_id, pc_fp) = identity();
    let (tablet_id, tablet_fp) = identity();
    let tablet = Node::new("tablet", &tablet_id, trusting(&pc_fp)).unwrap();
    tablet.serve("echo", 1, |incoming| {
        let mut buf = vec![0u8; 1 << 20];
        while let Ok(Some(n)) = incoming.channel.recv(&mut buf, None) {
            if n == 0 || incoming.channel.send(&buf[..n]).is_err() {
                break;
            }
        }
    });
    let pc = Node::new("pc", &pc_id, trusting(&tablet_fp)).unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let relay = listener.local_addr().unwrap();
    std::thread::spawn(move || plusone_link::relay::serve(listener));
    let (tablet_side, pc_fingerprint) = (tablet.clone(), pc_fp.clone());
    std::thread::spawn(move || tablet_side.relay(relay, &pc_fingerprint, false, Duration::from_secs(2)).map(|_| ()));
    let session = pc.relay(relay, &tablet_fp, true, Duration::from_secs(2)).unwrap();
    assert_eq!(session.path().as_deref(), Some("relay"));
    assert_eq!(session.transport(), Some("tcp"));
    let control = session.open("echo", "c", Class::Control).unwrap();
    let mut buf = vec![0u8; 1 << 17];
    control.send(b"through the relay").unwrap();
    assert_eq!(control.recv(&mut buf, WAIT).unwrap(), Some(17));
    // As fast as the relay copies: 32 MiB there and back on loopback.
    let started = Instant::now();
    let chunk = vec![7u8; 64 << 10];
    let sending = {
        let control = session.open("echo", "bulk", Class::Control).unwrap();
        std::thread::spawn(move || {
            let mut got = 0;
            let reader = std::thread::spawn({
                let control = control.try_clone().unwrap();
                move || {
                    let mut buf = vec![0u8; 1 << 17];
                    let mut got = 0;
                    while got < 512 * (64 << 10) {
                        match control.recv(&mut buf, WAIT) {
                            Ok(Some(n)) if n > 0 => got += n,
                            _ => break,
                        }
                    }
                    got
                }
            });
            for _ in 0..512 {
                control.send(&chunk).unwrap();
            }
            got += reader.join().unwrap();
            got
        })
    };
    let got = sending.join().unwrap();
    let elapsed = started.elapsed();
    assert_eq!(got, 512 * (64 << 10));
    println!("relay on loopback: {:.0} MB/s each way", got as f64 / elapsed.as_secs_f64() / 1e6);
}

#[test]
fn a_wifi_direct_path_is_one_on_both_sides() {
    // Taken as any TCP connection, it is what the PC says it is: the tablet
    // takes it over its LAN path, as the PC does (it closed it there).
    let (pc_id, pc_fp) = identity();
    let (tablet_id, tablet_fp) = identity();
    let tablet = Node::new("tablet", &tablet_id, trusting(&pc_fp)).unwrap();
    let address = tablet.listen("127.0.0.1:0".parse().unwrap()).unwrap();
    let pc = Node::new("pc", &pc_id, trusting(&tablet_fp)).unwrap();
    let session = pc.connect(address, Duration::from_secs(2)).unwrap();
    until("the tablet's session", || tablet.session(&pc_fp).is_some());
    let moved = pc.connect_as(address, Duration::from_secs(2), "p2p").unwrap();
    assert_eq!(moved.id, session.id);
    until("p2p on the PC", || session.path().as_deref() == Some("p2p"));
    let theirs = tablet.session(&pc_fp).unwrap();
    until("p2p on the tablet", || theirs.path().as_deref() == Some("p2p"));
}

#[test]
fn realtime_on_a_slow_stream_is_dropped_not_queued_for_seconds() {
    // Bluetooth's pace (about 100 KB/s) and realtime asked at twice that:
    // what goes back comes in a fraction of a second, the rest is dropped.
    let (pc, tablet, _address) = pair();
    let (cable, far) = std::os::unix::net::UnixStream::pair().unwrap();
    cable.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
    let (mut reading, mut writing) = (cable.try_clone().unwrap(), cable);
    let pcs_end = plusone_link::stream::bridge(
        move |buf| {
            use std::io::Read;
            reading.read(buf).map_err(|e| if e.kind() == std::io::ErrorKind::WouldBlock {
                std::io::Error::from(std::io::ErrorKind::TimedOut)
            } else { e })
        },
        move |data| {
            use std::io::Write;
            std::thread::sleep(Duration::from_micros(data.len() as u64 * 10));  // 100 KB/s
            writing.write_all(data)
        },
        4096).unwrap();
    let accepter = tablet.clone();
    std::thread::spawn(move || accepter.accept_stream(Box::new(far), "bt").map(|_| ()));
    let session = pc.connect_stream(Box::new(pcs_end), "bt").unwrap();
    let realtime = session.open("echo", "rt", Class::Realtime).unwrap();
    let receiving = {
        let realtime = realtime.try_clone().unwrap();
        std::thread::spawn(move || {
            let mut buf = vec![0u8; 2048];
            let mut waits = Vec::new();
            let until = Instant::now() + Duration::from_secs(4);
            while Instant::now() < until {
                if let Ok(Some(n)) = realtime.recv(&mut buf, Some(Duration::from_millis(200))) {
                    if n >= 16 {
                        let sent = u128::from_be_bytes(buf[..16].try_into().unwrap());
                        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_micros();
                        waits.push(Duration::from_micros((now - sent) as u64));
                    }
                }
            }
            waits
        })
    };
    for _ in 0..600 {  // 3 s at 200 packets a second of 1 KB
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_micros();
        let mut packet = vec![0u8; 1000];
        packet[..16].copy_from_slice(&now.to_be_bytes());
        realtime.send(&packet).unwrap();
        std::thread::sleep(Duration::from_millis(5));
    }
    let mut waits = receiving.join().unwrap();
    waits.sort();
    assert!(!waits.is_empty());
    let p50 = waits[waits.len() / 2];
    assert!(p50 < Duration::from_millis(600), "realtime waited {p50:?} ({} back)", waits.len());
}

#[test]
fn a_session_goes_on_over_another_path() {
    let (pc, tablet, address) = pair();
    let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
    let cable = a.try_clone().unwrap();
    let accepter = tablet.clone();
    let accepting = std::thread::spawn(move || accepter.accept_stream(Box::new(b), "usb").map(|s| s.id.clone()));
    let session = pc.connect_stream(Box::new(a), "usb").unwrap();
    assert_eq!(accepting.join().unwrap().unwrap(), session.id);
    assert_eq!(session.path().as_deref(), Some("usb"));
    assert_eq!(session.transport(), Some("stream"));
    let control = session.open("echo", "c", Class::Control).unwrap();
    let video = session.open("echo", "v", Class::Realtime).unwrap();
    let mut buf = vec![0u8; 4096];
    control.send(b"by cable").unwrap();
    assert_eq!(control.recv(&mut buf, WAIT).unwrap(), Some(8));

    // The cable pulled: the session waits; what is said meanwhile waits too.
    cable.shutdown(std::net::Shutdown::Both).unwrap();
    until("the path lost", || session.path().is_none());
    assert_eq!(session.transport(), None);
    control.send(b"while away").unwrap();
    let again = pc.connect(address, Duration::from_secs(2)).unwrap();
    assert!(Arc::ptr_eq(&again, &session), "the same session, another path");
    until("on the network", || session.path().as_deref() == Some("lan"));
    assert_eq!(session.transport(), Some("tcp"));
    assert_eq!(control.recv(&mut buf, WAIT).unwrap(), Some(10));
    assert_eq!(&buf[..10], b"while away");
    video.send(&[7u8; 1000]).unwrap();
    assert_eq!(video.recv(&mut buf, WAIT).unwrap(), Some(1000));
    assert!(!session.is_closed());
    assert_eq!(tablet.sessions().len(), 1);
}

#[test]
fn a_better_path_takes_over() {
    let (pc, tablet, address) = pair();
    let session = pc.connect(address, Duration::from_secs(2)).unwrap();
    assert_eq!(session.path().as_deref(), Some("lan"));
    let control = session.open("echo", "c", Class::Control).unwrap();
    let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
    let accepter = tablet.clone();
    std::thread::spawn(move || accepter.accept_stream(Box::new(b), "usb").map(|_| ()));
    let by_cable = pc.connect_stream(Box::new(a), "usb").unwrap();
    assert!(Arc::ptr_eq(&by_cable, &session));
    until("on the cable", || session.path().as_deref() == Some("usb"));
    let mut buf = vec![0u8; 64];
    control.send(b"moved").unwrap();
    assert_eq!(control.recv(&mut buf, WAIT).unwrap(), Some(5));
}

#[test]
fn a_node_closed_listens_no_more() {
    let (pc, tablet, address) = pair();
    let session = pc.connect(address, Duration::from_secs(2)).unwrap();
    tablet.close();
    let started = Instant::now();
    while !session.is_closed() {
        assert!(started.elapsed() < Duration::from_secs(2), "the session went on");
        std::thread::sleep(Duration::from_millis(10));
    }
    std::thread::sleep(Duration::from_millis(100));
    assert!(pc.connect(address, Duration::from_secs(1)).is_err());
}

#[test]
fn a_session_on_a_stream_with_no_ip_carries_everything() {
    // As over USB or Bluetooth: one byte stream, no UDP.
    let (pc_id, pc_fp) = identity();
    let (tablet_id, tablet_fp) = identity();
    let tablet = Node::new("tablet", &tablet_id, trusting(&pc_fp)).unwrap();
    tablet.serve("echo", 1, |incoming| {
        let mut buf = vec![0u8; 1 << 20];
        while let Ok(Some(n)) = incoming.channel.recv(&mut buf, None) {
            if n == 0 || incoming.channel.send(&buf[..n]).is_err() {
                break;
            }
        }
    });
    let pc = Node::new("pc", &pc_id, trusting(&tablet_fp)).unwrap();
    let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
    let accepter = tablet.clone();
    let accepting = std::thread::spawn(move || accepter.accept_stream(Box::new(b), "usb").map(|s| s.path()));
    let session = pc.connect_stream(Box::new(a), "usb").unwrap();
    assert_eq!(accepting.join().unwrap().unwrap().as_deref(), Some("usb"));
    assert_eq!(session.path().as_deref(), Some("usb"));
    let control = session.open("echo", "c", Class::Control).unwrap();
    let video = session.open("echo", "v", Class::Realtime).unwrap();
    let mut buf = vec![0u8; 1 << 20];
    control.send(b"control").unwrap();
    assert_eq!(control.recv(&mut buf, WAIT).unwrap(), Some(7));
    let mut got = 0;
    for i in 0..300u32 {
        let mut packet = vec![0u8; plusone_link::session::MAX_DATAGRAM];
        packet[..4].copy_from_slice(&i.to_be_bytes());
        video.send(&packet).unwrap();
        if video.recv(&mut buf, Some(Duration::from_millis(200))).unwrap() == Some(plusone_link::session::MAX_DATAGRAM) {
            got += 1;
        }
    }
    assert_eq!(got, 300);
    std::thread::sleep(Duration::from_millis(1200));
    assert!(session.rtt().is_none(), "no UDP to measure");
    assert!(!session.is_closed());
}

#[test]
fn a_path_the_other_side_lost_is_replaced_even_by_a_worse_one() {
    // The cable dies on the PC's side only: the tablet goes on believing in
    // it (nothing tells it until its silence). The PC's Wi-Fi path must be
    // taken at once, not refused as worse than the cable.
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    let (pc, tablet, address) = pair();
    let (pc_end, relay_pc) = UnixStream::pair().unwrap();
    let (tablet_end, relay_tablet) = UnixStream::pair().unwrap();
    let frozen = Arc::new(std::sync::atomic::AtomicBool::new(false));
    for (mut from, mut to) in [(relay_pc.try_clone().unwrap(), relay_tablet.try_clone().unwrap()),
                               (relay_tablet.try_clone().unwrap(), relay_pc.try_clone().unwrap())] {
        let frozen = frozen.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 16384];
            while let Ok(n) = from.read(&mut buf) {
                if n == 0 || frozen.load(std::sync::atomic::Ordering::SeqCst) || to.write_all(&buf[..n]).is_err() {
                    break;
                }
            }
        });
    }
    let accepter = tablet.clone();
    std::thread::spawn(move || accepter.accept_stream(Box::new(tablet_end), "usb").map(|_| ()));
    let session = pc.connect_stream(Box::new(pc_end), "usb").unwrap();
    let control = session.open("echo", "c", Class::Control).unwrap();
    let mut buf = vec![0u8; 64];
    control.send(b"cable").unwrap();
    assert_eq!(control.recv(&mut buf, WAIT).unwrap(), Some(5));
    // The PC's end of the cable goes; the tablet's stays (the relay keeps it open).
    frozen.store(true, std::sync::atomic::Ordering::SeqCst);
    relay_pc.shutdown(std::net::Shutdown::Both).unwrap();
    until("the PC's path lost", || session.path().is_none());
    assert_eq!(tablet.sessions()[0].path().as_deref(), Some("usb"), "the tablet still believes in it");
    let again = pc.connect(address, Duration::from_secs(2)).unwrap();
    assert!(Arc::ptr_eq(&again, &session));
    until("the PC on the network", || session.path().as_deref() == Some("lan"));
    until("the tablet on the network", || tablet.sessions()[0].path().as_deref() == Some("lan"));
    control.send(b"still").unwrap();
    assert_eq!(control.recv(&mut buf, WAIT).unwrap(), Some(5));
    drop(relay_tablet);
}

/// The tablet takes QUIC too (its hello says where), so a TCP session moves
/// to a QUIC path to it; control, realtime and bulk go on there.
fn quic_pair() -> (Node, Node, SocketAddr) {
    let (pc, tablet, address) = pair();
    tablet.listen_quic("127.0.0.1:0".parse().unwrap()).unwrap();
    pc.upgrade_to_quic(true);
    (pc, tablet, address)
}

#[test]
fn a_tcp_session_moves_to_quic() {
    let (pc, _tablet, address) = quic_pair();
    let session = pc.connect(address, Duration::from_secs(2)).unwrap();
    let started = Instant::now();
    while !session.by_quic() {
        assert!(started.elapsed() < Duration::from_secs(5), "never on QUIC");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(session.path().as_deref(), Some("lan"));
    let control = session.open("echo", "c", Class::Control).unwrap();
    let mut buf = vec![0u8; 1 << 17];
    control.send(b"by QUIC").unwrap();
    assert_eq!(control.recv(&mut buf, WAIT).unwrap(), Some(7));
    // Realtime as QUIC datagrams, once a pong proved them.
    let realtime = session.open("echo", "video", Class::Realtime).unwrap();
    while session.rtt().is_none() {
        assert!(started.elapsed() < Duration::from_secs(5), "datagrams never proven");
        std::thread::sleep(Duration::from_millis(20));
    }
    let mut got = 0;
    for i in 0..500u32 {
        let mut packet = vec![0u8; plusone_link::session::MAX_DATAGRAM];
        packet[..4].copy_from_slice(&i.to_be_bytes());
        realtime.send(&packet).unwrap();
        if let Some(n) = realtime.recv(&mut buf, Some(Duration::from_millis(200))).unwrap() {
            assert_eq!(n, plusone_link::session::MAX_DATAGRAM);
            got += 1;
        }
    }
    assert!(got >= 495, "{got} of 500 came back");
    // What went has gone: nothing waits (the desktop leaves frames out on it).
    while session.queued() > 0 {
        assert!(started.elapsed() < Duration::from_secs(10), "{} bytes never left", session.queued());
        std::thread::sleep(Duration::from_millis(20));
    }
    // Bulk both ways: 32 MiB there and back.
    let bulk = session.open("echo", "bulk", Class::Control).unwrap();
    let reader = {
        let bulk = bulk.try_clone().unwrap();
        std::thread::spawn(move || {
            let mut buf = vec![0u8; 1 << 17];
            let mut got = 0usize;
            while got < 512 * (64 << 10) {
                match bulk.recv(&mut buf, WAIT) {
                    Ok(Some(n)) if n > 0 => got += n,
                    _ => break,
                }
            }
            got
        })
    };
    let begun = Instant::now();
    let chunk = vec![7u8; 64 << 10];
    for _ in 0..512 {
        bulk.send(&chunk).unwrap();
    }
    assert_eq!(reader.join().unwrap(), 512 * (64 << 10));
    eprintln!("32 MiB there and back by QUIC in {:.2} s", begun.elapsed().as_secs_f64());
    assert!(session.by_quic());
}

/// What each side's events said: (event, path, transport) as each came.
fn told(node: &Node) -> mpsc::Receiver<(&'static str, Option<String>, Option<&'static str>)> {
    let (tell, told) = mpsc::channel();
    node.on_event(move |event| {
        let said = match event {
            Event::Up(session) => ("up", session.path(), session.transport()),
            Event::Moved(session) => ("moved", session.path(), session.transport()),
            Event::Detached(session) => ("detached", session.path(), session.transport()),
            _ => return,
        };
        let _ = tell.send(said);
    });
    told
}

#[test]
fn a_move_from_tcp_to_quic_is_told_on_both_sides() {
    // The path's kind stays "lan": only its transport changes, and both
    // sides hear it (the tablet's label over the desktop says it).
    let (pc, tablet, address) = quic_pair();
    let (pc_told, tablet_told) = (told(&pc), told(&tablet));
    let session = pc.connect(address, Duration::from_secs(2)).unwrap();
    let lan = Some("lan".to_owned());
    for (side, told) in [("the PC", &pc_told), ("the tablet", &tablet_told)] {
        let next = || told.recv_timeout(Duration::from_secs(5)).unwrap_or_else(|_| panic!("{side}: nothing told"));
        assert_eq!(next(), ("up", lan.clone(), Some("tcp")), "{side}");
        assert_eq!(next(), ("moved", lan.clone(), Some("quic")), "{side}");
    }
    assert!(session.by_quic());
    assert_eq!(session.transport(), Some("quic"));
    // Nothing more, past the old path's end at the latest (HANDOVER_CAP,
    // 3 s): no detach when it goes, nor a second move.
    std::thread::sleep(HANDOVER_CAP_AND_SOME);
    assert!(pc_told.try_recv().is_err() && tablet_told.try_recv().is_err());
}

/// session.rs's HANDOVER_CAP (3 s) and half a second.
const HANDOVER_CAP_AND_SOME: Duration = Duration::from_millis(3500);

#[test]
fn what_goes_across_a_move_to_quic_arrives_once_and_in_order() {
    // Numbered control messages there and back (echoed) while the TCP
    // session moves to QUIC (as the PC's upgrade does it, by hand here to
    // have them on the way): none lost, none twice, in order; the move told
    // once on each side, and nothing after it.
    let (pc, tablet, address) = pair();
    let quic = tablet.listen_quic("127.0.0.1:0".parse().unwrap()).unwrap();
    let (pc_told, tablet_told) = (told(&pc), told(&tablet));
    let session = pc.connect(address, Duration::from_secs(2)).unwrap();
    let control = session.open("echo", "numbered", Class::Control).unwrap();
    const COUNT: u32 = 2000;
    let sent = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let sender = {
        let (control, sent) = (control.try_clone().unwrap(), sent.clone());
        std::thread::spawn(move || {
            for i in 0..COUNT {
                control.send(&i.to_be_bytes()).unwrap();
                sent.store(i + 1, std::sync::atomic::Ordering::SeqCst);
                std::thread::sleep(Duration::from_micros(500));
            }
        })
    };
    let echoed = std::thread::spawn(move || {
        let mut buf = [0u8; 64];
        let mut got = Vec::new();
        while got.len() < COUNT as usize {
            match control.recv(&mut buf, WAIT) {
                Ok(Some(4)) => got.push(u32::from_be_bytes(buf[..4].try_into().unwrap())),
                other => panic!("after {} back: {other:?}", got.len()),
            }
        }
        got
    });
    until("some sent by TCP", || sent.load(std::sync::atomic::Ordering::SeqCst) >= 200);
    let moving = pc.connect_quic(quic, Duration::from_secs(2), "lan").unwrap();
    assert!(Arc::ptr_eq(&moving, &session), "the same session, another path");
    let lan = Some("lan".to_owned());
    for (side, told) in [("the PC", &pc_told), ("the tablet", &tablet_told)] {
        let next = || told.recv_timeout(Duration::from_secs(5)).unwrap_or_else(|_| panic!("{side}: nothing told"));
        assert_eq!(next(), ("up", lan.clone(), Some("tcp")), "{side}");
        assert_eq!(next(), ("moved", lan.clone(), Some("quic")), "{side}");
    }
    let at_move = sent.load(std::sync::atomic::Ordering::SeqCst);
    assert!(at_move < COUNT, "all sent before the move: send more");
    sender.join().unwrap();
    let got = echoed.join().unwrap();
    if let Some(i) = (0..COUNT as usize).find(|&i| got[i] != i as u32) {
        panic!("message {i} came back as {} ({at_move} sent at the move)", got[i]);
    }
    assert_eq!(session.transport(), Some("quic"));
    std::thread::sleep(HANDOVER_CAP_AND_SOME);
    assert!(pc_told.try_recv().is_err() && tablet_told.try_recv().is_err(), "told more after the move");
    assert!(!session.is_closed());
}

#[test]
fn a_session_by_quic_alone() {
    let (pc, tablet, _address) = pair();
    let (events, budgets) = mpsc::channel();
    pc.on_event(move |event| {
        if let Event::Budget(session, rate) = event {
            let _ = events.send((session.peer.clone(), rate));
        }
    });
    let quic = tablet.listen_quic("127.0.0.1:0".parse().unwrap()).unwrap();
    let session = pc.connect_quic(quic, Duration::from_secs(2), "lan").unwrap();
    assert!(session.by_quic());
    assert_eq!(session.transport(), Some("quic"));
    let control = session.open("echo", "c", Class::Control).unwrap();
    let mut buf = vec![0u8; 1 << 10];
    control.send(b"hello").unwrap();
    assert_eq!(control.recv(&mut buf, WAIT).unwrap(), Some(5));
    // Its controller's budget, told as it began (and as it moves).
    let (peer, rate) = budgets.recv_timeout(Duration::from_secs(5)).expect("no budget told");
    assert_eq!(peer, session.peer);
    assert!(rate > 0);
}

/// A UDP relay to the tablet's QUIC port that passes each packet on with
/// its traffic class byte (DSCP and ECN) as it came, and notes it: (from
/// the PC, the byte). Its address, and the notes.
fn tos_relay(tablet: SocketAddr) -> (SocketAddr, Arc<std::sync::Mutex<Vec<(bool, u8)>>>) {
    use std::os::fd::AsRawFd;
    let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    assert!(plusone_link::sys::set_int(socket.as_raw_fd(), libc::IPPROTO_IP, libc::IP_RECVTOS, 1));
    socket.set_read_timeout(Some(Duration::from_millis(100))).unwrap();
    let address = socket.local_addr().unwrap();
    let notes = Arc::new(std::sync::Mutex::new(Vec::new()));
    let noting = Arc::downgrade(&notes);
    std::thread::spawn(move || {
        let (mut buf, mut control) = (vec![0u8; 65536], [0u64; 16]);
        let (mut pc, mut sending) = (None, -1);
        while let Some(notes) = noting.upgrade() {
            let mut from: libc::sockaddr_in = unsafe { std::mem::zeroed() };
            let mut iov = libc::iovec { iov_base: buf.as_mut_ptr() as *mut libc::c_void, iov_len: buf.len() };
            let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
            msg.msg_name = &mut from as *mut libc::sockaddr_in as *mut libc::c_void;
            msg.msg_namelen = std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t;
            msg.msg_iov = &mut iov;
            msg.msg_iovlen = 1;
            msg.msg_control = control.as_mut_ptr() as *mut libc::c_void;
            msg.msg_controllen = std::mem::size_of_val(&control) as _;
            let length = unsafe { libc::recvmsg(socket.as_raw_fd(), &mut msg, 0) };
            if length < 0 {
                continue;  // the timeout: the test over?
            }
            let mut tos = None;
            let mut cmsg = unsafe { libc::CMSG_FIRSTHDR(&msg) };
            while !cmsg.is_null() {
                if unsafe { ((*cmsg).cmsg_level, (*cmsg).cmsg_type) } == (libc::IPPROTO_IP, libc::IP_TOS) {
                    tos = Some(unsafe { *libc::CMSG_DATA(cmsg) });
                }
                cmsg = unsafe { libc::CMSG_NXTHDR(&msg, cmsg) };
            }
            let tos = tos.expect("no traffic class told");
            let from = SocketAddr::from((u32::from_be(from.sin_addr.s_addr).to_be_bytes(), u16::from_be(from.sin_port)));
            let from_pc = from != tablet;
            if from_pc {
                pc = Some(from);
            }
            let Some(to) = (if from_pc { Some(tablet) } else { pc }) else { continue };
            notes.lock().unwrap().push((from_pc, tos));
            if sending != tos as libc::c_int {
                sending = tos as libc::c_int;
                plusone_link::sys::set_int(socket.as_raw_fd(), libc::IPPROTO_IP, libc::IP_TOS, sending);
            }
            let _ = socket.send_to(&buf[..length as usize], to);
        }
    });
    (address, notes)
}

#[test]
fn realtime_on_quic_goes_as_video_the_rest_not() {
    // AF41 (DSCP 34) once realtime goes, either way: the PC's packets and
    // the tablet's, QUIC's ECN bits kept; before it, DSCP 0. (All went DSCP
    // 0: quinn-udp's ECN alone overrode the socket's.)
    let (pc, tablet, _address) = pair();
    let quic = tablet.listen_quic("127.0.0.1:0".parse().unwrap()).unwrap();
    let (relay, notes) = tos_relay(quic);
    let session = pc.connect_quic(relay, Duration::from_secs(2), "lan").unwrap();
    let control = session.open("echo", "c", Class::Control).unwrap();
    let mut buf = vec![0u8; 1 << 17];
    let mut control_both_ways = || {
        for _ in 0..20 {
            control.send(&[1u8; 4000]).unwrap();
            assert_eq!(control.recv(&mut buf, WAIT).unwrap(), Some(4000));
        }
    };
    control_both_ways();
    let not_video = |what: &str| {
        let notes = std::mem::take(&mut *notes.lock().unwrap());
        assert!(notes.len() > 20, "{what}: {} packets", notes.len());
        assert!(notes.iter().all(|&(_, tos)| tos >> 2 == 0), "{what}: {notes:?}");
    };
    not_video("before realtime");

    let realtime = session.open("echo", "video", Class::Realtime).unwrap();
    let started = Instant::now();
    while session.rtt().is_none() {
        assert!(started.elapsed() < Duration::from_secs(5), "datagrams never proven");
        std::thread::sleep(Duration::from_millis(20));
    }
    let mut buf = vec![0u8; 2048];
    for i in 0..300u32 {
        let mut packet = vec![0u8; 1000];
        packet[..4].copy_from_slice(&i.to_be_bytes());
        realtime.send(&packet).unwrap();
        let _ = realtime.recv(&mut buf, Some(Duration::from_millis(200))).unwrap();
    }
    let notes_now = std::mem::take(&mut *notes.lock().unwrap());
    for from_pc in [true, false] {
        let video = notes_now.iter().filter(|&&(pc, tos)| pc == from_pc && tos >> 2 == 34).count();
        let ect0 = notes_now.iter().filter(|&&(pc, tos)| pc == from_pc && tos == 34 << 2 | 0b10).count();
        assert!(video >= 250, "from the PC {from_pc}: {video} of {} packets AF41", notes_now.len());
        assert!(ect0 > 0, "from the PC {from_pc}: AF41 never with ECT(0)");
    }
    assert!(notes_now.iter().all(|&(_, tos)| [0, 34].contains(&(tos >> 2))), "{notes_now:?}");

    // A pause in realtime (a second, as between pen strokes): still AF41
    // both ways, nothing switched back and forth (dscp.rs MARKED_FOR, 10 s;
    // the switch off is its unit tests').
    std::thread::sleep(Duration::from_millis(1000));
    notes.lock().unwrap().clear();
    control_both_ways();
    let notes = std::mem::take(&mut *notes.lock().unwrap());
    assert!(notes.len() > 20, "after a pause: {} packets", notes.len());
    for from_pc in [true, false] {
        assert!(notes.iter().any(|&(pc, _)| pc == from_pc), "after a pause: none from the PC {from_pc}");
    }
    assert!(notes.iter().all(|&(_, tos)| tos >> 2 == 34), "after a pause: {notes:?}");
}

/// A stream at about 100 KB/s, as Bluetooth goes: the PC's end and the
/// session on it.
fn slow_session() -> (Node, Node, Arc<plusone_link::Session>) {
    let (pc, tablet, _address) = pair();
    let session = bluetooth(&pc, &tablet, 100_000);
    (pc, tablet, session)
}

/// A Bluetooth path from pc to tablet, a stream that takes bytes a second
/// in pieces of about RFCOMM's frames (what goes back as fast as it
/// comes): the session on it.
fn bluetooth(pc: &Node, tablet: &Node, bytes: u64) -> Arc<plusone_link::Session> {
    paced_stream(pc, tablet, "bt", bytes, 1024)
}

/// A stream path of kind from pc to tablet, bridged as a cable's or
/// Bluetooth's is (stream::bridge: the session's end of it with little
/// room), that takes bytes a second, chunk at a time, from the PC (what
/// goes back as fast as it comes): the session on it.
fn paced_stream(pc: &Node, tablet: &Node, kind: &str, bytes: u64, chunk: usize) -> Arc<plusone_link::Session> {
    let (cable, far) = std::os::unix::net::UnixStream::pair().unwrap();
    cable.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
    let (mut reading, mut writing) = (cable.try_clone().unwrap(), cable);
    let pcs_end = plusone_link::stream::bridge(
        move |buf| {
            use std::io::Read;
            reading.read(buf).map_err(|e| if e.kind() == std::io::ErrorKind::WouldBlock {
                std::io::Error::from(std::io::ErrorKind::TimedOut)
            } else { e })
        },
        move |data| {
            use std::io::Write;
            std::thread::sleep(Duration::from_micros(data.len() as u64 * 1_000_000 / bytes));
            writing.write_all(data)
        },
        chunk).unwrap();
    let (accepter, taken) = (tablet.clone(), kind.to_owned());
    std::thread::spawn(move || accepter.accept_stream(Box::new(far), &taken).map(|_| ()));
    pc.connect_stream(Box::new(pcs_end), kind).unwrap()
}

#[test]
fn a_bluetooth_paths_budget_is_what_its_stream_drains() {
    // Its prior (0.9 Mbit/s) told as it begins; a transfer filling it, what
    // it drains told within 2 s, within a quarter: 1 Mbit/s, and 0.4 (under
    // the prior: never more than the path drains).
    for rate in [125_000u64, 50_000] {
        let (pc, tablet, _address) = pair();
        tablet.serve("sink", 1, |incoming| {
            let mut buf = vec![0u8; 1 << 20];
            while let Ok(Some(n)) = incoming.channel.recv(&mut buf, None) {
                if n == 0 {
                    break;
                }
            }
        });
        let (tell, told) = mpsc::channel();
        pc.on_event(move |event| {
            if let Event::Budget(_, rate) = event {
                let _ = tell.send(rate);
            }
        });
        let session = bluetooth(&pc, &tablet, rate);
        // From the moment it is there (plus-one-link tells it with up).
        assert_eq!(session.rate(), Some(900_000 / 8));
        assert_eq!(told.recv_timeout(Duration::from_secs(5)), Ok(900_000 / 8), "its prior, as it began");
        let sink = session.open("sink", "bulk", Class::Control).unwrap();
        let begun = Instant::now();
        let sending = std::thread::spawn(move || {
            let chunk = vec![7u8; 32 << 10];
            while begun.elapsed() < Duration::from_secs(3) && sink.send(&chunk).is_ok() {}
        });
        std::thread::sleep(Duration::from_secs(2));
        let path = session.paths().pop().expect("no path");
        let near = |bytes: u64| bytes * 4 >= rate * 3 && bytes * 4 <= rate * 5;
        let measured = path.budget_bps.unwrap_or(0) / 8;
        assert!(path.budget_from == "drain" && near(measured), "{rate} B/s: {path:?}");
        let last = told.try_iter().last().unwrap_or(900_000 / 8);
        assert!(near(last), "{rate} B/s: {last} B/s told last");
        sending.join().unwrap();
        pc.close();
        tablet.close();
    }
}

#[test]
fn a_cable_drops_no_realtime_it_drains() {
    // A cable (20 MB/s, its bridge's room little, as usb.rs makes it) and a
    // desktop at 3 Mbit/s whose keyframe, 78 KB, comes each 200 ms: a burst
    // the cable drains in 4 ms. None dropped, all of it back (echoed), and
    // the cable's budget its prior (80 Mbit/s, no feature asks more) for
    // the apps to follow. (Its rate taken from what its socket took while
    // the burst filled its room, 390 KB/s, a keyframe's tail waited longer
    // than REALTIME_WAIT of it: dropped, each one, as the live cable did;
    // and no budget, the desktop followed its own reports, a third off at
    // each frame lost.)
    let (pc, tablet, _address) = pair();
    let session = paced_stream(&pc, &tablet, "usb", 20_000_000, 64 << 10);
    assert_eq!(session.rate(), Some(80_000_000 / 8), "the cable's budget");
    let realtime = session.open("echo", "video", Class::Realtime).unwrap();
    const BURSTS: u32 = 15;
    const PACKETS: u32 = 60;
    let receiving = {
        let realtime = realtime.try_clone().unwrap();
        std::thread::spawn(move || {
            let mut buf = vec![0u8; 2048];
            let mut got = 0;
            while let Ok(Some(n)) = realtime.recv(&mut buf, Some(Duration::from_millis(1500))) {
                if n == 0 {
                    break;
                }
                got += 1;
                if got == BURSTS * PACKETS {
                    break;
                }
            }
            got
        })
    };
    for burst in 0..BURSTS {
        for packet in 0..PACKETS {
            let mut message = vec![0u8; 1300];
            message[..4].copy_from_slice(&(burst * PACKETS + packet).to_be_bytes());
            realtime.send(&message).unwrap();
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    let got = receiving.join().unwrap();
    assert_eq!((got, session.dropped()), (BURSTS * PACKETS, 0), "back, and dropped");
    let path = session.paths().pop().expect("no path");
    assert_eq!((path.budget_bps, path.budget_from), (Some(80_000_000), "prior"), "{path:?}");
}

#[test]
fn a_channel_opens_ahead_of_a_transfer_on_a_slow_path() {
    // A transfer fills its channel's queue (128 KiB: more than a second at
    // this pace); a channel opened meanwhile, and a message there and back
    // on it, go ahead of it: the session's messages first, the channels in
    // turn. (They waited behind it, and an open went unanswered.)
    let (_pc, _tablet, session) = slow_session();
    let bulk = session.open("echo", "bulk", Class::Control).unwrap();
    let draining = {
        let bulk = bulk.try_clone().unwrap();
        std::thread::spawn(move || {
            let mut buf = vec![0u8; 1 << 17];
            while let Ok(Some(n)) = bulk.recv(&mut buf, Some(Duration::from_secs(3))) {
                if n == 0 {
                    break;
                }
            }
        })
    };
    let chunk = vec![7u8; 32 << 10];
    let sending = std::thread::spawn(move || {
        for _ in 0..40 {
            if bulk.send(&chunk).is_err() {
                break;
            }
        }
        bulk
    });
    std::thread::sleep(Duration::from_millis(500));  // the transfer's queue full
    let begun = Instant::now();
    let other = session.open("echo", "other", Class::Control).unwrap();
    other.send(b"ahead").unwrap();
    let mut buf = vec![0u8; 64];
    assert_eq!(other.recv(&mut buf, WAIT).unwrap(), Some(5));
    let took = begun.elapsed();
    // (3.3 s before. What is left: the transfer's whole messages already on
    // their way, 32 KiB each at 100 KB/s; a message is not cut short.)
    assert!(took < Duration::from_millis(1500), "an open and a round trip took {took:?} behind a transfer");
    drop(sending.join().unwrap());
    let _ = draining.join();
}

/// A TCP proxy to address (its own address), and what cuts it: both of its
/// connections shut down, as when the network is lost.
fn proxy(address: SocketAddr) -> (SocketAddr, impl FnOnce()) {
    use std::net::{Shutdown, TcpListener, TcpStream};
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let via = listener.local_addr().unwrap();
    let joined = std::thread::spawn(move || {
        let (near, _) = listener.accept().unwrap();
        let far = TcpStream::connect(address).unwrap();
        for (mut from, mut to) in [(near.try_clone().unwrap(), far.try_clone().unwrap()),
                                   (far.try_clone().unwrap(), near.try_clone().unwrap())] {
            std::thread::spawn(move || std::io::copy(&mut from, &mut to));
        }
        (near, far)
    });
    let cut = move || {
        let (near, far) = joined.join().unwrap();
        let _ = near.shutdown(Shutdown::Both);
        let _ = far.shutdown(Shutdown::Both);
    };
    (via, cut)
}

#[test]
fn an_open_given_up_while_away_is_closed_on_the_other_side_too() {
    // The path lost, an open goes unanswered and the PC gives it up; it
    // went once the path came back, and the tablet took it: the channel is
    // closed there too (it was left open, with no one on the PC's side, as
    // long as the session lasted).
    let (pc, tablet, address) = pair();
    let (told, heard) = mpsc::channel();
    tablet.serve("late", 1, move |incoming| {
        let _ = told.send("opened");
        let mut buf = [0u8; 64];
        while let Ok(Some(n)) = incoming.channel.recv(&mut buf, None) {
            if n == 0 {
                break;
            }
        }
        let _ = told.send("closed");
    });
    let (via, cut) = proxy(address);
    let session = pc.connect(via, Duration::from_secs(2)).unwrap();
    until("the tablet's session", || tablet.sessions().first().is_some_and(|s| s.path().is_some()));
    cut();
    until("the path lost", || session.path().is_none());
    assert!(session.open("late", "x", Class::Control).err().unwrap().contains("no answer"));
    let again = pc.connect(address, Duration::from_secs(2)).unwrap();
    assert!(Arc::ptr_eq(&again, &session), "the same session, another path");
    assert_eq!(heard.recv_timeout(Duration::from_secs(5)), Ok("opened"));
    assert_eq!(heard.recv_timeout(Duration::from_secs(5)), Ok("closed"), "the tablet's channel left open");
    until("no channel on the tablet", || tablet.sessions().first().is_some_and(|s| s.channels() == 0));
    assert_eq!(session.channels(), 0);
}

#[test]
fn a_host_that_trickles_its_bytes_is_given_up() {
    // Each byte in time for a read's own timeout (5 s), the handshake
    // never done: the PC gives up on it after 8 s (HANDSHAKE_WHOLE, as
    // the listening side does), where it waited for ever.
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        let (mut tcp, _) = listener.accept().unwrap();
        let mut hello = [0u8; 4096];
        let _ = tcp.read(&mut hello);
        // A handshake record 4 KiB long, a byte a second.
        let mut trickle = vec![0x16, 0x03, 0x03, 0x10, 0x00];
        trickle.resize(5 + 4096, 0);
        for byte in trickle {
            if tcp.write_all(&[byte]).is_err() {
                break;
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    });
    let (pc_id, _) = identity();
    let pc = Node::new("pc", &pc_id, Arc::new(|_: &str| true)).unwrap();
    let started = Instant::now();
    let (done, dialed) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = done.send(pc.connect(address, Duration::from_secs(2)).map(|_| ()));
    });
    let result = dialed.recv_timeout(Duration::from_secs(12));
    assert!(result.as_ref().is_ok_and(|r| r.is_err()), "after 12 s: {result:?}");
    assert!(started.elapsed() < Duration::from_secs(10), "given up after {:?}", started.elapsed());
}

#[test]
fn the_sixty_fifth_channel_is_refused() {
    let (pc, _tablet, address) = pair();
    let session = pc.connect(address, Duration::from_secs(2)).unwrap();
    let open: Vec<_> = (0..64).map(|i| session.open("echo", &format!("c{i}"), Class::Control).unwrap()).collect();
    let refused = session.open("echo", "one too many", Class::Control).err().unwrap();
    assert!(refused.contains("64 channels"), "{refused}");
    drop(open);
}

/// A Video channel by QUIC alone (the tablet reads groups or not): 30
/// frames of 10 pieces sent in groups, echoed back by the tablet's end (a
/// Realtime one); what came back, (frame, piece) each, and the groups'
/// counts on the PC's side.
fn video_by_quic(groups: bool) -> (Vec<(u32, u16)>, plusone_link::groups::Stats) {
    let (pc, tablet, _address) = pair();
    tablet.video_streams(groups);
    let quic = tablet.listen_quic("127.0.0.1:0".parse().unwrap()).unwrap();
    let session = pc.connect_quic(quic, Duration::from_secs(2), "lan").unwrap();
    until("datagrams proven", || session.rtt().is_some());
    let video = session.open("echo", "v", Class::Video).unwrap();
    let reader = video.try_clone().unwrap();
    let collecting = std::thread::spawn(move || {
        let (mut buf, mut got) = (vec![0u8; 2048], Vec::new());
        while let Ok(Some(n)) = reader.recv(&mut buf, Some(Duration::from_secs(1))) {
            assert_eq!(n, 1000, "a message not as it was written");
            got.push((u32::from_be_bytes(buf[..4].try_into().unwrap()), u16::from_be_bytes(buf[4..6].try_into().unwrap())));
        }
        got
    });
    for frame in 0..30u32 {
        for piece in 0..10u16 {
            let mut data = vec![0u8; 1000];
            data[..4].copy_from_slice(&frame.to_be_bytes());
            data[4..6].copy_from_slice(&piece.to_be_bytes());
            video.send_in_group(frame, false, piece == 9, &data).unwrap();
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let got = collecting.join().unwrap();
    let stats = session.group_stats().expect("a QUIC path");
    (got, stats)
}

#[test]
fn video_goes_in_groups_on_quic_streams_each_message_as_written() {
    let (got, stats) = video_by_quic(true);
    assert!(got.len() >= 295, "{} of 300 came back", got.len());
    // Each frame's pieces in order (a frame's stream keeps them so).
    for frame in 0..30u32 {
        let pieces: Vec<u16> = got.iter().filter(|(f, _)| *f == frame).map(|(_, p)| *p).collect();
        assert!(pieces.windows(2).all(|w| w[0] < w[1]), "frame {frame}: {pieces:?}");
    }
    assert_eq!((stats.groups, stats.late, stats.dropped), (30, 0, 0), "{stats}");
    assert!(stats.stream_bytes >= 300 * 1000, "{stats}");
}

#[test]
fn video_to_a_device_that_reads_no_groups_goes_as_realtime() {
    let (got, stats) = video_by_quic(false);
    assert!(got.len() >= 295, "{} of 300 came back", got.len());
    assert_eq!((stats.groups, stats.stream_bytes), (0, 0), "{stats}");
}

#[test]
fn video_on_a_tcp_path_goes_as_realtime() {
    let (pc, _tablet, address) = pair();
    let session = pc.connect(address, Duration::from_secs(2)).unwrap();
    let video = session.open("echo", "v", Class::Video).unwrap();
    let mut buf = [0u8; 2048];
    // Before UDP is proven (over the stream), and after.
    video.send_in_group(1, false, true, b"early").unwrap();
    assert_eq!(video.recv(&mut buf, WAIT).unwrap(), Some(5));
    assert_eq!(&buf[..5], b"early");
    until("UDP proven", || session.rtt().is_some());
    video.send_in_group(2, false, false, b"later").unwrap();
    assert_eq!(video.recv(&mut buf, WAIT).unwrap(), Some(5));
    assert_eq!(&buf[..5], b"later");
    assert!(session.group_stats().is_none());
    // Shorter than a head: dropped, counted.
    video.send(&[1, 0, 0]).unwrap();
    assert_eq!(video.recv(&mut buf, Some(Duration::from_millis(300))).unwrap(), None);
    assert!(session.dropped() >= 1);
}

/// A UDP relay to address, both ways, until silenced (the switch): its
/// address. It runs as long as the process.
fn silenceable(address: SocketAddr) -> (SocketAddr, Arc<std::sync::atomic::AtomicBool>) {
    use std::sync::atomic::Ordering::Relaxed;
    let near = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let far = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    far.connect(address).unwrap();
    let via = near.local_addr().unwrap();
    let silent: Arc<std::sync::atomic::AtomicBool> = Arc::default();
    let from: Arc<std::sync::Mutex<Option<SocketAddr>>> = Arc::default();
    let (back, answering, sender, quiet) = (near.try_clone().unwrap(), far.try_clone().unwrap(), from.clone(), silent.clone());
    std::thread::spawn(move || {
        let mut buf = [0u8; 2048];
        while let Ok(n) = answering.recv(&mut buf) {
            let to = *sender.lock().unwrap();
            if let Some(to) = to.filter(|_| !quiet.load(Relaxed)) {
                let _ = back.send_to(&buf[..n], to);
            }
        }
    });
    let quiet = silent.clone();
    std::thread::spawn(move || {
        let mut buf = [0u8; 2048];
        while let Ok((n, sender)) = near.recv_from(&mut buf) {
            *from.lock().unwrap() = Some(sender);
            if !quiet.load(Relaxed) {
                let _ = far.send(&buf[..n]);
            }
        }
    });
    (via, silent)
}

/// pieces of a Video channel's frame (its number), each of 1000 bytes
/// saying (frame, piece), the last of 10 the group's last.
fn video_frame(video: &plusone_link::Channel, frame: u32, pieces: std::ops::Range<u16>) {
    for piece in pieces {
        let mut data = vec![0u8; 1000];
        data[..4].copy_from_slice(&frame.to_be_bytes());
        data[4..6].copy_from_slice(&piece.to_be_bytes());
        video.send_in_group(frame, false, piece == 9, &data).unwrap();
    }
}

/// What the tablet's echo sends back on a Video channel, (frame, piece)
/// each, until nothing came for wait.
fn video_echoed(video: &plusone_link::Channel, wait: Duration) -> Vec<(u32, u16)> {
    let (mut buf, mut got) = (vec![0u8; 2048], Vec::new());
    while let Ok(Some(n)) = video.recv(&mut buf, Some(wait)) {
        assert_eq!(n, 1000, "a message not as it was written");
        got.push((u32::from_be_bytes(buf[..4].try_into().unwrap()), u16::from_be_bytes(buf[4..6].try_into().unwrap())));
    }
    got
}

#[test]
fn video_moved_to_another_path_mid_frame_leaves_no_group_open_on_the_one_before() {
    // A Video channel on a QUIC path (lan): five frames, then half of the
    // sixth; a better path (p2p, through a relay) the carrier; the sixth's
    // other half and five more on it: all come, each frame's pieces in
    // order on its path, the frames on p2p in order. The channel closed
    // and p2p silenced: back on lan, where the group the move left half
    // sent was reset (late, unsent) as the channel's first message went on
    // p2p, and a new Video channel's first frame comes at once, not held up
    // behind that stream on the tablet (two round trips, LATE at least). (It stayed open until the
    // channel came back to lan or the connection ended, and each newer
    // stream on lan waited for it there.)
    let (pc, tablet, _address) = pair();
    tablet.video_streams(true);
    let quic = tablet.listen_quic("127.0.0.1:0".parse().unwrap()).unwrap();
    let session = pc.connect_quic(quic, Duration::from_secs(2), "lan").unwrap();
    until("datagrams proven", || session.rtt().is_some());
    let video = session.open("echo", "v1", Class::Video).unwrap();
    for frame in 0..5 {
        video_frame(&video, frame, 0..10);
        std::thread::sleep(Duration::from_millis(5));
    }
    video_frame(&video, 5, 0..5);
    let (via, silent) = silenceable(quic);
    let by_p2p = pc.connect_quic(via, Duration::from_secs(2), "p2p").unwrap();
    assert!(Arc::ptr_eq(&by_p2p, &session), "the same session, another path");
    until("on p2p", || session.path().as_deref() == Some("p2p"));
    video_frame(&video, 5, 5..10);
    for frame in 6..11 {
        std::thread::sleep(Duration::from_millis(5));
        video_frame(&video, frame, 0..10);
    }
    let got = video_echoed(&video, Duration::from_secs(1));
    for frame in 0..11u32 {
        let pieces: Vec<u16> = got.iter().filter(|(f, _)| *f == frame).map(|(_, p)| *p).collect();
        if frame == 5 {
            let mut sorted = pieces.clone();
            sorted.sort();
            assert_eq!(sorted, (0..10).collect::<Vec<u16>>(), "frame 5 across the move: {pieces:?}");
        } else {
            assert_eq!(pieces, (0..10).collect::<Vec<u16>>(), "frame {frame}: {got:?}");
        }
    }
    let on_p2p: Vec<u32> = got.iter().map(|(f, _)| *f).filter(|f| *f >= 6).collect();
    assert!(on_p2p.windows(2).all(|w| w[0] <= w[1]), "frames on p2p out of order: {on_p2p:?}");
    drop(video);
    silent.store(true, std::sync::atomic::Ordering::Relaxed);
    until("back on lan", || session.path().as_deref() == Some("lan"));
    until("back on lan on the tablet",
          || tablet.sessions().first().is_some_and(|theirs| theirs.path().as_deref() == Some("lan")));
    let stats = session.group_stats().expect("a QUIC path");
    assert!(stats.late_unsent >= 1 && stats.resets >= 1, "the group left half sent on lan not reset: {stats}");
    let video = session.open("echo", "v2", Class::Video).unwrap();
    let sent = Instant::now();
    video_frame(&video, 0, 0..10);
    let mut buf = vec![0u8; 2048];
    for piece in 0..10 {
        let n = video.recv(&mut buf, WAIT).unwrap().unwrap_or_else(|| panic!("piece {piece} of v2's first frame lost"));
        assert_eq!(n, 1000);
    }
    let took = sent.elapsed();
    assert!(took < Duration::from_millis(90), "v2's first frame on lan held up {took:?}: a stream left open before it");
}

/// A UDP relay to address: towards it at rate bytes a second, queue's
/// worth of packets waiting at most (the rest dropped, as a router's), back
/// as they come. Its address; it runs as long as the process.
fn shaped(address: SocketAddr, rate: f64, queue: Duration) -> SocketAddr {
    let near = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let far = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    far.connect(address).unwrap();
    let via = near.local_addr().unwrap();
    let from: Arc<std::sync::Mutex<Option<SocketAddr>>> = Arc::default();
    let (back, answering, sender) = (near.try_clone().unwrap(), far.try_clone().unwrap(), from.clone());
    std::thread::spawn(move || {
        let mut buf = [0u8; 2048];
        while let Ok(n) = answering.recv(&mut buf) {
            if let Some(to) = *sender.lock().unwrap() {
                let _ = back.send_to(&buf[..n], to);
            }
        }
    });
    let (due, leaving) = mpsc::channel::<(Vec<u8>, Instant)>();
    std::thread::spawn(move || {
        for (packet, at) in leaving {
            std::thread::sleep(at.saturating_duration_since(Instant::now()));
            let _ = far.send(&packet);
        }
    });
    std::thread::spawn(move || {
        let (mut buf, mut free) = ([0u8; 2048], Instant::now());
        while let Ok((n, sender)) = near.recv_from(&mut buf) {
            *from.lock().unwrap() = Some(sender);
            let now = Instant::now();
            let start = free.max(now);
            if start - now > queue {
                continue;
            }
            free = start + Duration::from_secs_f64(n as f64 / rate);
            let _ = due.send((buf[..n].to_vec(), free));
        }
    });
    via
}

#[test]
fn a_keyframe_longer_than_late_at_the_rate_comes_whole_and_the_frame_after_it_too() {
    // A keyframe of 400 KB on a path of 2 MB/s (0.2 s of it at least), the
    // next frame begun at once: LATE after its hand-over it was reset with
    // most of it still to go out, and the next came alone (the app asked
    // for another keyframe, as big). Now it has the time its bytes take.
    let (pc, tablet, _address) = pair();
    let came: Arc<std::sync::Mutex<Vec<(u32, u16)>>> = Arc::default();
    let kept = came.clone();
    tablet.serve("count", 1, move |incoming| {
        let mut buf = vec![0u8; 2048];
        while let Ok(Some(n)) = incoming.channel.recv(&mut buf, None) {
            if n == 0 {
                break;
            }
            if n >= 6 {
                let frame = u32::from_be_bytes(buf[..4].try_into().unwrap());
                kept.lock().unwrap().push((frame, u16::from_be_bytes(buf[4..6].try_into().unwrap())));
            }
        }
    });
    let quic = tablet.listen_quic("127.0.0.1:0".parse().unwrap()).unwrap();
    let session = pc.connect_quic(shaped(quic, 2_000_000.0, Duration::from_millis(400)), Duration::from_secs(3), "lan")
        .unwrap();
    until("datagrams proven", || session.rtt().is_some());
    let video = session.open("count", "v", Class::Video).unwrap();
    let piece = |frame: u32, piece: u16| {
        let mut data = vec![0u8; 1000];
        data[..4].copy_from_slice(&frame.to_be_bytes());
        data[4..6].copy_from_slice(&piece.to_be_bytes());
        data
    };
    for i in 0..400u16 {
        video.send_in_group(1, true, i == 399, &piece(1, i)).unwrap();
    }
    video.send_in_group(2, false, true, &piece(2, 0)).unwrap();
    let started = Instant::now();
    while !came.lock().unwrap().contains(&(2, 0)) && started.elapsed() < Duration::from_secs(3) {
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(100));
    let came = came.lock().unwrap().clone();
    let whole: Vec<(u32, u16)> = (0..400).map(|i| (1, i)).chain([(2, 0)]).collect();
    let stats = session.group_stats().expect("a QUIC path");
    assert!(came == whole, "{} of the keyframe's 400 pieces came, the next frame's {}; {stats}",
            came.iter().filter(|(f, _)| *f == 1).count(), came.contains(&(2, 0)));
    assert_eq!((stats.late, stats.superseded, stats.stopped), (0, 0, 0), "{stats}");
}

/// Channels opened one after the other while a transfer fills a QUIC path
/// at 100 KB/s, the PC's video streams on or off: how long each open took.
fn opens_behind_a_transfer_by_quic(streams: bool) -> Vec<Duration> {
    let (pc, tablet, _address) = pair();
    pc.video_streams(streams);
    let quic = tablet.listen_quic("127.0.0.1:0".parse().unwrap()).unwrap();
    let session = pc.connect_quic(shaped(quic, 100_000.0, Duration::from_millis(200)), Duration::from_secs(3), "lan")
        .unwrap();
    until("datagrams proven", || session.rtt().is_some());
    let bulk = session.open("echo", "bulk", Class::Control).unwrap();
    let draining = {
        let bulk = bulk.try_clone().unwrap();
        std::thread::spawn(move || {
            let mut buf = vec![0u8; 1 << 17];
            while let Ok(Some(n)) = bulk.recv(&mut buf, Some(Duration::from_secs(3))) {
                if n == 0 {
                    break;
                }
            }
        })
    };
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let sending = {
        let done = done.clone();
        std::thread::spawn(move || {
            let chunk = vec![7u8; 32 << 10];
            while !done.load(std::sync::atomic::Ordering::SeqCst) && bulk.send(&chunk).is_ok() {}
            bulk
        })
    };
    std::thread::sleep(Duration::from_millis(1500));  // the transfer's queues full
    let took = (0..3).map(|i| {
        let begun = Instant::now();
        let channel = session.open("echo", &format!("open{i}"), Class::Control).unwrap();
        let took = begun.elapsed();
        drop(channel);
        took
    }).collect();
    done.store(true, std::sync::atomic::Ordering::SeqCst);
    drop(sending.join().unwrap());
    let _ = draining.join();
    took
}

#[test]
fn a_channel_opens_ahead_of_a_transfer_on_a_slow_quic_path() {
    // The open and its answer go on each side's control stream, ahead of
    // what the transfer has in quinn, in the bridge and in the stream's TLS
    // (behind it, each took most of a second at this rate).
    let on = opens_behind_a_transfer_by_quic(true);
    let off = opens_behind_a_transfer_by_quic(false);
    let longest = |took: &[Duration]| took.iter().max().copied().unwrap();
    assert!(longest(&on) < Duration::from_millis(450), "opens behind a transfer took {on:?} ({off:?} with streams off)");
    assert!(longest(&off) > longest(&on), "streams off as fast as on: {off:?}, {on:?}");
}

#[test]
fn a_session_accepted_is_not_cut_by_a_slow_start() {
    // The listening side shut an accepted connection that was no session
    // HANDSHAKE_WHOLE (8 s) after it came, by a watch let go of only once
    // add() was done: a session up already (its handshake late, add()
    // closing the one before or telling Up meanwhile) had its path cut.
    // establish() bounds the handshake itself (each read and write under
    // the same 8 s): no watch now. Here telling Up takes 8.5 s.
    let (pc_id, pc_fp) = identity();
    let (tablet_id, tablet_fp) = identity();
    let tablet = Node::new("tablet", &tablet_id, trusting(&pc_fp)).unwrap();
    let (detached, left) = mpsc::channel();
    tablet.on_event(move |event| match event {
        Event::Up(_) => std::thread::sleep(Duration::from_millis(8500)),
        Event::Detached(_) => drop(detached.send(())),
        _ => {}
    });
    let address = tablet.listen("127.0.0.1:0".parse().unwrap()).unwrap();
    let pc = Node::new("pc", &pc_id, trusting(&tablet_fp)).unwrap();
    let session = pc.connect(address, Duration::from_secs(2)).unwrap();
    assert_eq!(left.recv_timeout(Duration::from_millis(9500)), Err(mpsc::RecvTimeoutError::Timeout),
               "the tablet's path cut as its session was taken");
    assert!(session.path().is_some(), "the PC's path cut");
    pc.close();
    tablet.close();
}

/// A stream path of kind from pc to tablet (a socket pair, as a cable or a
/// Bluetooth socket handed over): the session on it (the tablet's kept by
/// then: a path after it goes on with it), and the PC's end (shut down,
/// the path ends on both sides at once, as a cable pulled).
fn stream_path(pc: &Node, tablet: &Node, kind: &str) -> (Arc<plusone_link::Session>, std::os::unix::net::UnixStream) {
    let (ours, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
    let cut = ours.try_clone().unwrap();
    let (accepter, taken) = (tablet.clone(), kind.to_owned());
    std::thread::spawn(move || accepter.accept_stream(Box::new(theirs), &taken).map(|_| ()));
    let session = pc.connect_stream(Box::new(ours), kind).unwrap();
    until("the tablet's session", || tablet.sessions().first().is_some_and(|theirs| theirs.id == session.id));
    (session, cut)
}

/// The kinds of session's paths, the carrier first, and its state.
fn kinds(session: &plusone_link::Session) -> Vec<(String, &'static str)> {
    session.paths().iter().map(|path| (path.kind.clone(), path.state.name())).collect()
}

#[test]
fn a_carrier_lost_hands_over_to_its_reserve_with_nothing_lost() {
    // Two stream paths: bt, then usb, better, the carrier once heard
    // throughout 2 s, bt kept as a reserve on both sides. Numbered control
    // messages there and back (echoed) while the usb path ends on both
    // sides: the session goes on over bt at once, never detached, the
    // channel the same; none lost, none twice, in order. (A better path
    // retired the one before it, and its end left the session with none:
    // detached on both sides, waiting for the PC to dial.)
    let (pc, tablet, _address) = pair();
    let (pc_told, tablet_told) = (told(&pc), told(&tablet));
    let (session, _bt) = stream_path(&pc, &tablet, "bt");
    let (by_usb, usb) = stream_path(&pc, &tablet, "usb");
    assert!(Arc::ptr_eq(&by_usb, &session), "the same session, another path");
    let reserved = [("usb".to_owned(), "active"), ("bt".to_owned(), "standby")];
    until("on usb, bt a reserve, on the PC", || kinds(&session) == reserved);
    until("on usb, bt a reserve, on the tablet", || tablet.sessions().first().is_some_and(|s| kinds(s) == reserved));
    let control = session.open("echo", "numbered", Class::Control).unwrap();
    const COUNT: u32 = 3000;
    let sent = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let sender = {
        let (control, sent) = (control.try_clone().unwrap(), sent.clone());
        std::thread::spawn(move || {
            for i in 0..COUNT {
                control.send(&i.to_be_bytes()).unwrap();
                sent.store(i + 1, std::sync::atomic::Ordering::SeqCst);
                std::thread::sleep(Duration::from_micros(500));
            }
        })
    };
    let echoed = std::thread::spawn(move || {
        let mut buf = [0u8; 64];
        let mut got = Vec::new();
        while got.len() < COUNT as usize {
            match control.recv(&mut buf, WAIT) {
                Ok(Some(4)) => got.push(u32::from_be_bytes(buf[..4].try_into().unwrap())),
                other => panic!("after {} back: {other:?}", got.len()),
            }
        }
        got
    });
    until("some sent on usb", || sent.load(std::sync::atomic::Ordering::SeqCst) >= 500);
    let cut = Instant::now();
    usb.shutdown(std::net::Shutdown::Both).unwrap();
    until("on bt", || session.path().as_deref() == Some("bt"));
    let moved = cut.elapsed();
    let at_cut = sent.load(std::sync::atomic::Ordering::SeqCst);
    assert!(at_cut < COUNT, "all sent before the cut: send more");
    sender.join().unwrap();
    let got = echoed.join().unwrap();
    if let Some(i) = (0..COUNT as usize).find(|&i| got[i] != i as u32) {
        panic!("message {i} came back as {} ({at_cut} sent at the cut)", got[i]);
    }
    assert!(moved < Duration::from_millis(500), "on bt {moved:?} after the cut");
    assert_eq!(kinds(&session), [("bt".to_owned(), "active")]);
    let (usb, bt) = (Some("usb".to_owned()), Some("bt".to_owned()));
    for (side, told) in [("the PC", &pc_told), ("the tablet", &tablet_told)] {
        let said: Vec<_> = told.try_iter().map(|(event, path, _)| (event, path)).collect();
        assert_eq!(said, [("up", bt.clone()), ("moved", usb.clone()), ("moved", bt.clone())], "{side}");
    }
    assert!(!session.is_closed());
}

/// A stream between a and b through a relay that counts the bytes each
/// way: (a's end, b's end, the counts).
fn counted() -> (std::os::unix::net::UnixStream, std::os::unix::net::UnixStream, Arc<[std::sync::atomic::AtomicU64; 2]>) {
    use std::io::{Read, Write};
    let (a, relay_a) = std::os::unix::net::UnixStream::pair().unwrap();
    let (b, relay_b) = std::os::unix::net::UnixStream::pair().unwrap();
    let counts: Arc<[std::sync::atomic::AtomicU64; 2]> = Arc::default();
    for (way, (mut from, mut to)) in [(relay_a.try_clone().unwrap(), relay_b.try_clone().unwrap()), (relay_b, relay_a)]
        .into_iter().enumerate() {
        let counts = counts.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 16384];
            while let Ok(n) = from.read(&mut buf) {
                if n == 0 || to.write_all(&buf[..n]).is_err() {
                    break;
                }
                counts[way].fetch_add(n as u64, std::sync::atomic::Ordering::Relaxed);
            }
            let _ = to.shutdown(std::net::Shutdown::Both);
        });
    }
    (a, b, counts)
}

#[test]
fn a_reserve_carries_its_pings_and_nothing_else() {
    // A bt reserve beside a usb carrier carrying a transfer both ways (8 MiB
    // echoed): on the reserve, each way, a ping a second (37 bytes with
    // TLS's), nothing more.
    let (pc, tablet, _address) = pair();
    let (pcs, tablets, counts) = counted();
    std::thread::spawn({
        let tablet = tablet.clone();
        move || tablet.accept_stream(Box::new(tablets), "bt").map(|_| ())
    });
    let session = pc.connect_stream(Box::new(pcs), "bt").unwrap();
    until("the tablet's session", || tablet.sessions().first().is_some_and(|theirs| theirs.id == session.id));
    let (by_usb, _usb) = stream_path(&pc, &tablet, "usb");
    assert!(Arc::ptr_eq(&by_usb, &session), "the same session, another path");
    let reserved = [("usb".to_owned(), "active"), ("bt".to_owned(), "standby")];
    let started = Instant::now();
    while kinds(&session) != reserved || tablet.sessions().first().is_none_or(|s| kinds(s) != reserved) {
        assert!(started.elapsed() < Duration::from_secs(8), "on usb, bt a reserve: not in time: {:?}, the tablet's {:?}",
                session.paths(), tablet.sessions().first().map(|s| s.paths()));
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(500));
    let before = [0, 1].map(|way| counts[way].load(std::sync::atomic::Ordering::Relaxed));
    let started = Instant::now();
    let bulk = session.open("echo", "bulk", Class::Control).unwrap();
    let reader = {
        let bulk = bulk.try_clone().unwrap();
        std::thread::spawn(move || {
            let mut buf = vec![0u8; 1 << 17];
            let mut got = 0;
            while got < 128 * (64 << 10) {
                match bulk.recv(&mut buf, WAIT) {
                    Ok(Some(n)) if n > 0 => got += n,
                    _ => break,
                }
            }
            got
        })
    };
    let chunk = vec![7u8; 64 << 10];
    for _ in 0..128 {
        bulk.send(&chunk).unwrap();
    }
    assert_eq!(reader.join().unwrap(), 128 * (64 << 10));
    std::thread::sleep(Duration::from_secs(3).saturating_sub(started.elapsed()));
    let seconds = started.elapsed().as_secs_f64();
    for way in [0, 1] {
        let bytes = counts[way].load(std::sync::atomic::Ordering::Relaxed) - before[way];
        assert!(bytes > 0 && bytes as f64 <= 37.0 * (seconds + 2.0), "{bytes} bytes on the reserve in {seconds:.1} s");
    }
    assert_eq!(kinds(&session), reserved);
}

/// A stream between a and b through a relay that holds what comes while
/// paused (as a network gone silent a while, what was on its way delivered
/// as it comes back): (a's end, b's end, the pause).
fn pausable() -> (std::os::unix::net::UnixStream, std::os::unix::net::UnixStream, Arc<std::sync::atomic::AtomicBool>) {
    use std::io::{Read, Write};
    let (a, relay_a) = std::os::unix::net::UnixStream::pair().unwrap();
    let (b, relay_b) = std::os::unix::net::UnixStream::pair().unwrap();
    let paused = Arc::new(std::sync::atomic::AtomicBool::new(false));
    for (mut from, mut to) in [(relay_a.try_clone().unwrap(), relay_b.try_clone().unwrap()), (relay_b, relay_a)] {
        let paused = paused.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 16384];
            let wait = || while paused.load(std::sync::atomic::Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(5));
            };
            loop {
                wait();
                let n = match from.read(&mut buf) {
                    Ok(n) if n > 0 => n,
                    _ => break,
                };
                wait();
                if to.write_all(&buf[..n]).is_err() {
                    break;
                }
            }
            let _ = to.shutdown(std::net::Shutdown::Both);
        });
    }
    (a, b, paused)
}

#[test]
fn a_path_gone_suspect_is_not_made_the_carrier_again_for_a_while() {
    // p2p (Wi-Fi Direct) the carrier, bt a reserve; p2p silent 2.5 s:
    // suspect on both sides, and bt the carrier at once. Heard again, p2p
    // is a reserve, better, but not made the carrier again (it was, 2 s
    // after, and went with the next silence: a Wi-Fi coming and going took
    // the session along each time); unless it is the only one left: bt
    // cut, p2p the carrier at once. Never detached.
    let (pc, tablet, _address) = pair();
    let (pc_told, tablet_told) = (told(&pc), told(&tablet));
    let (session, bt) = stream_path(&pc, &tablet, "bt");
    let (pcs, tablets, paused) = pausable();
    std::thread::spawn({
        let tablet = tablet.clone();
        move || tablet.accept_stream(Box::new(tablets), "p2p").map(|_| ())
    });
    assert!(Arc::ptr_eq(&pc.connect_stream(Box::new(pcs), "p2p").unwrap(), &session), "the same session, another path");
    let theirs = tablet.sessions().pop().unwrap();
    let on = |kind: &str| session.path().as_deref() == Some(kind) && theirs.path().as_deref() == Some(kind);
    until("on p2p on both sides", || on("p2p") && session.paths().len() == 2 && theirs.paths().len() == 2);
    paused.store(true, std::sync::atomic::Ordering::SeqCst);
    let silent = Instant::now();
    until("on bt on both sides", || on("bt"));
    let moved = silent.elapsed();
    assert!(moved >= Duration::from_millis(1400) && moved < Duration::from_millis(2300), "on bt {moved:?} after the silence");
    std::thread::sleep(Duration::from_millis(2500).saturating_sub(silent.elapsed()));
    paused.store(false, std::sync::atomic::Ordering::SeqCst);
    let reserved = [("bt".to_owned(), "active"), ("p2p".to_owned(), "standby")];
    until("p2p heard again, a reserve", || kinds(&session) == reserved && kinds(&theirs) == reserved);
    std::thread::sleep(Duration::from_secs(4));
    assert_eq!((kinds(&session), kinds(&theirs)), (reserved.to_vec(), reserved.to_vec()), "p2p the carrier again");
    let cut = Instant::now();
    bt.shutdown(std::net::Shutdown::Both).unwrap();
    until("on p2p, the only one", || on("p2p"));
    assert!(cut.elapsed() < Duration::from_millis(500), "on p2p {:?} after bt was cut", cut.elapsed());
    for (side, told) in [("the PC", &pc_told), ("the tablet", &tablet_told)] {
        let said: Vec<_> = told.try_iter().map(|(event, path, _)| (event, path.unwrap_or_default())).collect();
        let expected = [("up", "bt"), ("moved", "p2p"), ("moved", "bt"), ("moved", "p2p")].map(|(e, p)| (e, p.to_owned()));
        assert_eq!(said, expected, "{side}");
    }
}

#[test]
fn a_cable_is_the_carrier_again_each_time_it_is_plugged_back() {
    // lan the carrier; the cable plugged: a usb path, the carrier once heard
    // throughout 2 s, on both sides; pulled: lan at once. Plugged back (a
    // new usb path each time), the carrier again 2 s on, three times; and
    // gone silent while it carried (the tablet stalled), lan at once, and
    // the cable the carrier again once heard throughout 2 s. (Each pull
    // held the cable off the carrier's place for 60 s, as a Wi-Fi that
    // flaps: it stayed a reserve while the user plugged it again and
    // again.)
    let (pc, tablet, address) = pair();
    let session = pc.connect(address, Duration::from_secs(2)).unwrap();
    until("the tablet's session", || tablet.sessions().first().is_some_and(|theirs| theirs.id == session.id));
    let theirs = tablet.sessions().pop().unwrap();
    let on = |kind: &str| session.path().as_deref() == Some(kind) && theirs.path().as_deref() == Some(kind);
    let alone = || session.paths().len() == 1 && theirs.paths().len() == 1;
    for plug in 1..=3 {
        let (by_cable, cable) = stream_path(&pc, &tablet, "usb");
        assert!(Arc::ptr_eq(&by_cable, &session), "plug {plug}: the same session, another path");
        let plugged = Instant::now();
        until("on usb on both sides", || on("usb"));
        assert!(plugged.elapsed() < Duration::from_millis(4500), "plug {plug}: on usb {:?} after", plugged.elapsed());
        cable.shutdown(std::net::Shutdown::Both).unwrap();
        let pulled = Instant::now();
        until("on lan on both sides", || on("lan") && alone());
        assert!(pulled.elapsed() < Duration::from_millis(500), "plug {plug}: on lan {:?} after", pulled.elapsed());
    }
    let (pcs, tablets, paused) = pausable();
    std::thread::spawn({
        let tablet = tablet.clone();
        move || tablet.accept_stream(Box::new(tablets), "usb").map(|_| ())
    });
    assert!(Arc::ptr_eq(&pc.connect_stream(Box::new(pcs), "usb").unwrap(), &session), "the same session, another path");
    until("on usb on both sides", || on("usb"));
    paused.store(true, std::sync::atomic::Ordering::SeqCst);
    until("on lan on both sides", || on("lan"));
    paused.store(false, std::sync::atomic::Ordering::SeqCst);
    let heard = Instant::now();
    until("on usb again on both sides", || on("usb"));
    assert!(heard.elapsed() < Duration::from_millis(4500), "on usb {:?} after it was heard again", heard.elapsed());
    assert!(!session.is_closed());
}

#[test]
fn a_session_closed_as_its_carrier_goes_says_bye_over_its_reserve() {
    // usb the carrier, its stream full (the relay holding what comes, a
    // transfer under way): the PC closes the session, and usb ends while
    // its "bye" waits behind the transfer. bt takes the carrier's place
    // all the same: what usb had not delivered goes again on it, then the
    // bye, and the tablet's session is over at once. (Closing, the carrier
    // lost was not replaced: what waited went on bt as it was, numbered
    // past what the tablet had, which lost that path too; the bye never
    // came, and the tablet waited for a path.)
    let (pc, tablet, _address) = pair();
    let (tell, told) = mpsc::channel();
    tablet.on_event(move |event| {
        let said = match event {
            Event::Detached(_) => "detached".to_owned(),
            Event::Gone(_, reason) => reason,
            _ => return,
        };
        let _ = tell.send(said);
    });
    let (session, _bt) = stream_path(&pc, &tablet, "bt");
    let (pcs, tablets, paused) = pausable();
    std::thread::spawn({
        let tablet = tablet.clone();
        move || tablet.accept_stream(Box::new(tablets), "usb").map(|_| ())
    });
    let usb = pcs.try_clone().unwrap();
    assert!(Arc::ptr_eq(&pc.connect_stream(Box::new(pcs), "usb").unwrap(), &session), "the same session, another path");
    let theirs = tablet.sessions().pop().unwrap();
    until("on usb on both sides", || session.path().as_deref() == Some("usb") && theirs.path().as_deref() == Some("usb")
          && session.paths().len() == 2 && theirs.paths().len() == 2);
    let sink = session.open("echo", "bulk", Class::Control).unwrap();
    paused.store(true, std::sync::atomic::Ordering::SeqCst);
    let filling = std::thread::spawn(move || {
        let chunk = vec![7u8; 64 << 10];
        for _ in 0..24 {
            if sink.send(&chunk).is_err() {
                break;
            }
        }
        sink
    });
    std::thread::sleep(Duration::from_millis(300));  // usb's stream full: the PC's queue waits
    let closing = {
        let session = session.clone();
        std::thread::spawn(move || session.close())
    };
    std::thread::sleep(Duration::from_millis(50));
    usb.shutdown(std::net::Shutdown::Both).unwrap();
    closing.join().unwrap();
    assert_eq!(told.recv_timeout(Duration::from_secs(2)).as_deref(), Ok("closed by the other side"));
    drop(filling.join().unwrap());
}

/// The camera's direction: the tablet (the side that listens, and answers the
/// hello) opens a Video channel toward the PC, which serves it, and sends a
/// frame's pieces in groups; they go on QUIC streams (the tablet's controller
/// holds the rate), and the PC's end sees each message as it was written.
#[test]
fn the_tablet_sends_video_in_groups_to_the_pc_by_quic() {
    let (pc_id, pc_fp) = identity();
    let (tablet_id, tablet_fp) = identity();
    let tablet = Node::new("tablet", &tablet_id, trusting(&pc_fp)).unwrap();
    let pc = Node::new("pc", &pc_id, trusting(&tablet_fp)).unwrap();
    let (heard, pieces) = mpsc::channel();
    pc.serve("camera-media", 1, move |incoming| {
        let mut buf = vec![0u8; 2048];
        while let Ok(Some(n)) = incoming.channel.recv(&mut buf, Some(Duration::from_secs(2))) {
            if n == 0 {
                break;
            }
            let _ = heard.send((u32::from_be_bytes(buf[..4].try_into().unwrap()),
                                u16::from_be_bytes(buf[4..6].try_into().unwrap()), n));
        }
    });
    let address = tablet.listen("127.0.0.1:0".parse().unwrap()).unwrap();
    tablet.listen_quic("127.0.0.1:0".parse().unwrap()).unwrap();
    pc.upgrade_to_quic(true);
    let session_of_pc = pc.connect(address, Duration::from_secs(2)).unwrap();
    until("on QUIC", || session_of_pc.by_quic());
    until("datagrams proven", || session_of_pc.rtt().is_some());
    // The tablet's own end of the session, whichever side dialled.
    let session = loop {
        if let Some(session) = tablet.session(&pc_fp) {
            break session;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    until("the tablet's QUIC", || session.by_quic());
    let video = session.open("camera-media", "ab12cd34", Class::Video).unwrap();
    for frame in 0..30u32 {
        for piece in 0..10u16 {
            let mut data = vec![0u8; 1000];
            data[..4].copy_from_slice(&frame.to_be_bytes());
            data[4..6].copy_from_slice(&piece.to_be_bytes());
            video.send_in_group(frame, frame == 0, piece == 9, &data).unwrap();
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    std::thread::sleep(Duration::from_millis(500));
    drop(video);
    let got: Vec<(u32, u16, usize)> = pieces.try_iter().collect();
    assert!(got.len() >= 295, "{} of 300 came", got.len());
    assert!(got.iter().all(|(_, _, n)| *n == 1000), "a message not as it was written");
    for frame in 0..30u32 {
        let in_frame: Vec<u16> = got.iter().filter(|(f, _, _)| *f == frame).map(|(_, p, _)| *p).collect();
        assert!(in_frame.windows(2).all(|w| w[0] < w[1]), "frame {frame}: {in_frame:?}");
    }
    let stats = session.group_stats().expect("a QUIC path");
    assert_eq!((stats.groups, stats.late, stats.dropped), (30, 0, 0), "{stats}");
    assert!(stats.stream_bytes >= 300 * 1000, "{stats}");
}
