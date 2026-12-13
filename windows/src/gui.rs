//! Plus One's window on Windows (plusone-app.exe), as gui.py's on GNOME: a
//! sidebar with the tablet on top and what it does (the second screen, the
//! tablets, general settings), each page with its button and settings;
//! pairing in a window of its own, with the code both screens show. An
//! icon in the notification area keeps it ready once the window is closed:
//! the second screen and the speakers on and off from there, Exit to end it.
//! The second screen and the speakers share one session with the tablet.

#![windows_subsystem = "windows"]

mod i18n;

use eframe::egui::{self, Color32, RichText};
use i18n::tr;
use plus_one_windows::display::{self, Report};
use plus_one_windows::settings::{self, Settings, QUALITIES};
use plus_one_windows::speakers::{self, Problem};
use plus_one_windows::webcam::{self, State as Webcam};
use plus_one_windows::{camera, capture, config, link, pairing};
use plusone_link::{Node, Session};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

const WEBSITE: &str = "https://github.com/GabrieleSantangelo/PlusOne";
const ACCENT: Color32 = Color32::from_rgb(0x35, 0x84, 0xe4);

#[derive(Clone, Debug, PartialEq)]
enum Status {
    Idle,
    Connecting,
    Streaming(String),
    Failed(String),
}

/// The speakers, as the window shows them.
#[derive(Clone, Debug, PartialEq)]
enum Sound {
    Off,
    /// Looking for the tablet (why not yet, if known).
    Waiting(String),
    Playing,
    /// The tablet said no: "off" and the like.
    Refused(String),
}

/// The second screen and the speakers, started and stopped from the window
/// or the tray, on one node and one session with the tablet.
struct Controller {
    status: Mutex<Status>,
    detail: Mutex<String>,
    stop: Mutex<Option<Arc<AtomicBool>>>,
    settings: Mutex<Settings>,
    ctx: Mutex<Option<egui::Context>>,
    node: Mutex<Option<Node>>,
    /// One connects at a time: the second finds the first's session.
    connecting: Mutex<()>,
    screen_on: AtomicBool,
    sound: Mutex<Sound>,
    sound_stop: Mutex<Option<Arc<AtomicBool>>>,
    webcam: Mutex<Option<Webcam>>,
    webcam_problem: Mutex<String>,
    webcam_stop: Mutex<Option<Arc<AtomicBool>>>,
    installing: AtomicBool,
}

/// Seconds, or until stop.
fn wait(stop: &AtomicBool, seconds: u64) {
    let until = Instant::now() + Duration::from_secs(seconds);
    while !stop.load(Ordering::SeqCst) && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(100));
    }
}

impl Controller {
    fn repaint(&self) {
        if let Some(ctx) = self.ctx.lock().unwrap().as_ref() {
            ctx.request_repaint();
        }
    }

    fn set(&self, status: Status) {
        *self.status.lock().unwrap() = status;
        self.repaint();
    }

    fn status(&self) -> Status {
        self.status.lock().unwrap().clone()
    }

    fn busy(&self) -> bool {
        matches!(self.status(), Status::Connecting | Status::Streaming(_))
    }

    fn toggle(self: &Arc<Self>) {
        if self.busy() {
            self.stop();
        } else {
            self.start();
        }
    }

    fn stop(&self) {
        if let Some(stop) = self.stop.lock().unwrap().take() {
            stop.store(true, Ordering::SeqCst);
        }
    }

    fn start(self: &Arc<Self>) {
        if self.busy() {
            return;
        }
        let settings = self.settings.lock().unwrap().clone();
        let stop = Arc::new(AtomicBool::new(false));
        *self.stop.lock().unwrap() = Some(stop.clone());
        self.set(Status::Connecting);
        self.detail.lock().unwrap().clear();
        let me = self.clone();
        std::thread::Builder::new().name("second-screen".into()).spawn(move || {
            let result = me.run(&settings, stop.clone());
            me.stop.lock().unwrap().take();
            me.set(match result {
                Err(e) if !stop.load(Ordering::SeqCst) => Status::Failed(e),
                _ => Status::Idle,
            });
        }).ok();
    }

    /// The session with the tablet in use: the one there is, else a new one.
    fn session(&self, settings: &Settings) -> Result<Arc<Session>, String> {
        let _one = self.connecting.lock().unwrap();
        let (fingerprint, _name) = link::tablet(settings.tablet.as_deref())?;
        let address = Some(settings.address.trim()).filter(|a| !a.is_empty()).map(link::parse_address).transpose()?;
        let node = {
            let mut node = self.node.lock().unwrap();
            if node.is_none() {
                let made = link::node()?;
                camera::serve(&made);
                *node = Some(made);
            }
            node.clone().unwrap()
        };
        link::connect(&node, &fingerprint, address)
    }

    fn sound_on(&self) -> bool {
        self.sound_stop.lock().unwrap().is_some()
    }

    fn sound(&self) -> Sound {
        self.sound.lock().unwrap().clone()
    }

    fn set_sound(&self, sound: Sound) {
        *self.sound.lock().unwrap() = sound;
        self.repaint();
    }

    fn webcam_on(&self) -> bool {
        self.webcam_stop.lock().unwrap().is_some()
    }

    fn webcam(&self) -> Option<Webcam> {
        self.webcam.lock().unwrap().clone()
    }

    fn set_webcam(&self, state: Option<Webcam>) {
        *self.webcam.lock().unwrap() = state;
        self.repaint();
    }

    fn stop_webcam(&self) {
        if let Some(stop) = self.webcam_stop.lock().unwrap().take() {
            stop.store(true, Ordering::SeqCst);
        }
        self.set_webcam(None);
    }

    /// The webcam there, fed from the tablet whenever a program watches it.
    fn start_webcam(self: &Arc<Self>) {
        let stop = {
            let mut slot = self.webcam_stop.lock().unwrap();
            if slot.is_some() {
                return;
            }
            let stop = Arc::new(AtomicBool::new(false));
            *slot = Some(stop.clone());
            stop
        };
        self.webcam_problem.lock().unwrap().clear();
        self.set_webcam(Some(Webcam::Idle));
        let me = self.clone();
        std::thread::Builder::new().name("webcam".into()).spawn(move || {
            let result = webcam::run(&|| stop.load(Ordering::SeqCst),
                                     &|| { let settings = me.settings.lock().unwrap().clone(); me.session(&settings) },
                                     &|| me.settings.lock().unwrap().camera_facing.clone(),
                                     &|state| me.set_webcam(Some(state)));
            if let Err(e) = result {
                *me.webcam_problem.lock().unwrap() = e;
            }
            let mut slot = me.webcam_stop.lock().unwrap();
            if slot.as_ref().is_some_and(|s| Arc::ptr_eq(s, &stop)) {
                *slot = None;
            }
            drop(slot);
            me.set_webcam(None);
        }).ok();
    }

    fn stop_sound(&self) {
        if let Some(stop) = self.sound_stop.lock().unwrap().take() {
            stop.store(true, Ordering::SeqCst);
        }
        self.set_sound(Sound::Off);
    }

    /// The PC's sound on the tablet whenever it is there, until stop_sound().
    fn start_sound(self: &Arc<Self>) {
        let stop = {
            let mut slot = self.sound_stop.lock().unwrap();
            if slot.is_some() {
                return;
            }
            let stop = Arc::new(AtomicBool::new(false));
            *slot = Some(stop.clone());
            stop
        };
        self.set_sound(Sound::Waiting(String::new()));
        let me = self.clone();
        std::thread::Builder::new().name("speakers".into()).spawn(move || {
            while !stop.load(Ordering::SeqCst) {
                let settings = me.settings.lock().unwrap().clone();
                let session = match me.session(&settings) {
                    Ok(session) => session,
                    Err(e) => {
                        if !stop.load(Ordering::SeqCst) {
                            me.set_sound(Sound::Waiting(e));
                        }
                        wait(&stop, 5);
                        continue;
                    }
                };
                let playing = me.clone();
                let result = speakers::run(session.clone(), stop.clone(), || playing.set_sound(Sound::Playing));
                if !me.screen_on.load(Ordering::SeqCst) && !me.webcam_on() && stop.load(Ordering::SeqCst) {
                    session.close();
                }
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                match result {
                    Ok(()) => wait(&stop, 1),
                    Err(Problem::Refused(reason)) => {
                        me.set_sound(Sound::Refused(reason));
                        wait(&stop, 10);
                    }
                    Err(Problem::Other(e)) => {
                        me.set_sound(Sound::Waiting(e));
                        wait(&stop, 3);
                    }
                }
            }
        }).ok();
    }

    fn run(self: &Arc<Self>, settings: &Settings, stop: Arc<AtomicBool>) -> Result<(), String> {
        let monitors = capture::monitors()?;
        let monitor = settings.monitor.as_ref().and_then(|name| monitors.iter().position(|m| &m.name == name));
        let session = self.session(settings);
        if stop.load(Ordering::SeqCst) {
            return Ok(());
        }
        let session = session?;
        let path = session.path().unwrap_or_default();
        let options = display::Options { monitor, fps: settings.fps, kbps: settings.kbps(), size: None, touch: settings.touch };
        let me = self.clone();
        let reporter: display::Reporter = Arc::new(move |report| {
            match report {
                Report::Started { monitor, monitor_size, size, tablet: _ } => {
                    me.set(Status::Streaming(format!("{} {}×{} → {}×{} · {}", monitor.trim_start_matches(r"\\.\"),
                                                     monitor_size.0, monitor_size.1, size.0, size.1, path)));
                }
                Report::Encoder(name) => *me.detail.lock().unwrap() = format!("{}: {name}", tr("Encoder")),
                Report::Rate { kbps, lost } => {
                    let encoder = me.detail.lock().unwrap().split(" · ").next().unwrap_or("").to_owned();
                    *me.detail.lock().unwrap() = format!("{encoder} · {} Mbit/s{}", kbps / 1000,
                                                         if lost > 0 { format!(" · {lost} lost") } else { String::new() });
                    me.repaint();
                }
            }
        });
        self.screen_on.store(true, Ordering::SeqCst);
        let result = display::run(session.clone(), options, stop, reporter);
        self.screen_on.store(false, Ordering::SeqCst);
        // The session stays while the speakers or the webcam use it.
        if !self.sound_on() && !self.webcam_on() {
            session.close();
        }
        result
    }
}

enum PairState {
    Working,
    Code { name: String, code: String },
    Done(String),
    Failed(String),
}

/// Pairing: the tablets holding pairing open, found on the network, or an
/// address; then the code both screens show.
struct Pairing {
    found: Arc<Mutex<Vec<(String, SocketAddr)>>>,
    looking: Arc<AtomicBool>,
    address: String,
    state: Option<Arc<Mutex<PairState>>>,
    answer: Arc<Mutex<Option<mpsc::Sender<bool>>>>,
}

impl Pairing {
    fn new(ctx: &egui::Context) -> Pairing {
        let found = Arc::new(Mutex::new(Vec::new()));
        let looking = Arc::new(AtomicBool::new(true));
        let (f, l, c) = (found.clone(), looking.clone(), ctx.clone());
        std::thread::Builder::new().name("pairing-scan".into()).spawn(move || {
            while l.load(Ordering::SeqCst) {
                let heard = plusone_link::mdns::browse("_plusone._tcp.local", Duration::from_secs(2), |_| false)
                    .unwrap_or_default();
                let mut tablets: Vec<(String, SocketAddr)> = heard.iter()
                    .filter(|t| t.txt.get("pair").is_some_and(|p| p == "1"))
                    .map(|t| (t.txt.get("name").cloned().unwrap_or_else(|| t.instance.split('.').next().unwrap_or("").to_owned()),
                              t.address))
                    .collect();
                tablets.sort();
                tablets.dedup();
                *f.lock().unwrap() = tablets;
                c.request_repaint();
                std::thread::sleep(Duration::from_millis(500));
            }
        }).ok();
        Pairing { found, looking, address: String::new(), state: None, answer: Arc::new(Mutex::new(None)) }
    }

    fn pair(&mut self, address: SocketAddr, ctx: &egui::Context) {
        let state = Arc::new(Mutex::new(PairState::Working));
        self.state = Some(state.clone());
        let (answer, c) = (self.answer.clone(), ctx.clone());
        std::thread::Builder::new().name("pairing".into()).spawn(move || {
            let asked = state.clone();
            let ask_ctx = c.clone();
            let result = pairing::pair(address, move |name, code| {
                let (tx, rx) = mpsc::channel();
                *answer.lock().unwrap() = Some(tx);
                *asked.lock().unwrap() = PairState::Code { name: name.to_owned(), code: code.to_owned() };
                ask_ctx.request_repaint();
                rx.recv_timeout(Duration::from_secs(120)).unwrap_or(false)
            });
            *state.lock().unwrap() = match result {
                Ok((_, name)) => PairState::Done(name),
                Err(e) => PairState::Failed(e),
            };
            c.request_repaint();
        }).ok();
    }
}

impl Drop for Pairing {
    fn drop(&mut self) {
        self.looking.store(false, Ordering::SeqCst);
        if let Some(tx) = self.answer.lock().unwrap().take() {
            let _ = tx.send(false);
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Page {
    Screen,
    Devices,
    Tablets,
    General,
}

struct App {
    controller: Arc<Controller>,
    page: Page,
    pairing: Option<Pairing>,
    monitors: Vec<capture::Monitor>,
    monitors_at: Instant,
    login: bool,
    quitting: Arc<AtomicBool>,
    tray_toggle: Option<tray_icon::menu::MenuItem>,
    tray_sound: Option<tray_icon::menu::CheckMenuItem>,
    _tray: Option<tray_icon::TrayIcon>,
    shown_status: Option<bool>,
}

/// The app's icon: a tablet, its screen blue, a plus on it.
fn icon(size: u32) -> Vec<u8> {
    let mut rgba = vec![0u8; (size * size * 4) as usize];
    let s = size as f32;
    for y in 0..size {
        for x in 0..size {
            let (fx, fy) = ((x as f32 + 0.5) / s, (y as f32 + 0.5) / s);
            let rounded = |l: f32, t: f32, r: f32, b: f32, radius: f32| {
                let cx = fx.clamp(l + radius, r - radius);
                let cy = fy.clamp(t + radius, b - radius);
                ((fx - cx).powi(2) + (fy - cy).powi(2)).sqrt() <= radius && fx >= l && fx <= r && fy >= t && fy <= b
            };
            let mut color = None;
            if rounded(0.06, 0.16, 0.94, 0.84, 0.12) {
                color = Some([0x24, 0x29, 0x33, 255]);
            }
            if rounded(0.13, 0.23, 0.87, 0.77, 0.06) {
                color = Some([0x35, 0x84, 0xe4, 255]);
            }
            let plus = ((fx - 0.5).abs() < 0.06 && (fy - 0.5).abs() < 0.2) || ((fy - 0.5).abs() < 0.06 && (fx - 0.5).abs() < 0.2);
            if plus {
                color = Some([255, 255, 255, 255]);
            }
            if let Some(c) = color {
                let at = ((y * size + x) * 4) as usize;
                rgba[at..at + 4].copy_from_slice(&c);
            }
        }
    }
    rgba
}

/// The window shown again (from the tray: the window may be hidden, and
/// then it is not painted until it is shown).
fn show_window(hwnd: isize) {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{SetForegroundWindow, ShowWindow, SW_RESTORE, SW_SHOW};
    let hwnd = HWND(hwnd as *mut _);
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = ShowWindow(hwnd, SW_RESTORE);
        let _ = SetForegroundWindow(hwnd);
    }
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>, controller: Arc<Controller>) -> App {
        *controller.ctx.lock().unwrap() = Some(cc.egui_ctx.clone());
        let mut style = (*cc.egui_ctx.style()).clone();
        style.spacing.item_spacing = egui::vec2(10.0, 10.0);
        style.spacing.button_padding = egui::vec2(12.0, 6.0);
        cc.egui_ctx.set_style(style);
        let hwnd = {
            use raw_window_handle::{HasWindowHandle, RawWindowHandle};
            cc.window_handle().ok().and_then(|h| match h.as_raw() {
                RawWindowHandle::Win32(w) => Some(w.hwnd.get()),
                _ => None,
            })
        };
        let quitting = Arc::new(AtomicBool::new(false));
        let (tray, tray_toggle, tray_sound) = Self::tray(controller.clone(), hwnd, quitting.clone(), &cc.egui_ctx);
        if controller.settings.lock().unwrap().speakers {
            controller.start_sound();
        }
        if controller.settings.lock().unwrap().camera && webcam::installed().is_some() {
            controller.start_webcam();
        }
        App {
            controller, page: Page::Screen, pairing: None, monitors: capture::monitors().unwrap_or_default(),
            monitors_at: Instant::now(), login: settings::starts_at_login(), quitting, tray_toggle, tray_sound, _tray: tray,
            shown_status: None,
        }
    }

    fn tray(controller: Arc<Controller>, hwnd: Option<isize>, quitting: Arc<AtomicBool>, ctx: &egui::Context)
            -> (Option<tray_icon::TrayIcon>, Option<tray_icon::menu::MenuItem>, Option<tray_icon::menu::CheckMenuItem>) {
        use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
        use tray_icon::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
        let toggle = MenuItem::new(tr("Use as second screen"), true, None);
        let sound = CheckMenuItem::new(tr("Tablet speakers"), true, controller.settings.lock().unwrap().speakers, None);
        let open = MenuItem::new(tr("Open Plus One"), true, None);
        let exit = MenuItem::new(tr("Exit"), true, None);
        let menu = Menu::new();
        if menu.append_items(&[&toggle, &sound, &PredefinedMenuItem::separator(), &open, &exit]).is_err() {
            return (None, None, None);
        }
        let Ok(image) = tray_icon::Icon::from_rgba(icon(32), 32, 32) else { return (None, None, None) };
        let tray = TrayIconBuilder::new().with_menu(Box::new(menu)).with_tooltip("Plus One").with_icon(image).build().ok();
        let (toggle_id, sound_id, open_id, exit_id) = (toggle.id().clone(), sound.id().clone(), open.id().clone(), exit.id().clone());
        let c = ctx.clone();
        MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
            if event.id == toggle_id {
                controller.toggle();
            } else if event.id == sound_id {
                set_speakers(&controller, !controller.sound_on()); // (the menu ticks itself)
                c.request_repaint();
            } else if event.id == open_id {
                if let Some(h) = hwnd {
                    show_window(h);
                }
                c.request_repaint();
            } else if event.id == exit_id {
                quitting.store(true, Ordering::SeqCst);
                controller.stop();
                controller.stop_sound();
                controller.stop_webcam();
                // The second screen's threads let go of the pen and fingers.
                let started = Instant::now();
                while controller.busy() && started.elapsed() < Duration::from_secs(2) {
                    std::thread::sleep(Duration::from_millis(50));
                }
                std::process::exit(0);
            }
        }));
        let c = ctx.clone();
        TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
            if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = event {
                if let Some(h) = hwnd {
                    show_window(h);
                }
                c.request_repaint();
            }
        }));
        (tray, Some(toggle), Some(sound))
    }

    fn settings(&self) -> Settings {
        self.controller.settings.lock().unwrap().clone()
    }

    fn save(&self, settings: Settings) {
        settings.save();
        *self.controller.settings.lock().unwrap() = settings;
    }

    fn sidebar(&mut self, ui: &mut egui::Ui) {
        let paired = config::paired();
        let settings = self.settings();
        let name = link::tablet(settings.tablet.as_deref()).map(|(_, n)| n).unwrap_or_else(|_| tr("No tablet").to_owned());
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            let (rect, _) = ui.allocate_exact_size(egui::vec2(36.0, 36.0), egui::Sense::hover());
            let texture = ui.ctx().load_texture("icon", egui::ColorImage::from_rgba_unmultiplied([64, 64], &icon(64)),
                                                egui::TextureOptions::LINEAR);
            ui.painter().image(texture.id(), rect, egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                               Color32::WHITE);
            ui.vertical(|ui| {
                ui.label(RichText::new(name).strong().size(15.0));
                let (text, color) = match self.controller.status() {
                    Status::Idle => (if paired.is_empty() { tr("Pair a tablet") } else { tr("Ready") }.to_owned(), Color32::GRAY),
                    Status::Connecting => (tr("Connecting…").to_owned(), Color32::GRAY),
                    Status::Streaming(_) => (tr("Second screen").to_owned(), Color32::from_rgb(0x26, 0xa2, 0x69)),
                    Status::Failed(_) => (tr("Problem").to_owned(), Color32::from_rgb(0xe0, 0x1b, 0x24)),
                };
                ui.label(RichText::new(text).small().color(color));
            });
        });
        ui.separator();
        for (page, title) in [(Page::Screen, tr("Second screen")), (Page::Devices, tr("For the PC")), (Page::Tablets, tr("Tablets")),
                              (Page::General, tr("General"))] {
            let on = match page {
                Page::Screen => self.controller.busy(),
                Page::Devices => self.controller.sound() == Sound::Playing || self.controller.webcam() == Some(Webcam::Live),
                _ => false,
            };
            let mark = if on { "  •" } else { "" };
            if ui.add_sized([ui.available_width(), 30.0], egui::Button::selectable(self.page == page, format!("{title}{mark}"))).clicked() {
                self.page = page;
            }
        }
    }

    fn empty(&mut self, ui: &mut egui::Ui) {
        ui.vertical_centered(|ui| {
            ui.add_space(80.0);
            ui.label(RichText::new(tr("No tablet")).size(24.0).strong());
            ui.label(tr("Install Plus One on the tablet too, then pair it to use it as a second screen, a webcam and more."));
            ui.add_space(12.0);
            if ui.add(egui::Button::new(RichText::new(tr("Pair a tablet")).color(Color32::WHITE)).fill(ACCENT).min_size(egui::vec2(220.0, 36.0))).clicked() {
                self.pairing = Some(Pairing::new(ui.ctx()));
            }
            ui.hyperlink_to(tr("Get the tablet app"), format!("{WEBSITE}/releases/latest"));
        });
    }

    fn screen_page(&mut self, ui: &mut egui::Ui) {
        let status = self.controller.status();
        ui.vertical_centered(|ui| {
            ui.add_space(16.0);
            let (label, fill) = match status {
                Status::Idle | Status::Failed(_) => (tr("Use as second screen"), ACCENT),
                Status::Connecting => (tr("Cancel"), Color32::from_gray(90)),
                Status::Streaming(_) => (tr("Disconnect"), Color32::from_rgb(0xc0, 0x1c, 0x28)),
            };
            if ui.add(egui::Button::new(RichText::new(label).size(16.0).color(Color32::WHITE)).fill(fill)
                .min_size(egui::vec2(280.0, 44.0)).corner_radius(22.0)).clicked() {
                self.controller.toggle();
            }
            match &status {
                Status::Connecting => {
                    ui.horizontal(|ui| {
                        ui.add_space(ui.available_width() / 2.0 - 60.0);
                        ui.spinner();
                        ui.label(tr("Connecting…"));
                    });
                }
                Status::Streaming(text) => {
                    ui.label(text);
                    ui.label(RichText::new(self.controller.detail.lock().unwrap().clone()).small().weak());
                }
                Status::Failed(e) => {
                    ui.label(RichText::new(e).color(Color32::from_rgb(0xe0, 0x1b, 0x24)));
                }
                Status::Idle => {}
            }
        });
        ui.add_space(8.0);
        if self.monitors_at.elapsed() > Duration::from_secs(3) {
            self.monitors = capture::monitors().unwrap_or_default();
            self.monitors_at = Instant::now();
        }
        let mut s = self.settings();
        let before = s.clone();
        let busy = self.controller.busy();
        group(ui, tr("Picture"), |ui| {
            ui.add_enabled_ui(!busy, |ui| {
                egui::Grid::new("picture").num_columns(2).spacing([24.0, 12.0]).show(ui, |ui| {
                    ui.label(tr("Screen shown"));
                    let label = |m: &capture::Monitor| format!("{} · {}×{}{}", m.name.trim_start_matches(r"\\.\"), m.width(), m.height(),
                                                             if m.primary { format!(" · {}", tr("primary")) } else { String::new() });
                    let selected = s.monitor.as_ref().and_then(|n| self.monitors.iter().find(|m| &m.name == n)).map(label)
                        .unwrap_or_else(|| tr("Automatic").to_owned());
                    egui::ComboBox::from_id_salt("monitor").selected_text(selected).width(260.0).show_ui(ui, |ui| {
                        ui.selectable_value(&mut s.monitor, None, tr("Automatic"));
                        for m in &self.monitors {
                            ui.selectable_value(&mut s.monitor, Some(m.name.clone()), label(m));
                        }
                    });
                    ui.end_row();
                    ui.label(tr("Quality")).on_hover_text(tr("Sharper text takes more of the Wi-Fi"));
                    egui::ComboBox::from_id_salt("quality").selected_text(tr(QUALITIES[s.quality].0)).width(260.0).show_ui(ui, |ui| {
                        for (i, (name, _)) in QUALITIES.iter().enumerate() {
                            ui.selectable_value(&mut s.quality, i, tr(name));
                        }
                    });
                    ui.end_row();
                    ui.label(tr("Frames a second"));
                    ui.horizontal(|ui| {
                        ui.selectable_value(&mut s.fps, 60, "60");
                        ui.selectable_value(&mut s.fps, 30, "30");
                    });
                    ui.end_row();
                });
            });
            if self.monitors.iter().all(|m| m.primary) {
                ui.label(RichText::new(tr("An extended display needs a virtual monitor: install a virtual display driver (see the README). Until then the main screen is shown.")).small().weak());
            }
        });
        group(ui, tr("Touch and pen"), |ui| {
            ui.add_enabled_ui(!busy, |ui| {
                ui.checkbox(&mut s.touch, tr("Touch and S Pen"));
            });
            ui.label(RichText::new(tr("Fingers and the pen drive the desktop; the pen with pressure and tilt")).small().weak());
        });
        if s != before {
            self.save(s);
        }
    }

    fn devices_page(&mut self, ui: &mut egui::Ui) {
        let mut s = self.settings();
        group(ui, tr("Speakers"), |ui| {
            if ui.checkbox(&mut s.speakers, tr("The PC's sound on the tablet")).changed() {
                set_speakers(&self.controller, s.speakers);
            }
            let green = Color32::from_rgb(0x26, 0xa2, 0x69);
            match self.controller.sound() {
                Sound::Off => {}
                Sound::Playing => {
                    ui.label(RichText::new(tr("The PC's sound goes to the tablet")).color(green));
                }
                Sound::Waiting(why) => {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(tr("Waiting for the tablet…"));
                    });
                    if !why.is_empty() {
                        ui.label(RichText::new(why).small().weak());
                    }
                }
                Sound::Refused(reason) if reason == "off" => {
                    ui.label(RichText::new(tr("The speakers are off on the tablet: turn them on in Plus One there, under For the PC."))
                        .color(Color32::from_rgb(0xe0, 0x1b, 0x24)));
                }
                Sound::Refused(reason) => {
                    ui.label(RichText::new(tr("The tablet said no ({reason})").replace("{reason}", &reason))
                        .color(Color32::from_rgb(0xe0, 0x1b, 0x24)));
                }
            }
            ui.label(RichText::new(tr("The PC still plays on its own speakers too: mute it to hear the sound on the tablet alone. The PC's volume sets the tablet's.")).small().weak());
        });
        let red = Color32::from_rgb(0xe0, 0x1b, 0x24);
        let green = Color32::from_rgb(0x26, 0xa2, 0x69);
        group(ui, tr("Camera"), |ui| {
            if webcam::installed().is_none() {
                ui.label(tr("The tablet's camera as this PC's webcam, in every program. It is installed once; Windows asks for permission."));
                if self.controller.installing.load(Ordering::SeqCst) {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(tr("Installing…"));
                    });
                } else if ui.button(tr("Install the webcam")).clicked() {
                    let me = self.controller.clone();
                    me.installing.store(true, Ordering::SeqCst);
                    std::thread::spawn(move || {
                        let result = webcam::install();
                        me.installing.store(false, Ordering::SeqCst);
                        match result {
                            Ok(()) => {
                                set_camera(&me, true);
                            }
                            Err(e) => *me.webcam_problem.lock().unwrap() = e,
                        }
                        me.repaint();
                    });
                }
                let problem = self.controller.webcam_problem.lock().unwrap().clone();
                if !problem.is_empty() {
                    ui.label(RichText::new(problem).color(red));
                }
                return;
            }
            if ui.checkbox(&mut s.camera, tr("The tablet's camera as a webcam")).changed() {
                set_camera(&self.controller, s.camera);
            }
            ui.horizontal(|ui| {
                ui.label(tr("Camera"));
                let before = s.camera_facing.clone();
                egui::ComboBox::from_id_salt("facing").selected_text(if s.camera_facing == "back" { tr("Back") } else { tr("Front") })
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut s.camera_facing, "front".to_owned(), tr("Front"));
                        ui.selectable_value(&mut s.camera_facing, "back".to_owned(), tr("Back"));
                    });
                if s.camera_facing != before {
                    let mut settings = self.controller.settings.lock().unwrap();
                    settings.camera_facing = s.camera_facing.clone();
                    settings.save();
                }
            });
            match self.controller.webcam() {
                None => {
                    let problem = self.controller.webcam_problem.lock().unwrap().clone();
                    if !problem.is_empty() {
                        ui.label(RichText::new(problem).color(red));
                    }
                }
                Some(Webcam::Idle) => {
                    ui.label(tr("Ready: it turns on when a program uses it"));
                }
                Some(Webcam::Connecting(why)) => {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(tr("A program uses it: reaching the tablet…"));
                    });
                    if !why.is_empty() {
                        ui.label(RichText::new(why).small().weak());
                    }
                }
                Some(Webcam::Live) => {
                    ui.label(RichText::new(tr("The tablet's camera goes to the program")).color(green));
                }
                Some(Webcam::Refused(reason)) if reason == "off" => {
                    ui.label(RichText::new(tr("The camera is off on the tablet: turn it on in Plus One there, under For the PC.")).color(red));
                }
                Some(Webcam::Refused(reason)) => {
                    ui.label(RichText::new(tr("The tablet said no ({reason})").replace("{reason}", &reason)).color(red));
                }
            }
            ui.label(RichText::new(tr("In Teams, Zoom or the browser, choose the webcam “Plus One (tablet)”.")).small().weak());
        });
        group(ui, tr("Microphone"), |ui| {
            ui.label(RichText::new(tr("Coming soon on Windows.")).small().weak());
        });
    }

    fn tablets_page(&mut self, ui: &mut egui::Ui) {
        let mut s = self.settings();
        let before = s.clone();
        let paired = config::paired();
        let in_use = link::tablet(s.tablet.as_deref()).ok().map(|(fp, _)| fp);
        group(ui, tr("Tablets"), |ui| {
            ui.label(RichText::new(tr("The one in use gets the desktop.")).small().weak());
            for (fp, entry) in &paired {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(config::paired_name(entry)).strong());
                    ui.label(RichText::new(&fp[..16]).small().weak().monospace());
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button(tr("Forget")).clicked() {
                            let _ = config::forget(fp);
                            if s.tablet.as_deref() == Some(fp) {
                                s.tablet = None;
                            }
                        }
                        if in_use.as_deref() == Some(fp) {
                            ui.label(RichText::new(tr("In use")).color(Color32::from_rgb(0x26, 0xa2, 0x69)));
                        } else if ui.button(tr("Use")).clicked() {
                            s.tablet = Some(fp.clone());
                        }
                    });
                });
            }
            if ui.button(tr("Pair another tablet…")).clicked() {
                self.pairing = Some(Pairing::new(ui.ctx()));
            }
        });
        group(ui, tr("Tablet address (optional)"), |ui| {
            ui.add(egui::TextEdit::singleline(&mut s.address).hint_text("192.168.1.20").desired_width(220.0));
            ui.label(RichText::new(tr("Only where the network hides the tablet: its IP, as the tablet shows it.")).small().weak());
        });
        if s != before {
            self.save(s);
        }
    }

    fn general_page(&mut self, ui: &mut egui::Ui) {
        group(ui, tr("General"), |ui| {
            let mut login = self.login;
            if ui.checkbox(&mut login, tr("Ready in the background")).changed() && settings::set_starts_at_login(login).is_ok() {
                self.login = login;
            }
            ui.label(RichText::new(tr("Starts at sign-in, in the notification area")).small().weak());
            ui.label(RichText::new(tr("Closing the window keeps Plus One in the notification area; Exit there ends it.")).small().weak());
        });
        group(ui, tr("About Plus One"), |ui| {
            ui.label(format!("Plus One {} · {}", env!("CARGO_PKG_VERSION"), tr("The tablet's screen, pen and touch for this PC.")));
            ui.hyperlink(WEBSITE);
        });
    }

    fn pairing_window(&mut self, ctx: &egui::Context) {
        let Some(pairing) = self.pairing.as_mut() else { return };
        let mut open = true;
        let mut close = false;
        let mut pair_with = None;
        egui::Window::new(tr("Pairing")).collapsible(false).resizable(false).open(&mut open)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0]).default_width(380.0).show(ctx, |ui| {
            match pairing.state.as_ref().map(|s| s.lock().unwrap().clone_view()) {
                None => {
                    ui.label(tr("On the tablet, open Plus One and tap “Pair a new PC”."));
                    ui.add_space(6.0);
                    ui.label(RichText::new(tr("Tablets nearby")).strong());
                    let found = pairing.found.lock().unwrap().clone();
                    if found.is_empty() {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(tr("Looking on the network…"));
                        });
                    }
                    for (name, address) in found {
                        if ui.add_sized([ui.available_width(), 32.0], egui::Button::new(format!("{name}   ·   {}", address.ip()))).clicked() {
                            pair_with = Some(address);
                        }
                    }
                    ui.add_space(6.0);
                    ui.label(RichText::new(tr("Or its address")).strong());
                    ui.horizontal(|ui| {
                        ui.add(egui::TextEdit::singleline(&mut pairing.address).hint_text("192.168.1.20").desired_width(200.0));
                        if ui.button(tr("Pair")).clicked() {
                            let text = pairing.address.trim();
                            pair_with = text.parse::<SocketAddr>().ok()
                                .or_else(|| text.parse::<std::net::IpAddr>().ok().map(|ip| SocketAddr::new(ip, pairing::APP_PORT)));
                        }
                    });
                }
                Some(View::Working) => {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(tr("Connecting…"));
                    });
                }
                Some(View::Code(name, code)) => {
                    ui.label(RichText::new(name).strong());
                    ui.label(tr("Does the tablet show this code?"));
                    ui.vertical_centered(|ui| {
                        ui.label(RichText::new(format!("{} {}", &code[..3], &code[3..])).size(40.0).monospace().strong());
                    });
                    ui.horizontal(|ui| {
                        let answer = |yes: bool| {
                            if let Some(tx) = pairing.answer.lock().unwrap().take() {
                                let _ = tx.send(yes);
                            }
                        };
                        if ui.add(egui::Button::new(RichText::new(tr("It matches")).color(Color32::WHITE)).fill(ACCENT)).clicked() {
                            answer(true);
                            *pairing.state.as_ref().unwrap().lock().unwrap() = PairState::Working;
                        }
                        if ui.button(tr("It does not")).clicked() {
                            answer(false);
                            *pairing.state.as_ref().unwrap().lock().unwrap() = PairState::Working;
                        }
                    });
                }
                Some(View::Done(name)) => {
                    ui.label(RichText::new(tr("Paired with {name}").replace("{name}", &name)).strong());
                    if ui.button(tr("Close")).clicked() {
                        close = true;
                    }
                }
                Some(View::Failed(e)) => {
                    ui.label(RichText::new(e).color(Color32::from_rgb(0xe0, 0x1b, 0x24)));
                    if ui.button(tr("Pair")).clicked() {
                        pairing.state = None;
                    }
                }
            }
        });
        if let Some(address) = pair_with {
            pairing.pair(address, ctx);
        }
        if !open || close {
            self.pairing = None;
        }
    }
}

enum View {
    Working,
    Code(String, String),
    Done(String),
    Failed(String),
}

impl PairState {
    fn clone_view(&self) -> View {
        match self {
            PairState::Working => View::Working,
            PairState::Code { name, code } => View::Code(name.clone(), code.clone()),
            PairState::Done(n) => View::Done(n.clone()),
            PairState::Failed(e) => View::Failed(e.clone()),
        }
    }
}

/// The webcam on or off, remembered.
fn set_camera(controller: &Arc<Controller>, on: bool) {
    {
        let mut settings = controller.settings.lock().unwrap();
        settings.camera = on;
        settings.save();
    }
    if on {
        controller.start_webcam();
    } else {
        controller.stop_webcam();
    }
}

/// The speakers on or off, remembered.
fn set_speakers(controller: &Arc<Controller>, on: bool) {
    {
        let mut settings = controller.settings.lock().unwrap();
        settings.speakers = on;
        settings.save();
    }
    if on {
        controller.start_sound();
    } else {
        controller.stop_sound();
    }
}

fn group(ui: &mut egui::Ui, title: &str, add: impl FnOnce(&mut egui::Ui)) {
    ui.add_space(6.0);
    ui.label(RichText::new(title).strong().size(14.0));
    egui::Frame::group(ui.style()).corner_radius(8.0).inner_margin(12.0).show(ui, |ui| {
        ui.set_width(ui.available_width());
        add(ui);
    });
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Closed: hidden, Plus One stays in the notification area (Exit there ends it).
        if ctx.input(|i| i.viewport().close_requested()) && !self.quitting.load(Ordering::SeqCst) && self._tray.is_some() {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        }
        let busy = self.controller.busy();
        if self.shown_status != Some(busy) {
            if let Some(item) = &self.tray_toggle {
                item.set_text(if busy { tr("Disconnect") } else { tr("Use as second screen") });
            }
            self.shown_status = Some(busy);
        }
        if let Some(item) = &self.tray_sound {
            let on = self.controller.sound_on();
            if item.is_checked() != on {
                item.set_checked(on);
            }
        }
        egui::SidePanel::left("sidebar").exact_width(220.0).resizable(false).show(ctx, |ui| self.sidebar(ui));
        egui::CentralPanel::default().show(ctx, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                ui.set_max_width(560.0);
                if config::paired().is_empty() && self.page != Page::General {
                    self.empty(ui);
                } else {
                    match self.page {
                        Page::Screen => self.screen_page(ui),
                        Page::Devices => self.devices_page(ui),
                        Page::Tablets => self.tablets_page(ui),
                        Page::General => self.general_page(ui),
                    }
                }
            });
        });
        self.pairing_window(ctx);
        // The connection's state and the tablets nearby move by themselves.
        ctx.request_repaint_after(Duration::from_millis(if busy || self.pairing.is_some() { 500 } else { 2000 }));
    }
}

fn main() -> eframe::Result {
    unsafe {
        let _ = windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
            windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let background = std::env::args().any(|a| a == "--background");
    let controller = Arc::new(Controller {
        status: Mutex::new(Status::Idle), detail: Mutex::new(String::new()), stop: Mutex::new(None),
        settings: Mutex::new(Settings::load()), ctx: Mutex::new(None), node: Mutex::new(None), connecting: Mutex::new(()),
        screen_on: AtomicBool::new(false), sound: Mutex::new(Sound::Off), sound_stop: Mutex::new(None),
        webcam: Mutex::new(None), webcam_problem: Mutex::new(String::new()), webcam_stop: Mutex::new(None),
        installing: AtomicBool::new(false),
    });
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Plus One")
            .with_inner_size([820.0, 560.0])
            .with_min_inner_size([640.0, 420.0])
            .with_icon(egui::IconData { rgba: icon(64), width: 64, height: 64 })
            .with_visible(!background),
        ..Default::default()
    };
    eframe::run_native("Plus One", options, Box::new(move |cc| Ok(Box::new(App::new(cc, controller)))))
}
