//! Plus One on Windows from the command line (plusone.exe; the window
//! and the tray icon are plusone-app.exe): the
//! tablet paired, then the desktop shown on it with its pen and fingers as
//! Windows' own, over the same link and protocol as on Linux.
//!
//!   plusone pair <tablet's address>   pair (the tablet in "Pair a new PC")
//!   plusone tablets                   the paired tablets
//!   plusone forget <id>               forget one
//!   plusone monitors                  the monitors that can be shown
//!   plusone encoders                  the GPU's H.264 encoders
//!   plusone speakers [--address ...]  the PC's sound on the tablet only
//!   plusone camera [--back] [--1080p] [--seconds N] [--snapshot FILE.bmp]
//!                                     the tablet's camera received and decoded here
//!   plusone install-camera            (as administrator) the webcam's part Windows loads
//!   plusone webcam [--back]           the tablet's camera as this PC's webcam
//!   plusone [display] [options]       the desktop on the tablet
//!       --address IP[:PORT]  where the tablet is (else: where it was, mDNS)
//!       --tablet-id ID       which paired tablet (when there are several)
//!       --monitor N          which monitor (plusone monitors; else a
//!                            virtual one if there is one, else the primary)
//!       --fps N              frames a second at most (60)
//!       --kbps N             the bitrate at most (8000 for 1920x1200)
//!       --size WxH           the picture's size (else the tablet's proportions)
//!       --no-touch           the tablet's pen and fingers not used
//!       --speakers           the PC's sound on the tablet too

use plus_one_windows::{webcam, camera, capture, config, display, encode, link, mf, pairing, speakers};

use std::io::Write;
use std::net::SocketAddr;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

fn value(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned()
}

fn number(args: &[String], name: &str, default: u32) -> Result<u32, String> {
    match value(args, name) {
        Some(v) => v.parse().map_err(|_| format!("{name}: not a number: {v}")),
        None => Ok(default),
    }
}

fn pair(args: &[String]) -> Result<(), String> {
    let address = args.get(1).ok_or("plusone pair <tablet's address, as the tablet shows it>")?;
    let address: SocketAddr = address.parse().or_else(|_| {
        address.parse::<std::net::IpAddr>().map(|ip| SocketAddr::new(ip, pairing::APP_PORT))
    }).map_err(|_| format!("not an address: {address}"))?;
    println!("Pairing with the tablet at {address}...");
    let (fingerprint, name) = pairing::pair(address, |name, code| {
        println!();
        println!("  {name} shows a code: is it {} {}?", &code[..3], &code[3..]);
        print!("  Confirm it on the tablet too, then here [y/N]: ");
        let _ = std::io::stdout().flush();
        let mut answer = String::new();
        let _ = std::io::stdin().read_line(&mut answer);
        matches!(answer.trim().to_lowercase().as_str(), "y" | "yes" | "s" | "si" | "sì")
    })?;
    println!("Paired with {name} ({}).", &fingerprint[..16]);
    Ok(())
}

fn tablets() -> Result<(), String> {
    let paired = config::paired();
    if paired.is_empty() {
        println!("No tablet paired yet: plusone pair <tablet's address>");
    }
    for (fp, entry) in paired {
        let at = entry["link_at"].as_str().map(|a| format!(", last at {a}")).unwrap_or_default();
        println!("{}  {}{at}", &fp[..16], config::paired_name(&entry));
    }
    Ok(())
}

fn monitors() -> Result<(), String> {
    for (i, m) in capture::monitors()?.iter().enumerate() {
        println!("{i}: {} {}x{} at ({}, {}){}", m.name, m.width(), m.height(), m.rect.left, m.rect.top,
                 if m.primary { ", primary" } else { "" });
    }
    Ok(())
}

/// Capture, conversion and encoding measured on a monitor, no tablet
/// needed: what the desktop would cost here.
fn bench(args: &[String]) -> Result<(), String> {
    let monitor = display::choose_monitor(value(args, "--monitor").and_then(|m| m.parse().ok()))?;
    let size = (1920usize, 1200usize);
    let content = encode::content_rect((monitor.width(), monitor.height()), size);
    println!("{} {}x{} into {}x{} at {:?}", monitor.name, monitor.width(), monitor.height(), size.0, size.1, content);
    let mut capture = capture::Capture::new(monitor)?;
    let mut encoder = encode::Encoder::new(size.0, size.1, 60, 8000)?;
    println!("encoder: {}", encoder.name());
    let mut picture = encode::I420::new(size.0, size.1);
    let (mut grabbed, mut converted, mut encoded, mut bytes, mut keys) = (Vec::new(), Vec::new(), Vec::new(), 0usize, 0);
    let started = std::time::Instant::now();
    let mut frames = 0;
    while frames < 120 && started.elapsed() < std::time::Duration::from_secs(20) {
        let t = std::time::Instant::now();
        let Some(frame) = capture.next(100)? else {
            if frames == 0 { continue } else { break }
        };
        grabbed.push(t.elapsed().as_secs_f64() * 1000.0);
        let t = std::time::Instant::now();
        encode::convert(frame, &mut picture, content);
        converted.push(t.elapsed().as_secs_f64() * 1000.0);
        let t = std::time::Instant::now();
        if frames % 30 == 0 {
            encoder.keyframe();
        }
        for (data, key, _) in encoder.encode(&picture, 0)? {
            if bytes == 0 && !(data.starts_with(&[0, 0, 0, 1]) || data.starts_with(&[0, 0, 1])) {
                return Err(format!("the encoder's output is not Annex B: {:02x?}", &data[..data.len().min(8)]));
            }
            if key {
                // A keyframe the tablet can start from: SPS (7) and PPS (8) before the IDR (5).
                let types: Vec<u8> = data.windows(4).filter(|w| w[..3] == [0, 0, 1]).map(|w| w[3] & 0x1f).collect();
                if !(types.contains(&7) && types.contains(&8) && types.contains(&5)) {
                    return Err(format!("a keyframe without its SPS and PPS: NAL units {types:?}"));
                }
            }
            bytes += data.len();
            keys += key as usize;
        }
        encoded.push(t.elapsed().as_secs_f64() * 1000.0);
        frames += 1;
    }
    let median = |v: &mut Vec<f64>| { v.sort_by(|a, b| a.partial_cmp(b).unwrap()); v.get(v.len() / 2).copied().unwrap_or(0.0) };
    println!("{frames} frames: copied {:.1} ms, converted {:.1} ms, encoded {:.1} ms (medians); {} keyframes, {} KB",
             median(&mut grabbed), median(&mut converted), median(&mut encoded), keys, bytes / 1024);
    Ok(())
}

fn display(args: &[String]) -> Result<(), String> {
    let address = value(args, "--address").map(|a| link::parse_address(&a)).transpose()?;
    let (fingerprint, name) = link::tablet(value(args, "--tablet-id").as_deref())?;
    let size = value(args, "--size").map(|s| {
        s.split_once('x').and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?))).ok_or(format!("--size: WxH, not {s}"))
    }).transpose()?;
    let options = display::Options {
        monitor: value(args, "--monitor").map(|m| m.parse().map_err(|_| format!("--monitor: {m}"))).transpose()?,
        fps: number(args, "--fps", 60)?,
        kbps: number(args, "--kbps", 8000)?,
        size,
        touch: !args.iter().any(|a| a == "--no-touch"),
    };
    let node = link::node()?;
    println!("Looking for {name}...");
    let session = link::connect(&node, &fingerprint, address)?;
    println!("Connected to {name} ({}). The desktop goes to the tablet; Ctrl+C ends it.", session.path().unwrap_or_default());
    let stop = Arc::new(AtomicBool::new(false));
    let sound = args.iter().any(|a| a == "--speakers").then(|| {
        let (session, stop) = (session.clone(), stop.clone());
        std::thread::spawn(move || {
            if let Err(e) = speakers::run(session, stop, || {}) {
                eprintln!("speakers: {e}");
            }
        })
    });
    let result = display::run(session.clone(), options, stop.clone(), Arc::new(|_| {}));
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    if let Some(sound) = sound {
        let _ = sound.join();
    }
    session.close();
    node.close();
    result
}

fn camera_test(args: &[String]) -> Result<(), String> {
    let address = value(args, "--address").map(|a| link::parse_address(&a)).transpose()?;
    let (fingerprint, name) = link::tablet(value(args, "--tablet-id").as_deref())?;
    let seconds = number(args, "--seconds", 10)?;
    let options = camera::Options::new(if args.iter().any(|a| a == "--back") { "back" } else { "front" },
                                       args.iter().any(|a| a == "--1080p"));
    let node = link::node()?;
    camera::serve(&node);
    println!("Looking for {name}...");
    let session = link::connect(&node, &fingerprint, address)?;
    let stop = AtomicBool::new(false);
    let started = std::time::Instant::now();
    let (mut count, mut last) = (0u32, None);
    let mut second = std::time::Instant::now();
    let result = camera::run(session.clone(), &options, &|| stop.load(std::sync::atomic::Ordering::SeqCst), |a| println!("The camera: {a:?}"), |picture| {
        count += 1;
        if second.elapsed().as_secs() >= 1 {
            println!("{count} pictures, {}x{}", picture.width, picture.height);
            second = std::time::Instant::now();
        }
        last = Some(picture);
        if started.elapsed().as_secs() >= seconds as u64 {
            stop.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }).map_err(|e| e.to_string());
    if let (Some(path), Some(picture)) = (value(args, "--snapshot"), last.as_ref()) {
        std::fs::write(&path, camera::bmp(picture)).map_err(|e| format!("{path}: {e}"))?;
        println!("The last picture: {path}");
    }
    session.close();
    node.close();
    result
}

fn webcam_run(args: &[String]) -> Result<(), String> {
    let address = value(args, "--address").map(|a| link::parse_address(&a)).transpose()?;
    let (fingerprint, name) = link::tablet(value(args, "--tablet-id").as_deref())?;
    let facing = if args.iter().any(|a| a == "--back") { "back" } else { "front" };
    let node = link::node()?;
    camera::serve(&node);
    println!("The webcam \"{}\" is there while this runs; Ctrl+C ends it.", webcam::NAME);
    let result = webcam::run(&|| false, &|| link::connect(&node, &fingerprint, address), &|| facing.to_owned(),
                             &|state| println!("{name}: {state:?}"));
    node.close();
    result
}

fn sound(args: &[String]) -> Result<(), String> {
    let address = value(args, "--address").map(|a| link::parse_address(&a)).transpose()?;
    let (fingerprint, name) = link::tablet(value(args, "--tablet-id").as_deref())?;
    let node = link::node()?;
    println!("Looking for {name}...");
    let session = link::connect(&node, &fingerprint, address)?;
    let stop = Arc::new(AtomicBool::new(false));
    let result = speakers::run(session.clone(), stop, || println!("The PC's sound plays on {name}; Ctrl+C ends it."))
        .map_err(|e| e.to_string());
    session.close();
    node.close();
    result
}

fn main() {
    // Coordinates in physical pixels on every monitor (capture and input agree).
    unsafe {
        let _ = windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
            windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("pair") => pair(&args),
        Some("tablets") => tablets(),
        Some("forget") => args.get(1).ok_or("plusone forget <id>".to_owned()).and_then(|id| {
            let fp = config::paired().keys().find(|fp| fp.starts_with(id.as_str())).cloned().ok_or("no such tablet")?;
            config::forget(&fp).map(|_| println!("Forgotten."))
        }),
        Some("monitors") => monitors(),
        Some("bench") => bench(&args),
        Some("encoders") => mf::encoders().map(|list| {
            for (name, _) in list {
                println!("{name}");
            }
        }),
        Some("help") | Some("--help") | Some("-h") => {
            println!("{}", include_str!("cli.rs").lines().take_while(|l| l.starts_with("//!"))
                .map(|l| l.trim_start_matches("//!").strip_prefix(' ').unwrap_or("")).collect::<Vec<_>>().join("\n"));
            Ok(())
        }
        Some("speakers") => sound(&args[1..]),
        Some("camera") => camera_test(&args[1..]),
        Some("webcam") => webcam_run(&args[1..]),
        Some("webcam-pattern") => (|| -> Result<(), String> {
            // Bars into the camera while a program watches it (no tablet): a test of the DLL's side.
            let _camera = webcam::VirtualCamera::new()?;
            let started = std::time::Instant::now();
            let mut shared = None;
            while started.elapsed().as_secs() < number(&args, "--seconds", 15)? as u64 {
                if shared.is_none() {
                    shared = plus_one_windows::vcam_shared::Shared::open().ok();
                }
                if let Some((w, h)) = shared.as_ref().and_then(|s| s.wanted()) {
                    let mut p = camera::Nv12::black(w, h);
                    let t = started.elapsed().as_millis() as usize / 33;
                    for y in 0..h {
                        for x in 0..w {
                            p.data[y * w + x] = (((x + t * 4) * 8 / w) * 30 + 16) as u8;
                        }
                    }
                    shared.as_ref().unwrap().write(w, h, &p.data);
                }
                std::thread::sleep(std::time::Duration::from_millis(33));
            }
            Ok(())
        })(),
        Some("webcams") => webcam::list().map(|names| names.iter().for_each(|n| println!("{n}"))),
        Some("webcam-peek") => {
            let seconds = number(&args, "--seconds", 5).unwrap_or(5) as u64;
            webcam::peek(webcam::NAME, seconds).and_then(|(count, last)| {
                println!("{count} pictures in {seconds} s");
                match (value(&args, "--snapshot"), last) {
                    (Some(path), Some(p)) => std::fs::write(&path, camera::bmp(&p)).map_err(|e| e.to_string()),
                    _ => Ok(()),
                }
            })
        }
        Some("install-camera") => webcam::install_here().map(|path| println!("Installed: {}", path.display())),
        Some("display") => display(&args[1..]),
        _ => display(&args),
    };
    if let Err(e) = result {
        eprintln!("plusone: {e}");
        std::process::exit(1);
    }
}
