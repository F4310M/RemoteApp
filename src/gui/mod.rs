//! Desktop app: the same features as the command line, with windows and
//! buttons. Opens when `magicremote` starts with no command (double click).
//!
//! The remote screen itself opens in its own process (`magicremote connect`),
//! because a program can drive only one native window loop.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, RichText};

use crate::auth;
use crate::bridge;
use crate::client::{self, hosts::HostRecord};
use crate::devices::{self, Device};
use crate::host::{self, HostStatus};
use crate::proto::DEFAULT_PORT;
use crate::service;
use crate::tls;
use crate::wake::setup;

mod i18n;
mod security;
use i18n::{K, Lang, t, tf};

mod theme;
use theme::tw;

const ACCENT: Color32 = tw::INDIGO_600;
const OK: Color32 = tw::EMERALD_600;
const BAD: Color32 = tw::RED_600;
const MUTED: Color32 = tw::SLATE_500;

/// "Online" marker for a host reached only through the cloud bridge.
const VIA_BRIDGE: SocketAddr =
    SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED), 0);

pub fn run() -> anyhow::Result<()> {
    #[cfg(windows)]
    unsafe {
        // Opened by double click: drop the console window that came with us.
        windows::Win32::System::Console::FreeConsole().ok();
    }
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Magic Remote")
            .with_inner_size([980.0, 660.0])
            .with_min_inner_size([720.0, 460.0]),
        ..Default::default()
    };
    eframe::run_native(
        "Magic Remote",
        options,
        Box::new(|cc| Ok(Box::new(App::new(cc)))),
    )
    .map_err(|e| anyhow::anyhow!("cannot open the window: {e}"))
}

#[derive(PartialEq, Clone, Copy)]
enum Tab {
    MyPcs,
    Share,
    Wake,
    Security,
}

/// Something running in the background that the UI shows.
#[derive(Clone, PartialEq)]
enum Job {
    Waking,
    Connecting,
}

struct Shared {
    /// Online state per host fingerprint, from background probes.
    online: HashMap<String, Option<SocketAddr>>,
    jobs: HashMap<String, Job>,
    /// Messages for the person (errors, results), newest last.
    toasts: Vec<(Instant, String, bool)>,
    /// A host that refused us without password: ask for it.
    need_password: Option<String>,
    wake_report: Option<Result<setup::Report, String>>,
    wake_checking: bool,
    /// Installing or removing the Windows service.
    svc_busy: bool,
    /// The service was installed or removed: the settings folder moved.
    svc_changed: bool,
}

struct HostRunner {
    rt: tokio::runtime::Runtime,
    status: Arc<Mutex<HostStatus>>,
}

struct App {
    tab: Tab,
    dir: PathBuf,
    hosts: Vec<HostRecord>,
    devices: Vec<Device>,
    last_reload: Instant,
    shared: Arc<Mutex<Shared>>,
    bg: tokio::runtime::Runtime,
    // "Add PC" form.
    show_add: bool,
    add_addr: String,
    add_fp: String,
    add_password: String,
    add_pair: bool,
    // Password dialog for a known host.
    pw_input: String,
    // Sharing.
    host: Option<HostRunner>,
    paired_only: bool,
    own_fingerprint: String,
    lang: Lang,
    // Cloud bridge: the form and what is saved.
    bridge: bridge::Settings,
    bridge_saved: bridge::Settings,
    // Security.
    security: auth::Settings,
    guard: Arc<Mutex<auth::Guard>>,
    approvals: Arc<Mutex<Option<host::Approval>>>,
    locked: bool,
    last_activity: Instant,
    sec: security::Form,
    // Windows service.
    svc_state: service::State,
    svc_checked: Instant,
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        theme::apply(&cc.egui_ctx);

        let dir = tls::config_dir().unwrap_or_else(|_| PathBuf::from("."));
        let own_fingerprint = tls::load_or_create_identity(&dir)
            .map(|id| tls::display_fingerprint(&id.fingerprint))
            .unwrap_or_default();
        let bg = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .worker_threads(2)
            .build()
            .unwrap();
        let shared = Arc::new(Mutex::new(Shared {
            online: HashMap::new(),
            jobs: HashMap::new(),
            toasts: Vec::new(),
            need_password: None,
            wake_report: None,
            wake_checking: false,
            svc_busy: false,
            svc_changed: false,
        }));
        start_probing(&bg, shared.clone(), cc.egui_ctx.clone());
        let security = auth::load(&dir);
        let bridge_saved = bridge::load(&dir);
        let mut app = App {
            bridge: bridge_saved.clone(),
            bridge_saved,
            tab: Tab::MyPcs,
            hosts: client::hosts::load(&dir),
            devices: devices::list(&dir),
            dir,
            last_reload: Instant::now(),
            shared,
            bg,
            show_add: false,
            add_addr: String::new(),
            add_fp: String::new(),
            add_password: String::new(),
            add_pair: true,
            pw_input: String::new(),
            host: None,
            paired_only: false,
            own_fingerprint,
            lang: load_lang(),
            security,
            guard: Default::default(),
            approvals: Default::default(),
            locked: false,
            last_activity: Instant::now(),
            sec: Default::default(),
            svc_state: service::state(),
            svc_checked: Instant::now(),
        };
        app.hosts.sort_by_key(|h| h.name.to_lowercase());
        app.sec.focus_unlock = true;
        app.lock(); // only if a lock PIN is set
        app
    }

    fn reload(&mut self) {
        self.hosts = client::hosts::load(&self.dir);
        self.hosts.sort_by_key(|h| h.name.to_lowercase());
        self.devices = devices::list(&self.dir);
        // The host learns the bridge's key on first use.
        let disk = bridge::load(&self.dir);
        if disk.addr == self.bridge_saved.addr {
            self.bridge_saved.fingerprint = disk.fingerprint.clone();
            if self.bridge.addr.trim() == disk.addr {
                self.bridge.fingerprint = disk.fingerprint;
            }
        }
        self.last_reload = Instant::now();
    }

    fn toast(&self, text: impl Into<String>, error: bool) {
        self.shared
            .lock()
            .unwrap()
            .toasts
            .push((Instant::now(), text.into(), error));
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        if self.last_reload.elapsed() > Duration::from_secs(2) {
            self.reload();
        }
        let ctx = ui.ctx().clone();
        ctx.request_repaint_after(Duration::from_secs(1));
        self.check_auto_lock(&ctx);
        self.approval_dialog(&ctx);
        if self.locked {
            self.lock_screen(ui);
            return;
        }
        // First start (or no PIN yet): create one before anything else.
        if self.security.app_lock_hash.is_none() {
            self.setup_screen(ui);
            return;
        }

        self.sidebar(ui);

        egui::Panel::bottom("toasts")
            .show_separator_line(false)
            .frame(
                egui::Frame::new()
                    .fill(tw::SLATE_50)
                    .inner_margin(egui::Margin::symmetric(28, 10)),
            )
            .show(ui, |ui| {
                let mut sh = self.shared.lock().unwrap();
                sh.toasts
                    .retain(|(t, _, _)| t.elapsed() < Duration::from_secs(12));
                if sh.toasts.is_empty() {
                    ui.label(
                        RichText::new(tf(self.lang, K::ThisFp, &[("fp", &self.own_fingerprint)]))
                            .small()
                            .color(MUTED),
                    );
                }
                for (_, text, err) in sh.toasts.iter().rev().take(3) {
                    let (fg, bg) = if *err {
                        (BAD, tw::RED_50)
                    } else {
                        (OK, tw::EMERALD_50)
                    };
                    egui::Frame::new()
                        .fill(bg)
                        .stroke(egui::Stroke::new(1.0, fg.gamma_multiply(0.3)))
                        .corner_radius(8)
                        .inner_margin(egui::Margin::symmetric(12, 6))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.label(RichText::new(text).color(fg));
                        });
                }
            });

        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(tw::SLATE_50)
                    .inner_margin(egui::Margin::symmetric(28, 24)),
            )
            .show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink(false)
                    .show(ui, |ui| match self.tab {
                        Tab::MyPcs => self.my_pcs(ui),
                        Tab::Share => self.share(ui),
                        Tab::Wake => self.wake_tab(ui),
                        Tab::Security => self.security_tab(ui),
                    });
            });

        self.password_dialog(&ctx);
        self.add_dialog(&ctx);
    }
}

// ───────────────────────────── I miei PC ─────────────────────────────

impl App {
    /// Menu on the left: logo, pages, then language and lock at the bottom.
    fn sidebar(&mut self, ui: &mut egui::Ui) {
        let l = self.lang;
        egui::Panel::left("sidebar")
            .resizable(false)
            .exact_size(theme::SIDEBAR_WIDTH)
            .show_separator_line(false)
            .frame(
                egui::Frame::new()
                    .fill(tw::SLATE_900)
                    .inner_margin(egui::Margin::symmetric(12, 18)),
            )
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.add_space(4.0);
                    let (rect, _) =
                        ui.allocate_exact_size(egui::vec2(30.0, 30.0), egui::Sense::hover());
                    ui.painter().rect_filled(rect, 8.0, tw::INDIGO_600);
                    ui.painter().text(
                        rect.center(),
                        egui::Align2::CENTER_CENTER,
                        "M",
                        egui::FontId::proportional(18.0),
                        tw::WHITE,
                    );
                    ui.label(
                        RichText::new("Magic Remote")
                            .size(17.0)
                            .strong()
                            .color(tw::WHITE),
                    );
                });
                ui.add_space(22.0);
                ui.spacing_mut().item_spacing.y = 4.0;
                for (tab, icon, key) in [
                    (Tab::MyPcs, "🖥", K::TabMyPcs),
                    (Tab::Share, "📡", K::TabShare),
                    (Tab::Wake, "⏰", K::TabWake),
                    (Tab::Security, "🛡", K::TabSecurity),
                ] {
                    if theme::nav_item(ui, icon, t(l, key), self.tab == tab) {
                        self.tab = tab;
                    }
                }

                ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
                    ui.spacing_mut().item_spacing.y = 8.0;
                    let sharing = self
                        .host
                        .as_ref()
                        .is_some_and(|r| r.status.lock().unwrap().ready);
                    if self.security.app_lock_hash.is_some()
                        && theme::nav_item(ui, "🔒", t(l, K::LockNow), false)
                    {
                        self.lock();
                    }
                    let w = ui.available_width();
                    self.language_menu(ui, w);
                    if sharing {
                        theme::badge(ui, t(l, K::TabShare), tw::WHITE, tw::EMERALD_600);
                    }
                });
            });
    }

    fn language_menu(&mut self, ui: &mut egui::Ui, width: f32) {
        let before = self.lang;
        egui::ComboBox::from_id_salt("lang")
            .width(width)
            .selected_text(format!("🌐  {}", self.lang.native_name()))
            .show_ui(ui, |ui| {
                for lang in Lang::ALL {
                    ui.selectable_value(&mut self.lang, lang, lang.native_name());
                }
            })
            .response
            .on_hover_text(t(self.lang, K::Language));
        if self.lang != before {
            save_lang(self.lang);
        }
    }

    fn my_pcs(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(t(self.lang, K::TabMyPcs))
                    .size(24.0)
                    .strong()
                    .color(tw::SLATE_900),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.add(theme::primary(t(self.lang, K::AddPc))).clicked() {
                    self.show_add = true;
                }
            });
        });
        ui.add_space(10.0);
        if self.hosts.is_empty() {
            theme::card(ui, |ui| {
                ui.vertical_centered(|ui| {
                    ui.add_space(16.0);
                    ui.label(RichText::new("🖥").size(36.0).color(tw::SLATE_400));
                    ui.label(
                        RichText::new(t(self.lang, K::NoPcsYet))
                            .strong()
                            .size(16.0)
                            .color(tw::SLATE_900),
                    );
                    ui.label(RichText::new(t(self.lang, K::NoPcsHelp)).color(MUTED));
                    ui.add_space(16.0);
                });
            });
            return;
        }
        let hosts = self.hosts.clone();
        for h in &hosts {
            self.host_card(ui, h);
        }
    }

    fn host_card(&mut self, ui: &mut egui::Ui, h: &HostRecord) {
        let (online, job) = {
            let sh = self.shared.lock().unwrap();
            (
                sh.online.get(&h.fingerprint).cloned(),
                sh.jobs.get(&h.fingerprint).cloned(),
            )
        };
        let l = self.lang;
        theme::card(ui, |ui| {
            let (dot, state) = match online {
                Some(Some(a)) if a == VIA_BRIDGE => (OK, t(l, K::StateOnBridge)),
                Some(Some(_)) => (OK, t(l, K::StateOn)),
                Some(None) => (MUTED, t(l, K::StateOff)),
                None => (MUTED, t(l, K::StateChecking)),
            };
            ui.horizontal(|ui| {
                let (rect, _) =
                    ui.allocate_exact_size(egui::vec2(14.0, 14.0), egui::Sense::hover());
                ui.painter().circle_filled(rect.center(), 6.0, dot);
                ui.label(
                    RichText::new(&h.name)
                        .size(17.0)
                        .strong()
                        .color(tw::SLATE_900),
                );
                ui.with_layout(
                    egui::Layout::right_to_left(egui::Align::Center),
                    |ui| match job {
                        Some(Job::Waking) => {
                            ui.label(t(l, K::Waking));
                            ui.spinner();
                        }
                        Some(Job::Connecting) => {
                            ui.label(t(l, K::Connecting));
                            ui.spinner();
                        }
                        None => {
                            let is_on = matches!(online, Some(Some(_)));
                            if ui.add(theme::primary(t(l, K::Connect))).clicked() {
                                self.connect(h, None, false, None);
                            }
                            if h.wake.is_some()
                                && !is_on
                                && ui.button(t(l, K::WakeAndConnect)).clicked()
                            {
                                self.wake_and_connect(h);
                            }
                        }
                    },
                );
            });
            let wake = match &h.wake {
                Some(w) if w.public.is_some() => t(l, K::WakeInternet),
                Some(_) => t(l, K::WakeLan),
                None => t(l, K::WakeNone),
            };
            let addr = if h.last_addr.ip().is_unspecified() {
                t(l, K::ViaBridge).to_string()
            } else {
                h.last_addr.to_string()
            };
            ui.label(RichText::new(format!("{state} · {addr} · {wake}")).color(MUTED));
        });
    }

    fn add_dialog(&mut self, ctx: &egui::Context) {
        if !self.show_add {
            return;
        }
        let mut open = true;
        let l = self.lang;
        let bridge_on = self.bridge_saved.active().is_some();
        egui::Window::new(t(l, K::AddTitle))
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .open(&mut open)
            .show(ctx, |ui| {
                ui.label(RichText::new(t(l, K::AddHelp)).color(MUTED));
                egui::Grid::new("add")
                    .num_columns(2)
                    .spacing([12.0, 10.0])
                    .show(ui, |ui| {
                        ui.label(t(l, K::Address));
                        ui.add(
                            egui::TextEdit::singleline(&mut self.add_addr)
                                .hint_text(if bridge_on {
                                    format!("192.168.1.20 ({})", t(l, K::AddrHintBridge))
                                } else {
                                    "192.168.1.20".to_string()
                                })
                                .desired_width(280.0),
                        );
                        ui.end_row();
                        ui.label(t(l, K::Fingerprint));
                        ui.add(
                            egui::TextEdit::singleline(&mut self.add_fp)
                                .hint_text("A1B2-C3D4-…")
                                .desired_width(280.0),
                        );
                        ui.end_row();
                        ui.label(t(l, K::Password));
                        ui.add(
                            egui::TextEdit::singleline(&mut self.add_password)
                                .password(true)
                                .desired_width(280.0),
                        );
                        ui.end_row();
                    });
                ui.checkbox(&mut self.add_pair, t(l, K::PairCheckbox));
                ui.add_space(6.0);
                let fp_ok = self
                    .add_fp
                    .chars()
                    .filter(|c| c.is_ascii_hexdigit())
                    .count()
                    >= 32;
                let ready = (!self.add_addr.trim().is_empty() || bridge_on) && fp_ok;
                if !fp_ok && !self.add_fp.is_empty() {
                    ui.label(RichText::new(t(l, K::FpTooShort)).color(BAD));
                }
                if ui
                    .add_enabled(ready, theme::primary(t(l, K::Connect)))
                    .clicked()
                {
                    let pw = (!self.add_password.is_empty()).then(|| self.add_password.clone());
                    // No address: the fingerprint finds the PC on the bridge.
                    let target = match self.add_addr.trim() {
                        "" => self.add_fp.trim(),
                        a => a,
                    };
                    let fake = HostRecord {
                        name: target.to_string(),
                        fingerprint: self.add_fp.trim().to_string(),
                        last_addr: "0.0.0.0:0".parse().unwrap(),
                        wake: None,
                        bridge: None,
                    };
                    self.connect(
                        &fake,
                        pw,
                        self.add_pair,
                        Some(self.add_fp.trim().to_string()),
                    );
                    self.show_add = false;
                    self.add_password.clear();
                }
            });
        if !open {
            self.show_add = false;
        }
    }

    fn password_dialog(&mut self, ctx: &egui::Context) {
        let Some(fp) = self.shared.lock().unwrap().need_password.clone() else {
            return;
        };
        let Some(h) = self.hosts.iter().find(|h| h.fingerprint == fp).cloned() else {
            self.shared.lock().unwrap().need_password = None;
            return;
        };
        let mut open = true;
        let mut go = false;
        let mut pair = true;
        let l = self.lang;
        egui::Window::new(tf(l, K::PwTitle, &[("name", &h.name)]))
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .open(&mut open)
            .show(ctx, |ui| {
                ui.label(t(l, K::PwHelp));
                let r = ui.add(
                    egui::TextEdit::singleline(&mut self.pw_input)
                        .password(true)
                        .desired_width(260.0),
                );
                ui.checkbox(&mut pair, t(l, K::PairShort));
                go = ui.add(theme::primary(t(l, K::Connect))).clicked()
                    || (r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)));
            });
        if go && !self.pw_input.is_empty() {
            let pw = std::mem::take(&mut self.pw_input);
            self.shared.lock().unwrap().need_password = None;
            self.connect(&h, Some(pw), pair, None);
        } else if !open {
            self.pw_input.clear();
            self.shared.lock().unwrap().need_password = None;
        }
    }

    /// Opens the remote screen in a separate process and reports how it ended.
    fn connect(
        &self,
        h: &HostRecord,
        password: Option<String>,
        pair: bool,
        fingerprint: Option<String>,
    ) {
        let mut cmd = self_command();
        cmd.arg("connect").arg(&h.name);
        if pair {
            cmd.arg("--pair");
        }
        if let Some(fp) = &fingerprint {
            cmd.arg("--fingerprint").arg(fp);
        }
        // The password goes through a pipe: not visible in the process list
        // or environment.
        cmd.env_remove("MAGICREMOTE_PASSWORD");
        if password.is_some() {
            cmd.arg("--password-stdin").stdin(Stdio::piped());
        } else {
            cmd.stdin(Stdio::null());
        }
        cmd.stdout(Stdio::null()).stderr(Stdio::piped());
        let key = h.fingerprint.clone();
        let name = h.name.clone();
        let shared = self.shared.clone();
        let l = self.lang;
        shared
            .lock()
            .unwrap()
            .jobs
            .insert(key.clone(), Job::Connecting);
        std::thread::spawn(move || {
            let result = cmd.spawn().and_then(|mut c| {
                if let (Some(p), Some(mut stdin)) = (password, c.stdin.take()) {
                    use std::io::Write;
                    writeln!(stdin, "{p}")?;
                }
                c.wait_with_output()
            });
            let mut sh = shared.lock().unwrap();
            sh.jobs.remove(&key);
            match result {
                Ok(out) if out.status.success() => {}
                Ok(out) => {
                    let err = String::from_utf8_lossy(&out.stderr);
                    let msg = friendly_error(l, &err);
                    if err.contains("no terminal to ask") {
                        sh.need_password = Some(key);
                    } else {
                        sh.toasts
                            .push((Instant::now(), format!("{name}: {msg}"), true));
                    }
                }
                Err(e) => sh.toasts.push((
                    Instant::now(),
                    tf(l, K::ErrSpawn, &[("e", &e.to_string())]),
                    true,
                )),
            }
        });
    }

    fn wake_and_connect(&self, h: &HostRecord) {
        let shared = self.shared.clone();
        let key = h.fingerprint.clone();
        let name = h.name.clone();
        let l = self.lang;
        shared.lock().unwrap().jobs.insert(key.clone(), Job::Waking);
        std::thread::spawn(move || {
            let r = client::wake_until_up(&name, Duration::from_secs(120));
            let mut sh = shared.lock().unwrap();
            sh.jobs.remove(&key);
            match r {
                Ok((rec, addr)) => {
                    sh.online.insert(key.clone(), Some(addr));
                    sh.toasts.push((
                        Instant::now(),
                        tf(l, K::IsOn, &[("name", &rec.name)]),
                        false,
                    ));
                    drop(sh);
                    std::thread::sleep(Duration::from_millis(500));
                    let mut cmd = self_command();
                    cmd.arg("connect")
                        .arg(&rec.name)
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null());
                    let _ = cmd.spawn();
                }
                Err(e) => {
                    tracing::warn!("wake failed: {e:#}");
                    sh.toasts.push((
                        Instant::now(),
                        tf(l, K::WakeFailed, &[("name", &name)]),
                        true,
                    ));
                }
            }
        });
    }
}

/// Turns the command line's error text into a short sentence.
fn friendly_error(l: Lang, stderr: &str) -> String {
    let text = stderr
        .lines()
        .filter(|l| !l.contains(" WARN ") && !l.trim().is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if let Some(i) = text.find("try again in ") {
        let wait = text[i + 13..]
            .split(['\n', ',', ';'])
            .next()
            .unwrap_or("")
            .trim();
        tf(l, K::ErrLocked, &[("wait", wait)])
    } else if text.contains("did not allow") {
        t(l, K::ErrDeclined).into()
    } else if text.contains("wrong password") {
        t(l, K::ErrWrongPw).into()
    } else if text.contains("busy") {
        t(l, K::ErrBusy).into()
    } else if text.contains("does not match") || text.contains("identity changed") {
        t(l, K::ErrFp).into()
    } else if text.contains("not connected to the cloud bridge") {
        t(l, K::ErrBridgeOffline).into()
    } else if text.contains("bridge access code") {
        t(l, K::ErrBridgeCode).into()
    } else if text.contains("the bridge") && text.contains("does not answer") {
        t(l, K::ErrBridgeDown).into()
    } else if text.contains("no answer") || text.contains("not answering") {
        t(l, K::ErrNoAnswer).into()
    } else if text.contains("only paired") {
        t(l, K::ErrPairedOnly).into()
    } else {
        text.trim_start_matches("Error: ")
            .chars()
            .take(220)
            .collect()
    }
}

/// Language chosen in the menu, or the system one.
fn load_lang() -> Lang {
    tls::config_dir()
        .ok()
        .and_then(|d| std::fs::read_to_string(d.join("language")).ok())
        .and_then(|c| Lang::from_code(c.trim()))
        .unwrap_or_else(Lang::detect)
}

fn save_lang(lang: Lang) {
    if let Ok(d) = tls::config_dir() {
        let _ = std::fs::write(d.join("language"), lang.code());
    }
}

/// This same program, without a console window on Windows.
fn self_command() -> Command {
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("magicremote"));
    #[allow(unused_mut)]
    let mut cmd = Command::new(exe);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// Checks every few seconds which known PCs are on.
fn start_probing(bg: &tokio::runtime::Runtime, shared: Arc<Mutex<Shared>>, ctx: egui::Context) {
    bg.spawn(async move {
        loop {
            let dir = match tls::config_dir() {
                Ok(d) => d,
                Err(_) => return,
            };
            for rec in client::hosts::load(&dir) {
                // Do not knock while we are connecting or waking: the host
                // has a single seat.
                if shared.lock().unwrap().jobs.contains_key(&rec.fingerprint) {
                    continue;
                }
                let Ok(cfg) = client::pinned_config(&rec) else {
                    continue;
                };
                let mut up = client::probe(&rec, &cfg, Duration::from_millis(1500)).await;
                if up.is_none()
                    && let Some(b) = rec.bridge.clone().or_else(|| bridge::load(&dir).active())
                    && bridge::host_online(&b, &rec.fingerprint).await
                {
                    up = Some(VIA_BRIDGE);
                }
                shared
                    .lock()
                    .unwrap()
                    .online
                    .insert(rec.fingerprint.clone(), up);
                ctx.request_repaint();
            }
            tokio::time::sleep(Duration::from_secs(10)).await;
        }
    });
}

// ──────────────────────────── Condividi ────────────────────────────

impl App {
    fn share(&mut self, ui: &mut egui::Ui) {
        let l = self.lang;
        theme::page_title(ui, t(l, K::TabShare), Some(t(l, K::ShareHelp)));

        self.refresh_service();
        if self.svc_state != service::State::Unsupported {
            self.service_card(ui);
            ui.add_space(10.0);
        }
        if self.svc_state == service::State::Running {
            self.service_sharing(ui);
        } else {
            match &self.host {
                None => {
                    ui.checkbox(&mut self.paired_only, t(l, K::PairedOnlyCheckbox));
                    if ui.add(theme::primary(t(l, K::StartSharing))).clicked() {
                        self.start_host();
                    }
                }
                Some(runner) => {
                    let st = runner.status.lock().unwrap().clone();
                    if let Some(err) = &st.error {
                        ui.label(RichText::new(tf(l, K::Error, &[("e", err)])).color(BAD));
                    } else if !st.ready {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(t(l, K::Starting));
                        });
                    } else {
                        theme::card(ui, |ui| {
                            egui::Grid::new("share")
                                .num_columns(2)
                                .spacing([16.0, 10.0])
                                .show(ui, |ui| {
                                    ui.label(t(l, K::Address));
                                    let addr = st
                                        .lan_ip
                                        .map(|i| i.to_string())
                                        .unwrap_or_else(|| "?".into());
                                    copyable(ui, &addr, 20.0, l);
                                    ui.end_row();
                                    ui.label(t(l, K::Fingerprint));
                                    copyable(ui, &st.fingerprint, 16.0, l);
                                    ui.end_row();
                                    ui.label(t(l, K::Password));
                                    match &st.password {
                                        Some(_) if self.security.access_hash.is_some() => {
                                            ui.label(t(l, K::PasswordFixed));
                                        }
                                        Some(p) => copyable(ui, p, 20.0, l),
                                        None => {
                                            ui.label(t(l, K::PasswordDisabled));
                                        }
                                    }
                                    ui.end_row();
                                    ui.label(t(l, K::FromInternet));
                                    ui.label(
                                        RichText::new(router_text(
                                            l,
                                            st.router.as_ref(),
                                            &st.internet,
                                        ))
                                        .color(if st.internet_ok { OK } else { MUTED }),
                                    );
                                    ui.end_row();
                                    ui.label(t(l, K::BridgeTitle));
                                    let (text, color) = match &st.bridge {
                                        None => (t(l, K::BridgeOffRow).to_string(), MUTED),
                                        Some((a, bridge::State::Online)) => {
                                            (tf(l, K::BridgeOnline, &[("addr", a)]), OK)
                                        }
                                        Some((a, bridge::State::Connecting)) => {
                                            (tf(l, K::BridgeConnecting, &[("addr", a)]), MUTED)
                                        }
                                        Some((a, bridge::State::Failed(e))) => (
                                            tf(
                                                l,
                                                K::BridgeFailed,
                                                &[("addr", a), ("e", &short_error(e))],
                                            ),
                                            BAD,
                                        ),
                                    };
                                    ui.label(RichText::new(text).color(color));
                                    ui.end_row();
                                    ui.label(t(l, K::Now));
                                    match &st.viewer {
                                        Some(v) => ui.label(
                                            RichText::new(tf(l, K::ViewerConnected, &[("v", v)]))
                                                .color(OK),
                                        ),
                                        None => ui.label(
                                            RichText::new(t(l, K::WaitingConnections)).color(MUTED),
                                        ),
                                    };
                                    ui.end_row();
                                });
                        });
                    }
                    ui.add_space(6.0);
                    if ui.add(theme::danger(t(l, K::StopSharing))).clicked()
                        && let Some(r) = self.host.take()
                    {
                        r.rt.shutdown_background();
                    }
                    if !st.events.is_empty() {
                        ui.add_space(10.0);
                        theme::card(ui, |ui| {
                            ui.label(
                                RichText::new(t(l, K::Activity))
                                    .strong()
                                    .color(tw::SLATE_900),
                            );
                            for e in st.events.iter().rev().take(6) {
                                ui.label(RichText::new(e).color(MUTED));
                            }
                        });
                    }
                }
            }
        }

        ui.add_space(14.0);
        self.bridge_section(ui);

        ui.add_space(14.0);
        let mut revoke = None;
        theme::card(ui, |ui| {
            ui.label(
                RichText::new(t(l, K::PairedPcs))
                    .strong()
                    .size(16.0)
                    .color(tw::SLATE_900),
            );
            if self.devices.is_empty() {
                ui.label(RichText::new(t(l, K::NoPaired)).color(MUTED));
            }
            for d in &self.devices {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(&d.name).strong());
                    ui.label(
                        RichText::new(tls::display_fingerprint(&d.fingerprint)[..19].to_string())
                            .monospace()
                            .color(MUTED),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button(t(l, K::Revoke)).clicked() {
                            revoke = Some(d.fingerprint.clone());
                        }
                    });
                });
            }
        });
        if let Some(fp) = revoke {
            match devices::revoke(&self.dir, &fp) {
                Ok(gone) => self.toast(
                    tf(
                        l,
                        K::Revoked,
                        &[("name", gone.first().map(|d| d.name.as_str()).unwrap_or("?"))],
                    ),
                    false,
                ),
                Err(e) => self.toast(tf(l, K::Error, &[("e", &e.to_string())]), true),
            }
            self.reload();
        }
    }

    /// Turn the cloud bridge on or off and say where it is.
    fn bridge_section(&mut self, ui: &mut egui::Ui) {
        let l = self.lang;
        theme::card(ui, |ui| {
            ui.label(
                RichText::new(t(l, K::BridgeTitle))
                    .strong()
                    .size(16.0)
                    .color(tw::SLATE_900),
            );
            ui.label(RichText::new(t(l, K::BridgeHelp)).color(MUTED));
            ui.checkbox(
                &mut self.bridge.enabled,
                RichText::new(t(l, K::BridgeEnabled)).strong(),
            );
            egui::Grid::new("bridge")
                .num_columns(2)
                .spacing([12.0, 8.0])
                .show(ui, |ui| {
                    ui.label(t(l, K::BridgeAddress));
                    ui.add(
                        egui::TextEdit::singleline(&mut self.bridge.addr)
                            .hint_text(format!("ponte.example.com:{}", bridge::DEFAULT_PORT))
                            .desired_width(280.0),
                    );
                    ui.end_row();
                    ui.label(t(l, K::BridgeToken));
                    ui.add(
                        egui::TextEdit::singleline(&mut self.bridge.token)
                            .password(true)
                            .hint_text(t(l, K::BridgeTokenHint))
                            .desired_width(280.0),
                    );
                    ui.end_row();
                });
            if let Some(fp) = &self.bridge_saved.fingerprint
                && self.bridge.addr.trim() == self.bridge_saved.addr
            {
                ui.label(
                    RichText::new(tf(l, K::BridgeFp, &[("fp", &tls::display_fingerprint(fp))]))
                        .monospace()
                        .color(MUTED),
                );
            }
            let changed = self.bridge != self.bridge_saved;
            if ui
                .add_enabled(changed, theme::primary(t(l, K::Save)))
                .clicked()
            {
                if self.bridge.enabled && self.bridge.addr.trim().is_empty() {
                    self.toast(t(l, K::BridgeNeedAddr), true);
                    return;
                }
                self.bridge.addr = self.bridge.addr.trim().to_string();
                // Same bridge: keep the key learned meanwhile. Another
                // bridge: learn its key again.
                let disk = bridge::load(&self.dir);
                self.bridge.fingerprint = (self.bridge.addr == disk.addr)
                    .then_some(disk.fingerprint)
                    .flatten();
                match bridge::save(&self.dir, &self.bridge) {
                    Ok(()) => {
                        self.bridge_saved = self.bridge.clone();
                        self.toast(t(l, K::BridgeSaved), false);
                    }
                    Err(e) => self.toast(tf(l, K::Error, &[("e", &e.to_string())]), true),
                }
            }
        });
    }

    /// Asks Windows about the service now and then (cheap), and picks up
    /// the settings folder again after an install or removal.
    fn refresh_service(&mut self) {
        let changed = std::mem::take(&mut self.shared.lock().unwrap().svc_changed);
        if changed || self.svc_checked.elapsed() > Duration::from_secs(3) {
            self.svc_state = service::state();
            self.svc_checked = Instant::now();
        }
        if changed {
            self.reopen_dir();
        }
    }

    /// The settings folder is the service's while it is installed, the
    /// person's own otherwise: read everything from the current one.
    fn reopen_dir(&mut self) {
        let Ok(dir) = tls::config_dir() else {
            return;
        };
        self.own_fingerprint = tls::load_or_create_identity(&dir)
            .map(|id| tls::display_fingerprint(&id.fingerprint))
            .unwrap_or_default();
        self.security = auth::load(&dir);
        self.bridge_saved = bridge::load(&dir);
        self.bridge = self.bridge_saved.clone();
        self.dir = dir;
        self.reload();
    }

    fn service_card(&mut self, ui: &mut egui::Ui) {
        let l = self.lang;
        let busy = self.shared.lock().unwrap().svc_busy;
        theme::card(ui, |ui| {
            ui.label(
                RichText::new(t(l, K::SvcTitle))
                    .strong()
                    .size(16.0)
                    .color(tw::SLATE_900),
            );
            match self.svc_state {
                service::State::Running => {
                    ui.label(RichText::new(t(l, K::SvcOn)).color(OK));
                }
                service::State::Stopped => {
                    ui.label(RichText::new(t(l, K::SvcStopped)).color(BAD));
                    ui.label(RichText::new(t(l, K::SvcHelp)).color(MUTED));
                }
                _ => {
                    ui.label(RichText::new(t(l, K::SvcHelp)).color(MUTED));
                }
            }
            ui.add_space(4.0);
            if busy {
                ui.spinner();
            } else if self.svc_state == service::State::Running {
                if ui.button(t(l, K::SvcRemove)).clicked() {
                    self.service_action(false);
                }
            } else if ui.add(theme::primary(t(l, K::SvcInstall))).clicked() {
                self.service_action(true);
            }
        });
    }

    /// What the app shows while the service shares this PC.
    fn service_sharing(&mut self, ui: &mut egui::Ui) {
        let l = self.lang;
        theme::card(ui, |ui| {
            egui::Grid::new("svc-share")
                .num_columns(2)
                .spacing([16.0, 10.0])
                .show(ui, |ui| {
                    ui.label(t(l, K::Address));
                    let addr = host::lan_ip()
                        .map(|i| i.to_string())
                        .unwrap_or_else(|| "?".into());
                    copyable(ui, &addr, 20.0, l);
                    ui.end_row();
                    ui.label(t(l, K::Fingerprint));
                    let fp = self.own_fingerprint.clone();
                    copyable(ui, &fp, 16.0, l);
                    ui.end_row();
                    if self.security.access_hash.is_some() {
                        ui.label(t(l, K::Password));
                        ui.label(t(l, K::PasswordFixed));
                        ui.end_row();
                    }
                });
            if self.security.access_hash.is_none() && self.devices.is_empty() {
                ui.label(RichText::new(t(l, K::SvcNoLogin)).color(BAD));
            }
            if self.security.approve_new {
                ui.label(RichText::new(t(l, K::SvcApproveNote)).color(MUTED));
            }
        });
    }

    /// Installs (or removes) the service with administrator rights: Windows
    /// asks the person to confirm.
    fn service_action(&mut self, install: bool) {
        if install && let Some(r) = self.host.take() {
            // The service takes over the port.
            r.rt.shutdown_background();
        }
        let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("magicremote"));
        let shared = self.shared.clone();
        let l = self.lang;
        shared.lock().unwrap().svc_busy = true;
        std::thread::spawn(move || {
            let verb = if install { "install" } else { "uninstall" };
            #[cfg(windows)]
            let status = {
                use std::os::windows::process::CommandExt;
                let ps = format!(
                    "$p = Start-Process -FilePath '{}' -ArgumentList 'service','{verb}' -Verb RunAs -WindowStyle Hidden -Wait -PassThru; exit $p.ExitCode",
                    exe.display().to_string().replace('\'', "''")
                );
                Command::new("powershell")
                    .args(["-NoProfile", "-Command", &ps])
                    .creation_flags(0x0800_0000)
                    .status()
            };
            #[cfg(not(windows))]
            let status = Command::new(&exe).args(["service", verb]).status();
            let ok = matches!(status, Ok(s) if s.success());
            let text = match (ok, install) {
                (true, true) => t(l, K::SvcInstalled).to_string(),
                (true, false) => t(l, K::SvcRemoved).to_string(),
                (false, _) => tf(
                    l,
                    K::SvcFailed,
                    &[(
                        "log",
                        &service::shared_dir()
                            .join("service.log")
                            .display()
                            .to_string(),
                    )],
                ),
            };
            let mut sh = shared.lock().unwrap();
            sh.toasts.push((Instant::now(), text, !ok));
            sh.svc_busy = false;
            sh.svc_changed = true;
        });
    }

    fn start_host(&mut self) {
        let rt = match tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .worker_threads(2)
            .build()
        {
            Ok(rt) => rt,
            Err(e) => return self.toast(tf(self.lang, K::Error, &[("e", &e.to_string())]), true),
        };
        let status = Arc::new(Mutex::new(HostStatus::default()));
        let opts = host::HostOptions {
            bind: "0.0.0.0".parse().unwrap(),
            port: DEFAULT_PORT,
            password: None,
            fps: 30,
            bitrate_kbps: 8000,
            paired_only: self.paired_only,
            no_upnp: false,
            no_bridge: false,
            status: Some(status.clone()),
            guard: self.guard.clone(),
            approvals: Some(self.approvals.clone()),
        };
        let st = status.clone();
        rt.spawn(async move {
            if let Err(e) = host::run(opts).await {
                st.lock().unwrap().error = Some(format!("{e:#}"));
            }
        });
        self.host = Some(HostRunner { rt, status });
    }
}

/// The last part of an error chain, short enough for one line.
fn short_error(e: &str) -> String {
    e.rsplit(": ")
        .next()
        .unwrap_or(e)
        .chars()
        .take(80)
        .collect()
}

/// Big selectable text with a copy button.
/// The router's answer in the user's language.
fn router_text(l: Lang, r: Option<&crate::wake::setup::Router>, fallback: &str) -> String {
    use crate::wake::setup::Router;
    match r {
        Some(Router::Mapped(a)) => tf(l, K::NetMapped, &[("addr", &a.to_string())]),
        Some(Router::Cgnat(ip)) => tf(l, K::NetCgnat, &[("ip", &ip.to_string())]),
        Some(Router::NoUpnp) => t(l, K::NetNoUpnp).to_string(),
        Some(Router::Failed(e)) => tf(l, K::NetFailed, &[("err", e)]),
        Some(Router::Disabled) => t(l, K::NetDisabled).to_string(),
        None => fallback.to_string(),
    }
}

fn copyable(ui: &mut egui::Ui, text: &str, size: f32, l: Lang) {
    ui.horizontal(|ui| {
        ui.label(RichText::new(text).monospace().size(size).strong());
        if ui.small_button(t(l, K::Copy)).clicked() {
            ui.ctx().copy_text(text.to_string());
        }
    });
}

// ──────────────────────────── Risveglio ────────────────────────────

impl App {
    fn wake_tab(&mut self, ui: &mut egui::Ui) {
        let l = self.lang;
        theme::page_title(ui, t(l, K::WakeTitle), Some(t(l, K::WakeHelp)));
        let (checking, report) = {
            let sh = self.shared.lock().unwrap();
            (
                sh.wake_checking,
                sh.wake_report
                    .as_ref()
                    .map(|r| r.as_ref().map(|_| ()).map_err(|e| e.clone())),
            )
        };
        ui.horizontal(|ui| {
            if ui
                .add_enabled(!checking, theme::primary(t(l, K::CheckThisPc)))
                .clicked()
            {
                self.run_wake_check(false);
            }
            if ui
                .add_enabled(!checking, egui::Button::new(t(l, K::FixSettings)))
                .on_hover_text(t(l, K::FixHover))
                .clicked()
            {
                self.fix_wake_settings();
            }
            if checking {
                ui.spinner();
            }
        });
        ui.add_space(8.0);
        match report {
            None => {}
            Some(Err(e)) => {
                ui.label(RichText::new(e).color(BAD));
            }
            Some(Ok(())) => {
                let sh = self.shared.lock().unwrap();
                let Some(Ok(r)) = &sh.wake_report else { return };
                let (text, color) = match r.verdict {
                    setup::Verdict::Internet => (t(l, K::VerdictInternet), OK),
                    setup::Verdict::LanOnly => (t(l, K::VerdictLan), ACCENT),
                    setup::Verdict::NotReady => (t(l, K::VerdictNotReady), BAD),
                };
                theme::card(ui, |ui| {
                    ui.label(RichText::new(text).size(17.0).strong().color(color));
                    ui.add_space(4.0);
                    for c in &r.checks {
                        let (mark, color) = match c.ok {
                            Some(true) => ("✓", OK),
                            Some(false) => ("✗", BAD),
                            None => ("•", MUTED),
                        };
                        ui.horizontal_wrapped(|ui| {
                            ui.label(RichText::new(mark).color(color).strong());
                            ui.label(&c.text);
                        });
                    }
                });
            }
        }
    }

    fn run_wake_check(&self, apply: bool) {
        let shared = self.shared.clone();
        shared.lock().unwrap().wake_checking = true;
        self.bg.spawn(async move {
            let r = setup::diagnose(DEFAULT_PORT, apply)
                .await
                .map_err(|e| format!("{e:#}"));
            let mut sh = shared.lock().unwrap();
            sh.wake_report = Some(r);
            sh.wake_checking = false;
        });
    }

    /// The card settings need administrator rights: run `wake-setup --apply`
    /// elevated, then check again.
    fn fix_wake_settings(&self) {
        let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("magicremote"));
        let shared = self.shared.clone();
        let l = self.lang;
        shared.lock().unwrap().wake_checking = true;
        let handle = self.bg.handle().clone();
        std::thread::spawn(move || {
            #[cfg(windows)]
            let status = {
                use std::os::windows::process::CommandExt;
                let ps = format!(
                    "Start-Process -FilePath '{}' -ArgumentList 'wake-setup','--apply' -Verb RunAs -WindowStyle Hidden -Wait",
                    exe.display().to_string().replace('\'', "''")
                );
                Command::new("powershell")
                    .args(["-NoProfile", "-Command", &ps])
                    .creation_flags(0x0800_0000)
                    .status()
            };
            #[cfg(not(windows))]
            let status = Command::new("pkexec")
                .arg(&exe)
                .args(["wake-setup", "--apply"])
                .status();
            if !matches!(status, Ok(s) if s.success()) {
                shared.lock().unwrap().toasts.push((
                    Instant::now(),
                    t(l, K::FixFailed).into(),
                    true,
                ));
            }
            let r = handle
                .block_on(setup::diagnose(DEFAULT_PORT, false))
                .map_err(|e| format!("{e:#}"));
            let mut sh = shared.lock().unwrap();
            sh.wake_report = Some(r);
            sh.wake_checking = false;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::friendly_error;
    use super::i18n::Lang;

    #[test]
    fn errors_in_plain_words() {
        assert_eq!(
            friendly_error(
                Lang::It,
                "Error: the host refused the connection: wrong password\n"
            ),
            "password sbagliata"
        );
        assert_eq!(
            friendly_error(
                Lang::En,
                "Error: the host refused the connection: wrong password\n"
            ),
            "wrong password"
        );
        assert!(
            friendly_error(Lang::It, "Error: the host is busy: another PC")
                .contains("già collegato")
        );
        assert!(friendly_error(Lang::De, "Error: something odd").contains("something odd"));
        assert_eq!(
            friendly_error(
                Lang::It,
                "Error: the host refused the connection: wrong password; too many wrong passwords: try again in 15 min\n"
            ),
            "troppe password sbagliate: riprova tra 15 min"
        );
        assert!(
            friendly_error(Lang::En, "Error: the host refused the connection: the person at the host did not allow the connection")
                .contains("did not allow")
        );
    }
}
