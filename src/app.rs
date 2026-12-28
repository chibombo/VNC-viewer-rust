//! The window: a connect screen, then the Mac's screen.

use crate::input::{Action, Router, Target};
use eframe::egui::{self, Color32, ColorImage, RichText, TextureHandle, TextureOptions};
use mac_viewer::apple::{self, Layout, ServerInfo};
use mac_viewer::color::P3ToSrgb;
use mac_viewer::config::{clean_host, Config};
use mac_viewer::decode::Rect as FbRect;
use mac_viewer::keys;
use mac_viewer::rfb::{Input, Stats};
use mac_viewer::session::{Event, Params, Session, SshParams};
use mac_viewer::ssh::HostKeyQuestion;
use std::hash::{BuildHasher, RandomState};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use zeroize::{Zeroize, Zeroizing};

pub struct App {
    config: Config,
    password: String,
    vnc_password: String,
    error: Option<String>,
    state: State,
    router: Arc<Mutex<Router>>,
    clipboard: Option<arboard::Clipboard>,
    rt: tokio::runtime::Runtime,
    fullscreen: bool,
    hint_until: Option<Instant>,
    /// Recognises a password left on the clipboard, without keeping the password itself.
    secret_clip: Option<u64>,
    hasher: RandomState,
}

enum State {
    Form,
    Connecting { session: Session, status: &'static str, question: Option<HostKeyQuestion>, host_id: String },
    Viewing(Box<View>),
}

struct View {
    session: Session,
    name: String,
    /// Present in fast mode.
    apple: Option<ServerInfo>,
    layout: Option<Layout>,
    texture: Option<TextureHandle>,
    colors: P3ToSrgb,
    colors_on: bool,
    cursor: Option<Pointer>,
    cursor_version: u64,
    /// The scale we last asked for, and when, so a drag of the window edge doesn't flood the Mac.
    asked_scale: Option<(f64, Instant)>,
    wanted_scale: Option<(f64, Instant)>,
    meter: Meter,
}

struct Pointer {
    shape: mac_viewer::rfb::Cursor,
    /// The shape at the current size, ready for Windows to draw.
    image: Option<(f32, egui::CustomCursorImage)>,
}

/// Turns running totals into rates.
struct Meter {
    since: Instant,
    last: Stats,
    text: String,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>, router: Arc<Mutex<Router>>) -> Self {
        cc.egui_ctx.options_mut(|o| o.zoom_with_keyboard = false);
        cc.egui_ctx.all_styles_mut(|s| {
            s.visuals.override_text_color =
                Some(if s.visuals.dark_mode { Color32::from_gray(225) } else { Color32::from_gray(25) });
            s.spacing.item_spacing = egui::vec2(8.0, 8.0);
            s.spacing.button_padding = egui::vec2(12.0, 6.0);
            for (style, font) in s.text_styles.iter_mut() {
                font.size = match style {
                    egui::TextStyle::Heading => 26.0,
                    egui::TextStyle::Small => 12.0,
                    _ => 15.0,
                };
            }
        });
        let config = Config::load();
        {
            let mut r = router.lock().unwrap();
            r.ctx = Some(cc.egui_ctx.clone());
            r.keys.ctrl_is_command = config.ctrl_is_command;
            r.scroll_speed = config.scroll_speed;
        }
        Self {
            config,
            password: String::new(),
            vnc_password: String::new(),
            error: None,
            state: State::Form,
            router,
            clipboard: arboard::Clipboard::new().ok(),
            rt: tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("could not start background threads"),
            fullscreen: false,
            hint_until: None,
            secret_clip: None,
            hasher: RandomState::new(),
        }
    }

    fn save(&mut self) {
        if let Err(e) = self.config.save() {
            self.error = Some(format!("Your settings couldn't be saved ({e})."));
        }
    }

    fn host_id(&self) -> String {
        format!("{}:{}", self.config.host.to_lowercase(), self.config.ssh_port)
    }

    fn connect(&mut self, ctx: &egui::Context) {
        self.error = None;
        self.config.host = clean_host(&self.config.host);
        self.config.username = self.config.username.trim().to_string();
        let missing = if self.config.host.is_empty() {
            Some("Enter your Mac's address.")
        } else if self.config.use_ssh && self.config.username.is_empty() {
            Some("Enter your Mac username.")
        } else {
            None
        };
        if let Some(m) = missing {
            self.error = Some(m.into());
            return;
        }
        self.save();
        let host_id = self.host_id();
        let params = Params {
            host: self.config.host.clone(),
            username: self.config.username.clone(),
            password: Zeroizing::new(self.password.clone()),
            vnc_password: Some(self.vnc_password.clone())
                .filter(|p| !p.is_empty())
                .map(Zeroizing::new),
            vnc_port: self.config.vnc_port,
            fast_mode: self.config.fast_mode,
            ssh: self.config.use_ssh.then(|| SshParams {
                port: self.config.ssh_port,
                known: self.config.known_hosts.get(&host_id).cloned(),
            }),
        };
        let wake = ctx.clone();
        let session = Session::start(&self.rt, params, Arc::new(move || wake.request_repaint()));
        self.state =
            State::Connecting { session, status: "Reaching your Mac…", question: None, host_id };
    }

    fn end(&mut self, ctx: &egui::Context, error: Option<String>) {
        self.state = State::Form;
        self.error = error;
        {
            let mut r = self.router.lock().unwrap();
            r.set_capture(false);
            r.link = None;
            r.target = None;
        }
        ctx.set_cursor_image(None);
        self.set_fullscreen(ctx, false);
        ctx.send_viewport_cmd(egui::ViewportCommand::Title("Mac Viewer".into()));
    }

    fn set_fullscreen(&mut self, ctx: &egui::Context, on: bool) {
        if self.fullscreen != on {
            self.fullscreen = on;
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(on));
            self.hint_until = on.then(|| Instant::now() + Duration::from_secs(4));
        }
    }

    fn poll_events(&mut self, ctx: &egui::Context) {
        loop {
            let event = match &self.state {
                State::Form => return,
                State::Connecting { session, .. } => session.events.try_recv(),
                State::Viewing(v) => v.session.events.try_recv(),
            };
            let Ok(event) = event else { return };
            match event {
                Event::Status(s) => {
                    if let State::Connecting { status, .. } = &mut self.state {
                        *status = s;
                    }
                }
                Event::HostKey(q) => {
                    if let State::Connecting { question, .. } = &mut self.state {
                        *question = Some(q);
                    }
                }
                Event::Connected { name, apple } => {
                    // Someone who pasted the password still has it on the clipboard. Leave it there.
                    self.secret_clip = self.clipboard.as_mut().and_then(|c| {
                        let text = Zeroizing::new(c.get_text().ok()?);
                        let t = text.trim_end_matches(['\r', '\n']);
                        let secret = !t.is_empty() && (t == self.password || t == self.vnc_password);
                        secret.then(|| self.hasher.hash_one(&text as &str))
                    });
                    self.password.zeroize();
                    self.vnc_password.zeroize();
                    ctx.send_viewport_cmd(egui::ViewportCommand::Title(format!("{name} – Mac Viewer")));
                    if let State::Connecting { session, .. } =
                        std::mem::replace(&mut self.state, State::Form)
                    {
                        {
                            let mut r = self.router.lock().unwrap();
                            r.actions.clear();
                            r.link = Some(session.input());
                            r.scroll_speed = self.config.scroll_speed;
                        }
                        self.state = State::Viewing(Box::new(View {
                            session,
                            name,
                            apple,
                            layout: None,
                            texture: None,
                            colors: P3ToSrgb::default(),
                            colors_on: self.config.mac_colors,
                            cursor: None,
                            cursor_version: 0,
                            asked_scale: None,
                            wanted_scale: None,
                            meter: Meter {
                                since: Instant::now(),
                                last: Stats::default(),
                                text: "Measuring…".into(),
                            },
                        }));
                        self.push_clipboard();
                    }
                }
                Event::Clipboard(text) => {
                    if self.config.share_clipboard {
                        if let Some(c) = &mut self.clipboard {
                            let _ = c.set_text(if cfg!(windows) {
                                text.replace("\r\n", "\n").replace('\n', "\r\n")
                            } else {
                                text
                            });
                        }
                    }
                }
                Event::Ended(reason) => self.end(ctx, Some(reason)),
            }
        }
    }

    fn push_clipboard(&mut self) {
        if !self.config.share_clipboard {
            return;
        }
        if let (State::Viewing(v), Some(c)) = (&self.state, &mut self.clipboard) {
            if let Ok(text) = c.get_text() {
                if self.secret_clip == Some(self.hasher.hash_one(&text as &str)) {
                    return;
                }
                v.session.push_clipboard(text.replace("\r\n", "\n"));
            }
        }
    }

    fn form(&mut self, ui: &mut egui::Ui) {
        let mut go = false;
        egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            let width = 380.0_f32.min(ui.available_width() - 32.0);
            ui.vertical_centered(|ui| {
                ui.set_max_width(width);
                ui.add_space(36.0);
                ui.vertical(|ui| {
                    ui.heading("Connect to your Mac");
                    ui.add_space(12.0);

                    if let Some(e) = self.error.clone() {
                        let mut forget = false;
                        egui::Frame::new()
                            .fill(Color32::from_rgb(74, 30, 32))
                            .corner_radius(6.0)
                            .inner_margin(12.0)
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.label(RichText::new(&e).color(Color32::from_rgb(255, 224, 224)));
                                if e.contains("identity has changed") {
                                    forget = ui.button("Forget the old identity").clicked();
                                }
                            });
                        if forget {
                            let id = self.host_id();
                            self.config.known_hosts.remove(&id);
                            self.error = None;
                            self.save();
                        }
                        ui.add_space(8.0);
                    }

                    let mut field = |ui: &mut egui::Ui, label: &str, text: &mut String, hint: &str, secret: bool| {
                        let l = ui.label(label);
                        let r = ui
                            .add(
                                egui::TextEdit::singleline(text)
                                    .hint_text(hint)
                                    .password(secret)
                                    .margin(egui::vec2(10.0, 8.0))
                                    .desired_width(f32::INFINITY),
                            )
                            .labelled_by(l.id);
                        if r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                            go = true;
                        }
                        ui.add_space(4.0);
                    };
                    field(ui, "Mac address", &mut self.config.host, "192.168.1.20 or my-mac.local", false);
                    field(ui, "Mac username", &mut self.config.username, "Run whoami on the Mac to see it", false);
                    field(ui, "Mac password", &mut self.password, "Never saved", true);

                    ui.checkbox(&mut self.config.use_ssh, "Encrypt the whole session (recommended)");
                    ui.label(
                        RichText::new(if self.config.use_ssh {
                            "Needs both Screen Sharing and Remote Login turned on, under System Settings > General > Sharing."
                        } else {
                            "Without this, other people on the network could see your screen and what you type. Use it only on a network you trust."
                        })
                        .small()
                        .color(if self.config.use_ssh {
                            ui.visuals().text_color().gamma_multiply(0.75)
                        } else {
                            ui.visuals().warn_fg_color
                        }),
                    );
                    ui.add_space(4.0);

                    ui.collapsing("Advanced", |ui| {
                        let l = ui.label("Separate Screen Sharing password, if you set one");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.vnc_password)
                                .password(true)
                                .hint_text("Usually empty")
                                .desired_width(f32::INFINITY),
                        )
                        .labelled_by(l.id);
                        ui.checkbox(&mut self.config.share_clipboard, "Share copied text between computers");
                        ui.checkbox(&mut self.config.fast_mode, "Use the Mac's fast mode (recommended)")
                            .on_hover_text("Turn this off if the picture is broken or missing.");
                        ui.add(egui::Slider::new(&mut self.config.scroll_speed, 1..=10).text("Scroll speed"));
                        ui.horizontal(|ui| {
                            ui.label("Remote Login port");
                            ui.add(egui::DragValue::new(&mut self.config.ssh_port).range(1..=65535));
                        });
                        ui.horizontal(|ui| {
                            ui.label("Screen Sharing port");
                            ui.add(egui::DragValue::new(&mut self.config.vnc_port).range(1..=65535));
                        });
                    });
                    ui.add_space(12.0);

                    let button = egui::Button::new(RichText::new("Connect").color(Color32::WHITE).strong())
                        .fill(Color32::from_rgb(20, 103, 190));
                    if ui.add_sized([ui.available_width(), 40.0], button).clicked() {
                        go = true;
                    }
                });
                ui.add_space(24.0);
            });
        });
        if go {
            self.connect(ui.ctx());
        }
    }

    fn connecting(&mut self, ui: &mut egui::Ui) {
        let State::Connecting { status, question, host_id, .. } = &mut self.state else { return };
        let mut cancel = false;
        let mut approved = None;
        ui.vertical_centered(|ui| {
            ui.set_max_width(460.0_f32.min(ui.available_width() - 32.0));
            ui.add_space(ui.available_height() * 0.18);
            let Some(q) = question else {
                ui.spinner();
                ui.label(*status);
                cancel = ui.button("Cancel").clicked();
                return;
            };
            ui.vertical(|ui| {
                ui.heading("Is this your Mac?");
                ui.label(
                    "This is the first encrypted connection to this address. To be sure nobody is \
                     in between, run this in Terminal on the Mac:",
                );
                let file = if q.algorithm.contains("ed25519") {
                    "ed25519"
                } else if q.algorithm.contains("ecdsa") {
                    "ecdsa"
                } else {
                    "rsa"
                };
                ui.add(egui::Label::new(
                    RichText::new(format!("ssh-keygen -lf /etc/ssh/ssh_host_{file}_key.pub")).monospace(),
                ));
                ui.label("The code it prints should match this one:");
                ui.add(egui::Label::new(RichText::new(&q.fingerprint).monospace().strong()));
                ui.label("I'll remember it, so you only do this once.");
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button("It matches, connect").clicked() {
                        approved = Some(true);
                    }
                    if ui.button("Cancel").clicked() {
                        approved = Some(false);
                    }
                });
            });
        });
        if let Some(yes) = approved {
            let q = question.take().unwrap();
            if yes {
                self.config.known_hosts.insert(host_id.clone(), q.fingerprint);
            }
            let _ = q.answer.send(yes);
            if yes {
                self.save();
            }
        }
        if cancel {
            self.end(ui.ctx(), None);
        }
    }

    fn toolbar(&mut self, ui: &mut egui::Ui) {
        let mut leave = false;
        let mut fullscreen = false;
        ui.allocate_ui_with_layout(
            egui::vec2(ui.available_width(), 32.0),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
            let State::Viewing(v) = &self.state else { return };
            ui.set_min_height(32.0);
            ui.label(RichText::new(&v.name).strong());
            ui.separator();
            if ui
                .checkbox(&mut self.config.ctrl_is_command, "Ctrl acts as Cmd (F12)")
                .on_hover_text("Turn this off in Terminal, so Ctrl+C stops a program. Right Ctrl is always Control.")
                .changed()
            {
                self.router.lock().unwrap().keys.ctrl_is_command = self.config.ctrl_is_command;
                let _ = self.config.save();
            }
            ui.menu_button("Send keys", |ui| {
                use keys::*;
                // Shortcuts that Windows would keep for itself.
                for (label, combo) in [
                    ("Cmd+Tab: switch app", &[CMD, TAB][..]),
                    ("Cmd+Space: Spotlight", &[CMD, SPACE]),
                    ("Cmd+Option+Esc: Force Quit", &[CMD, OPTION, ESCAPE]),
                    ("Control+Up: Mission Control", &[CONTROL, UP]),
                    ("Control+Cmd+Q: lock the Mac", &[CONTROL, CMD, 0x71]),
                ] {
                    if ui.button(label).clicked() {
                        for &k in combo {
                            v.session.send(Input::Key { keysym: k, down: true });
                        }
                        for &k in combo.iter().rev() {
                            v.session.send(Input::Key { keysym: k, down: false });
                        }
                        ui.close();
                    }
                }
            });
            ui.menu_button("View", |ui| {
                if ui
                    .checkbox(&mut self.config.mac_colors, "Match the Mac's colors")
                    .on_hover_text("Converts the Mac's wide-gamut colors, which look dull without it.")
                    .changed()
                    | ui.checkbox(&mut self.config.show_stats, "Show performance").changed()
                {
                    let _ = self.config.save();
                }
                let displays = v.layout.as_ref().filter(|l| l.displays.len() > 1);
                if let Some(l) = displays {
                    ui.separator();
                    let mut pick = None;
                    for (i, d) in l.displays.iter().enumerate() {
                        let main = if d.main { ", main" } else { "" };
                        let label = format!("Display {} ({} x {}{main})", i + 1, d.points.0, d.points.1);
                        if ui.radio(l.current == Some(d.id), label).clicked() {
                            pick = Some(Some(d.id));
                        }
                    }
                    if ui.radio(l.current.is_none(), "All displays").clicked() {
                        pick = Some(None);
                    }
                    if let Some(id) = pick {
                        v.session.send(Input::Apple(apple::show_display(id)));
                        ui.close();
                    }
                }
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                leave = ui.button("Disconnect").clicked();
                fullscreen = ui.button("Full screen (F11)").clicked();
            });
        });
        if fullscreen {
            self.set_fullscreen(ui.ctx(), true);
        }
        if leave {
            self.end(ui.ctx(), None);
        }
    }

    fn handle_actions(&mut self, ctx: &egui::Context) {
        let actions = std::mem::take(&mut self.router.lock().unwrap().actions);
        for a in actions {
            match a {
                Action::ToggleFullscreen => self.set_fullscreen(ctx, !self.fullscreen),
                Action::ToggleCtrlIsCommand => {
                    self.config.ctrl_is_command ^= true;
                    self.router.lock().unwrap().keys.ctrl_is_command = self.config.ctrl_is_command;
                    self.hint_until = Some(Instant::now() + Duration::from_secs(2));
                    let _ = self.config.save();
                }
                Action::FocusGained => self.push_clipboard(),
                other => {
                    let State::Viewing(v) = &mut self.state else { continue };
                    match other {
                        Action::Copied if self.config.share_clipboard => {
                            v.session.pull_clipboard(Duration::from_millis(300))
                        }
                        Action::FocusLost if self.config.share_clipboard => {
                            v.session.pull_clipboard(Duration::ZERO)
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    fn hint(&mut self, ctx: &egui::Context) {
        let Some(until) = self.hint_until else { return };
        let Some(left) = until.checked_duration_since(Instant::now()) else {
            self.hint_until = None;
            return;
        };
        ctx.request_repaint_after(left);
        let mode = if self.config.ctrl_is_command { "Ctrl acts as Cmd" } else { "Ctrl acts as Control" };
        let text = if self.fullscreen {
            format!("{mode} (F12 to switch)   ·   F11 leaves full screen")
        } else {
            mode.to_string()
        };
        egui::Area::new(egui::Id::unique("hint"))
            .anchor(egui::Align2::CENTER_TOP, [0.0, 48.0])
            .interactable(false)
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    ui.add(egui::Label::new(text).wrap_mode(egui::TextWrapMode::Extend));
                });
            });
    }
}

impl View {
    /// Copy whatever changed since the last frame to the graphics card.
    fn upload(&mut self, ctx: &egui::Context, correct: bool) {
        let mut screen = self.session.screen.lock().unwrap();
        if self.layout != screen.layout {
            self.layout = screen.layout.clone();
            // The Mac answered, or changed something itself, so ask again if it's still not right.
            self.asked_scale = None;
        }
        let fb = &mut screen.fb;
        if fb.w == 0 {
            return;
        }
        let size = [fb.w, fb.h];
        let whole = FbRect { x: 0, y: 0, w: fb.w, h: fb.h };
        if self.colors_on != correct {
            self.colors_on = correct;
            fb.dirty = Some(whole);
        }
        if let Some(dirty) = fb.dirty.take() {
            let reuse = self.texture.as_ref().is_some_and(|t| t.resolution() == size);
            let area = if reuse { dirty } else { whole };
            let mut pixels = Vec::with_capacity(area.w * area.h);
            // Neighbouring pixels are usually identical, so remember the last answer.
            let (mut last_in, mut last_out) = ([0u8, 0, 0, 255], Color32::BLACK);
            for row in area.y..area.y + area.h {
                let start = row * fb.w + area.x;
                pixels.extend(fb.pixels[start..start + area.w].iter().map(|&p| {
                    if p != last_in {
                        let c = if correct { self.colors.pixel(p) } else { p };
                        (last_in, last_out) = (p, Color32::from_rgb(c[0], c[1], c[2]));
                    }
                    last_out
                }));
            }
            let image = ColorImage::new([area.w, area.h], pixels);
            match &mut self.texture {
                Some(t) if reuse => t.set_partial([area.x, area.y], image, TextureOptions::LINEAR),
                t => *t = Some(ctx.load_texture("mac", image, TextureOptions::LINEAR)),
            }
        }
        if screen.cursor_version != self.cursor_version {
            self.cursor_version = screen.cursor_version;
            let c = &screen.cursor;
            let visible = c.w > 0 && c.h > 0 && c.pixels.iter().any(|p| p[3] > 0);
            self.cursor = visible.then(|| Pointer { shape: c.clone(), image: None });
        }
    }

    /// Ask the Mac to draw at the size we show, so nothing is blurred by resizing here.
    fn request_scale(&mut self, ctx: &egui::Context, available: (f64, f64)) {
        let Some(l) = &self.layout else { return };
        let full = l.full_size();
        let wanted = (available.0 / full.0).min(available.1 / full.1).clamp(0.1, 1.0);
        // Within a pixel is as close as it gets.
        if (wanted - l.scale).abs() * full.0.max(full.1) <= 1.5 {
            self.wanted_scale = None;
            return;
        }
        let since = match self.wanted_scale {
            Some((w, since)) if (w - wanted).abs() < 1e-6 => since,
            _ => {
                let now = Instant::now();
                self.wanted_scale = Some((wanted, now));
                now
            }
        };
        const SETTLE: Duration = Duration::from_millis(250);
        const RETRY: Duration = Duration::from_secs(10);
        let already = self
            .asked_scale
            .is_some_and(|(w, at)| (w - wanted).abs() < 1e-6 && at.elapsed() < RETRY);
        if already {
            return;
        }
        if since.elapsed() < SETTLE {
            ctx.request_repaint_after(SETTLE - since.elapsed());
            return;
        }
        self.asked_scale = Some((wanted, Instant::now()));
        self.session.send(Input::Apple(apple::set_scale(wanted)));
    }

    fn show(&mut self, ui: &mut egui::Ui, config: &Config) -> Option<Target> {
        let ctx = ui.ctx().clone();
        self.upload(&ctx, config.mac_colors);
        let area = ui.max_rect();
        ui.painter().rect_filled(area, 0.0, Color32::BLACK);
        let dots = ctx.pixels_per_point();
        let physical = area.size() * dots;
        self.request_scale(&ctx, (physical.x as f64, physical.y as f64));

        let texture = self.texture.as_ref()?;
        let size = texture.resolution_vec2();
        let fit = (physical.x / size.x).min(physical.y / size.y);
        // Show it pixel for pixel when it's already the right size.
        let exact = (fit - 1.0).abs() * size.max_elem() < 2.0;
        let shown = if exact { size } else { size * fit };
        let min = ((area.min.to_vec2() * dots) + (physical - shown) / 2.0).round();
        let rect = egui::Rect::from_min_size((min / dots).to_pos2(), shown / dots);
        let uv = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
        ui.painter().image(texture.id(), rect, uv, Color32::WHITE);

        let hovered = ui.interact(rect, ui.scope_id().with("mac"), egui::Sense::hover()).hovered();
        self.draw_pointer(&ctx, hovered, dots, fit);
        if config.show_stats {
            self.meter(ui, area);
        }

        let remote = self.layout.as_ref().map_or((size.x as f64, size.y as f64), Layout::full_size);
        Some(Target {
            min: (min.x as f64, min.y as f64),
            size: (shown.x as f64, shown.y as f64),
            remote,
            apple: self.apple.is_some(),
            smooth_scroll: self.apple.as_ref().is_some_and(|a| a.scrolls),
        })
    }

    /// Hand the Mac's pointer to Windows, which moves it with no delay at all.
    fn draw_pointer(&mut self, ctx: &egui::Context, hovered: bool, dots: f32, fit: f32) {
        let Some(p) = self.cursor.as_mut().filter(|_| hovered) else {
            ctx.set_cursor_image(None);
            return;
        };
        // Fast mode sends pointers in points; basic mode sends them in screen pixels.
        let scale = if self.apple.is_some() { dots } else { fit };
        let scale = scale.clamp(0.5, 4.0);
        if p.image.as_ref().is_none_or(|(s, _)| (s - scale).abs() > 0.01) {
            p.image = Some((scale, resize_pointer(&p.shape, scale)));
        }
        ctx.set_cursor_image(p.image.as_ref().map(|(_, i)| i.clone()));
    }

    fn meter(&mut self, ui: &egui::Ui, area: egui::Rect) {
        let m = &mut self.meter;
        let elapsed = m.since.elapsed();
        if elapsed >= Duration::from_secs(1) {
            let (now, size) = {
                let g = self.session.screen.lock().unwrap();
                (g.stats, (g.fb.w, g.fb.h))
            };
            let secs = elapsed.as_secs_f64();
            let updates = now.updates - m.last.updates;
            let mbit = (now.bytes - m.last.bytes) as f64 * 8.0 / 1e6 / secs;
            let decode = if updates > 0 {
                (now.decoding - m.last.decoding).as_secs_f64() * 1000.0 / updates as f64
            } else {
                0.0
            };
            let trip = now.round_trip.map_or("round trip unknown".into(), |t| {
                format!("{:.0} ms round trip", t.as_secs_f64() * 1000.0)
            });
            let mode = if self.apple.is_some() { "fast mode" } else { "basic mode" };
            m.text = format!(
                "{trip}  ·  {:.0} updates/s  ·  {mbit:.1} Mbit/s  ·  {decode:.1} ms to decode  ·  {} x {}  ·  {mode}",
                updates as f64 / secs, size.0, size.1
            );
            (m.last, m.since) = (now, Instant::now());
        }
        ui.ctx().request_repaint_after(Duration::from_millis(500));
        let font = egui::FontId::monospace(13.0);
        let galley = ui.painter().layout_no_wrap(m.text.clone(), font, Color32::WHITE);
        let at = area.left_bottom() + egui::vec2(8.0, -galley.size().y - 10.0);
        let back = egui::Rect::from_min_size(at, galley.size()).expand(5.0);
        ui.painter().rect_filled(back, 4.0, Color32::from_black_alpha(200));
        ui.painter().galley(at, galley, Color32::WHITE);
    }
}

fn resize_pointer(c: &mac_viewer::rfb::Cursor, scale: f32) -> egui::CustomCursorImage {
    let to = |v: usize| ((v as f32 * scale).round() as usize).clamp(1, 256);
    let (w, h) = (to(c.w), to(c.h));
    let mut rgba = Vec::with_capacity(w * h * 4);
    for y in 0..h {
        for x in 0..w {
            // Blend the four nearest pixels, weighted by opacity so edges don't go dark.
            let sx = ((x as f32 + 0.5) * c.w as f32 / w as f32 - 0.5).clamp(0.0, c.w as f32 - 1.0);
            let sy = ((y as f32 + 0.5) * c.h as f32 / h as f32 - 0.5).clamp(0.0, c.h as f32 - 1.0);
            let (x0, y0) = (sx as usize, sy as usize);
            let (fx, fy) = (sx - x0 as f32, sy - y0 as f32);
            let mut sum = [0f32; 4];
            for (dx, dy, weight) in [
                (0, 0, (1.0 - fx) * (1.0 - fy)),
                (1, 0, fx * (1.0 - fy)),
                (0, 1, (1.0 - fx) * fy),
                (1, 1, fx * fy),
            ] {
                let p = c.pixels[(y0 + dy).min(c.h - 1) * c.w + (x0 + dx).min(c.w - 1)];
                let a = p[3] as f32 * weight;
                for i in 0..3 {
                    sum[i] += p[i] as f32 * a;
                }
                sum[3] += a;
            }
            let a = sum[3].max(0.001);
            rgba.extend([sum[0] / a, sum[1] / a, sum[2] / a, sum[3]].map(|v| v.round() as u8));
        }
    }
    let hot = |v: usize, max: usize| ((v as f32 * scale) as usize).min(max - 1) as u16;
    egui::CustomCursorImage {
        rgba: rgba.into(),
        size: [w as u16, h as u16],
        hotspot: [hot(c.hot_x, w), hot(c.hot_y, h)],
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.poll_events(&ctx);
        self.handle_actions(&ctx);

        if matches!(self.state, State::Viewing(_)) && !self.fullscreen {
            egui::Panel::top("toolbar").show(ui, |ui| {
                ui.add_space(4.0);
                self.toolbar(ui);
                ui.add_space(4.0);
            });
        }
        match self.state {
            State::Form => {
                egui::CentralPanel::default().show(ui, |ui| self.form(ui));
            }
            State::Connecting { .. } => {
                egui::CentralPanel::default().show(ui, |ui| self.connecting(ui));
            }
            State::Viewing(_) => {
                egui::CentralPanel::no_frame().show(ui, |ui| {
                    if let State::Viewing(v) = &mut self.state {
                        let target = v.show(ui, &self.config);
                        self.router.lock().unwrap().target = target;
                    }
                });
                self.hint(&ctx);
            }
        }
        let capture =
            matches!(self.state, State::Viewing(_)) && !egui::Popup::is_any_open(&ctx);
        self.router.lock().unwrap().set_capture(capture);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.password.zeroize();
        self.vnc_password.zeroize();
        let _ = self.config.save();
    }
}
