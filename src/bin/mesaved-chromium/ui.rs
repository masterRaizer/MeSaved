//! eframe/egui desktop UI — dark Windows 11 styling.

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use egui::{Align, Color32, CornerRadius, FontId, Frame, Layout, Margin, RichText, Sense, Stroke, TextStyle, Vec2};

use crate::browser::{self, BrowserInstall, DownloadProgress};
use mesaved::config::{self, now_unix, AppConfig, ExitClass, ExtensionEntry, ExtensionSource, GeoInfo, Location, Profile, ProxyConfig, ProxyKind};
use crate::extensions;
use mesaved::geoip::{self, Route};
use mesaved::locale;
use mesaved::locations;
use mesaved::logging;
use crate::session::{region_from_geo, LaunchRequest, Phase, SessionManager, SessionState};

// ---------------------------------------------------------------------------
// Palette (Windows 11 dark + cyan / emerald brand accents)
// ---------------------------------------------------------------------------

const BG: Color32 = Color32::from_rgb(0x1f, 0x1f, 0x1f);
const NAV_BG: Color32 = Color32::from_rgb(0x1a, 0x1a, 0x1a);
const CARD: Color32 = Color32::from_rgb(0x2b, 0x2b, 0x2b);
const CARD_HOVER: Color32 = Color32::from_rgb(0x32, 0x32, 0x32);
const CARD_SEL: Color32 = Color32::from_rgb(0x23, 0x35, 0x3a);
const BORDER: Color32 = Color32::from_rgb(0x3a, 0x3a, 0x3a);
const INPUT: Color32 = Color32::from_rgb(0x1c, 0x1c, 0x1c);
const TEXT: Color32 = Color32::from_rgb(0xec, 0xec, 0xec);
const WEAK: Color32 = Color32::from_rgb(0x9b, 0x9b, 0x9b);
const ACCENT: Color32 = Color32::from_rgb(0x22, 0xd3, 0xee);
const EMERALD: Color32 = Color32::from_rgb(0x10, 0xb9, 0x81);
const DANGER: Color32 = Color32::from_rgb(0xf8, 0x71, 0x71);
const WARN: Color32 = Color32::from_rgb(0xfb, 0xbf, 0x24);
const IDLE: Color32 = Color32::from_rgb(0x6b, 0x6b, 0x6b);
/// Selected row in the location picker (Firefox VPN style violet).
const PICK: Color32 = Color32::from_rgb(0x8f, 0x7a, 0xd6);

// ---------------------------------------------------------------------------
// Background jobs
// ---------------------------------------------------------------------------

struct Job<T> {
    slot: Arc<Mutex<Option<Result<T, String>>>>,
}

impl<T: Send + 'static> Job<T> {
    fn spawn<F>(rt: &tokio::runtime::Handle, ctx: &egui::Context, fut: F) -> Self
    where
        F: Future<Output = Result<T, String>> + Send + 'static,
    {
        let slot = Arc::new(Mutex::new(None));
        let s2 = slot.clone();
        let ctx = ctx.clone();
        rt.spawn(async move {
            let r = fut.await;
            *s2.lock().unwrap() = Some(r);
            ctx.request_repaint();
        });
        Job { slot }
    }

    fn take(&self) -> Option<Result<T, String>> {
        self.slot.lock().unwrap().take()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Profiles,
    Locations,
    Extensions,
    Browser,
    Logs,
    About,
}

enum Confirm {
    DeleteProfile(String),
    ClearProfileData(String),
    Quit,
}

struct Toast {
    text: String,
    error: bool,
    at: Instant,
}

struct ProxyTest {
    profile_id: String,
    job: Job<GeoInfo>,
}

enum Action {
    Launch(String),
    Stop(String),
    Test(String),
    Duplicate(String),
    AskDelete(String),
    AskClear(String),
    OpenFolder(PathBuf),
    Goto(Page),
    SetLocation(String, Location),
}

pub struct App {
    rt: tokio::runtime::Runtime,
    cfg: AppConfig,
    dirty_at: Option<Instant>,
    page: Page,
    selected: Option<String>,
    proxy_buf: String,
    proxy_buf_for: Option<String>,
    show_secret: bool,
    test: Option<ProxyTest>,
    test_results: HashMap<String, Result<GeoInfo, String>>,
    sessions: SessionManager,
    browsers: Vec<BrowserInstall>,
    scan_job: Option<Job<Vec<BrowserInstall>>>,
    dl_progress: Option<Arc<DownloadProgress>>,
    dl_job: Option<Job<BrowserInstall>>,
    store_input: String,
    store_job: Option<Job<ExtensionEntry>>,
    toast: Option<Toast>,
    confirm: Option<Confirm>,
    quit_confirmed: bool,
    logo: Option<egui::TextureHandle>,
    pool_input: String,
    pool_kind: ProxyKind,
    pool_jobs: Vec<(String, Job<locations::CheckResult>)>,
}

pub fn run(rt: tokio::runtime::Runtime) -> eframe::Result<()> {
    let mut vp = egui::ViewportBuilder::default()
        .with_title("MeSaved — Localization & Geo-QA Browser Manager")
        .with_app_id("MeSaved")
        .with_inner_size([1220.0, 800.0])
        .with_min_inner_size([980.0, 640.0]);
    if let Some(icon) = mesaved::icon::window_icon() {
        vp = vp.with_icon(Arc::new(icon));
    }
    let options = eframe::NativeOptions { viewport: vp, centered: true, ..Default::default() };
    eframe::run_native("MeSaved", options, Box::new(|cc| Ok(Box::new(App::new(cc, rt)))))
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>, rt: tokio::runtime::Runtime) -> Self {
        let ctx = cc.egui_ctx.clone();
        apply_theme(&ctx);
        let cfg = AppConfig::load();
        let sessions = SessionManager::new(rt.handle().clone());
        let c2 = ctx.clone();
        sessions.set_repaint(move || c2.request_repaint());
        let logo = image::load_from_memory_with_format(mesaved::icon::PNG_256, image::ImageFormat::Png).ok().map(|img| {
            let img = img.into_rgba8();
            let size = [img.width() as usize, img.height() as usize];
            ctx.load_texture("mesaved-logo", egui::ColorImage::from_rgba_unmultiplied(size, img.as_raw()), egui::TextureOptions::LINEAR)
        });
        let selected = cfg.profiles.first().map(|p| p.id.clone());
        let mut app = App {
            scan_job: None,
            rt,
            cfg,
            dirty_at: None,
            page: Page::Profiles,
            selected,
            proxy_buf: String::new(),
            proxy_buf_for: None,
            show_secret: false,
            test: None,
            test_results: HashMap::new(),
            sessions,
            browsers: Vec::new(),
            dl_progress: None,
            dl_job: None,
            store_input: String::new(),
            store_job: None,
            toast: None,
            confirm: None,
            quit_confirmed: false,
            logo,
            pool_input: String::new(),
            pool_kind: ProxyKind::Http,
            pool_jobs: Vec::new(),
        };
        app.rescan_browsers(&ctx);
        app
    }

    // ----------------------------------------------------------------- state

    fn mark_dirty(&mut self) {
        self.dirty_at.get_or_insert_with(Instant::now);
    }

    fn save_now(&mut self) {
        if let Err(e) = self.cfg.save() {
            log::error!("cannot save configuration: {e}");
            self.notify(format!("Cannot save settings: {e}"), true);
        }
        self.dirty_at = None;
    }

    fn notify(&mut self, text: impl Into<String>, error: bool) {
        let text = text.into();
        if error {
            log::warn!("{text}");
        }
        self.toast = Some(Toast { text, error, at: Instant::now() });
    }

    fn rescan_browsers(&mut self, ctx: &egui::Context) {
        let handle = self.rt.handle().clone();
        self.scan_job = Some(Job::spawn(&handle, ctx, async {
            tokio::task::spawn_blocking(browser::detect).await.map_err(|e| e.to_string())
        }));
    }

    fn current_browser(&self) -> Option<BrowserInstall> {
        if let Some(p) = &self.cfg.settings.browser_path {
            return BrowserInstall::from_path(p);
        }
        self.browsers.first().cloned()
    }

    fn selected_index(&self) -> Option<usize> {
        let id = self.selected.as_ref()?;
        self.cfg.profiles.iter().position(|p| &p.id == id)
    }

    fn poll_jobs(&mut self, ctx: &egui::Context) {
        if let Some(r) = self.scan_job.as_ref().and_then(Job::take) {
            self.scan_job = None;
            match r {
                Ok(list) => {
                    log::info!("detected {} Chromium-family browser(s)", list.len());
                    self.browsers = list;
                }
                Err(e) => self.notify(format!("Browser scan failed: {e}"), true),
            }
        }
        if let Some(r) = self.dl_job.as_ref().and_then(Job::take) {
            self.dl_job = None;
            match r {
                Ok(b) => {
                    self.notify(format!("Installed {} — now the default runtime", b.describe()), false);
                    self.cfg.settings.browser_path = None;
                    self.mark_dirty();
                    self.rescan_browsers(ctx);
                }
                Err(e) => self.notify(format!("Portable Chromium download failed: {e}"), true),
            }
        }
        if let Some(r) = self.store_job.as_ref().and_then(Job::take) {
            self.store_job = None;
            match r {
                Ok(entry) => {
                    self.cfg.extensions.retain(|e| e.store_id.is_none() || e.store_id != entry.store_id);
                    self.notify(format!("Installed extension “{}” {}", entry.name, entry.version), false);
                    let new_id = entry.id.clone();
                    self.cfg.extensions.push(entry);
                    if let Some(i) = self.selected_index() {
                        self.cfg.profiles[i].extensions.push(new_id);
                    }
                    self.store_input.clear();
                    self.mark_dirty();
                }
                Err(e) => self.notify(format!("Web Store install failed: {e}"), true),
            }
        }
        if let Some(t) = &self.test {
            if let Some(r) = t.job.take() {
                let pid = t.profile_id.clone();
                self.test = None;
                if let Ok(g) = &r {
                    if let Some(p) = self.cfg.profile_mut(&pid) {
                        p.last_geo = Some(g.clone());
                    }
                    self.mark_dirty();
                }
                self.test_results.insert(pid, r);
            }
        }
        // Location pool checks.
        let mut finished = Vec::new();
        self.pool_jobs.retain(|(_, job)| match job.take() {
            Some(r) => {
                finished.push(r);
                false
            }
            None => true,
        });
        if !finished.is_empty() {
            for r in finished {
                match r {
                    Ok(res) => locations::apply(&mut self.cfg.proxy_pool, res),
                    Err(e) => log::warn!("pool check task failed: {e}"),
                }
            }
            self.mark_dirty();
            if self.pool_jobs.is_empty() {
                let ok = self.cfg.proxy_pool.iter().filter(|p| p.is_healthy()).count();
                let n = locations::countries(&self.cfg.proxy_pool).len();
                self.notify(format!("Location pool checked: {ok} working proxy(s) in {n} country(s)"), false);
            }
        }
        // Persist GeoIP results discovered during launches.
        let mut changed = false;
        for p in &mut self.cfg.profiles {
            if let Some(st) = self.sessions.get(&p.id) {
                if st.geo.is_some() && st.geo != p.last_geo {
                    p.last_geo = st.geo.clone();
                    changed = true;
                }
            }
        }
        if changed {
            self.mark_dirty();
        }
    }

    fn handle_action(&mut self, a: Action, ctx: &egui::Context) {
        match a {
            Action::Launch(id) => self.launch(&id),
            Action::Stop(id) => self.sessions.stop(&id),
            Action::Test(id) => {
                let Some(p) = self.cfg.profile(&id) else { return };
                let route = match p.proxy() {
                    Ok(Some(px)) => Route::Upstream(px),
                    Ok(None) => Route::Direct,
                    Err(e) => {
                        self.notify(format!("Invalid proxy: {e}"), true);
                        return;
                    }
                };
                let handle = self.rt.handle().clone();
                self.test_results.remove(&id);
                self.test = Some(ProxyTest { profile_id: id, job: Job::spawn(&handle, ctx, async move { geoip::lookup(&route).await }) });
            }
            Action::Duplicate(id) => {
                if let Some(src) = self.cfg.profile(&id).cloned() {
                    let mut p = src.clone();
                    p.id = config::new_id();
                    p.name = format!("{} (copy)", src.name);
                    p.created_at = now_unix();
                    p.last_launched_at = None;
                    self.selected = Some(p.id.clone());
                    self.cfg.profiles.push(p);
                    self.mark_dirty();
                }
            }
            Action::AskDelete(id) => self.confirm = Some(Confirm::DeleteProfile(id)),
            Action::AskClear(id) => self.confirm = Some(Confirm::ClearProfileData(id)),
            Action::OpenFolder(p) => open_path(&p),
            Action::Goto(page) => self.page = page,
            Action::SetLocation(id, loc) => {
                if let Some(p) = self.cfg.profile_mut(&id) {
                    if p.location != loc {
                        p.location = loc;
                        self.test_results.remove(&id);
                        self.mark_dirty();
                    }
                }
            }
        }
    }

    /// Check one pool proxy (or all enabled ones) in the background.
    fn check_pool(&mut self, only: Option<&str>, ctx: &egui::Context) {
        let handle = self.rt.handle().clone();
        let targets: Vec<(String, ProxyConfig)> = self
            .cfg
            .proxy_pool
            .iter()
            .filter(|p| only.map_or(p.enabled, |id| p.id == id))
            .filter(|p| !self.pool_jobs.iter().any(|(id, _)| id == &p.id))
            .filter_map(|p| p.proxy().ok().map(|px| (p.id.clone(), px)))
            .collect();
        for (id, px) in targets {
            let job_id = id.clone();
            self.pool_jobs.push((id, Job::spawn(&handle, ctx, async move { Ok(locations::check(job_id, px).await) })));
        }
    }

    fn launch(&mut self, id: &str) {
        let Some(browser) = self.current_browser() else {
            self.notify("No Chromium found. Download the portable Chromium runtime on the Browser page.", true);
            self.page = Page::Browser;
            return;
        };
        let Some(profile) = self.cfg.profile(id).cloned() else { return };
        let candidates = match profile.proxy().map_err(|e| format!("Invalid proxy: {e}")).and_then(|own| locations::candidates(&self.cfg.proxy_pool, &profile.location, own)) {
            Ok(c) => c,
            Err(e) => {
                self.notify(e, true);
                return;
            }
        };
        if !profile.auto_region && locale::normalize_locale(&profile.manual_region.locale).is_none() {
            self.notify("Manual locale is invalid (expected e.g. tr-TR)", true);
            return;
        }
        let extension_dirs = profile.extensions.iter().filter_map(|eid| self.cfg.extension(eid).map(|e| e.path.clone())).collect();
        if let Some(p) = self.cfg.profile_mut(id) {
            p.last_launched_at = Some(now_unix());
        }
        self.save_now();
        if let Err(e) = self.sessions.launch(LaunchRequest { profile, candidates, browser, extension_dirs }) {
            self.notify(e, true);
        }
    }

    // -------------------------------------------------------------- chrome

    fn header(&mut self, ui: &mut egui::Ui) {
        ui.horizontal_centered(|ui| {
            if let Some(logo) = &self.logo {
                ui.add(egui::Image::new((logo.id(), Vec2::splat(34.0))));
            }
            ui.add_space(4.0);
            ui.vertical(|ui| {
                ui.add_space(2.0);
                ui.label(RichText::new("MeSaved").size(19.0).strong().color(TEXT));
                ui.label(RichText::new("Localization & Geo-QA Browser Manager").size(11.5).color(WEAK));
            });
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let active = self.sessions.active_count();
                chip(ui, &format!("{active} active session{}", if active == 1 { "" } else { "s" }), if active > 0 { EMERALD } else { IDLE });
                match self.current_browser() {
                    Some(b) => chip(ui, &b.describe(), if b.kind.is_branded_chrome() { WARN } else { ACCENT }),
                    None if self.scan_job.is_some() => chip(ui, "Scanning for Chromium…", IDLE),
                    None => chip(ui, "No Chromium runtime", DANGER),
                }
            });
        });
    }

    fn nav(&mut self, ui: &mut egui::Ui) {
        ui.add_space(10.0);
        for (page, icon, label) in [
            (Page::Profiles, "👤", "Profiles"),
            (Page::Locations, "🌍", "Locations"),
            (Page::Extensions, "🔌", "Extensions"),
            (Page::Browser, "🌐", "Browser runtime"),
            (Page::Logs, "📜", "Logs"),
            (Page::About, "ℹ", "About"),
        ] {
            let selected = self.page == page;
            let (rect, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 38.0), Sense::click());
            let fill = if selected {
                CARD_SEL
            } else if resp.hovered() {
                CARD_HOVER
            } else {
                Color32::TRANSPARENT
            };
            ui.painter().rect_filled(rect.shrink2(Vec2::new(6.0, 2.0)), CornerRadius::same(6), fill);
            if selected {
                let bar = egui::Rect::from_min_size(rect.left_top() + Vec2::new(6.0, 11.0), Vec2::new(3.0, 16.0));
                ui.painter().rect_filled(bar, CornerRadius::same(2), ACCENT);
            }
            ui.painter().text(
                rect.left_center() + Vec2::new(20.0, 0.0),
                egui::Align2::LEFT_CENTER,
                format!("{icon}   {label}"),
                FontId::proportional(14.0),
                if selected { TEXT } else { Color32::from_rgb(0xc8, 0xc8, 0xc8) },
            );
            if resp.clicked() {
                self.page = page;
            }
        }
        ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
            ui.add_space(10.0);
            ui.label(RichText::new(format!("   v{}", env!("CARGO_PKG_VERSION"))).size(11.0).color(WEAK));
        });
    }

    fn status_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal_centered(|ui| {
            ui.label(RichText::new(format!("Data: {}", config::home_dir().display())).size(11.0).color(WEAK));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let msg = if self.dirty_at.is_some() { "Saving…" } else { "All changes saved" };
                ui.label(RichText::new(msg).size(11.0).color(WEAK));
            });
        });
    }

    // ------------------------------------------------------------- profiles

    fn page_profiles(&mut self, ui: &mut egui::Ui) {
        let mut actions = Vec::new();
        egui::Panel::left("profile_list")
            .exact_size(290.0)
            .resizable(false)
            .frame(Frame::NONE.inner_margin(Margin { left: 0, right: 14, top: 0, bottom: 0 }))
            .show(ui, |ui| self.profile_list(ui));
        egui::CentralPanel::no_frame().show(ui, |ui| {
            if let Some(i) = self.selected_index() {
                self.profile_editor(ui, i, &mut actions);
            } else {
                ui.centered_and_justified(|ui| ui.label(RichText::new("Create a profile to get started").color(WEAK)));
            }
        });
        let ctx = ui.ctx().clone();
        for a in actions {
            self.handle_action(a, &ctx);
        }
    }

    fn profile_list(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label(RichText::new("Profiles").size(20.0).strong());
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if accent_button(ui, "+  New", ACCENT).clicked() {
                    let p = Profile::new(&format!("Profile {}", self.cfg.profiles.len() + 1));
                    self.selected = Some(p.id.clone());
                    self.cfg.profiles.push(p);
                    self.mark_dirty();
                }
            });
        });
        ui.add_space(8.0);
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            let mut clicked = None;
            for p in &self.cfg.profiles {
                let sel = self.selected.as_deref() == Some(&p.id);
                let st = self.sessions.get(&p.id);
                let (dot, _) = phase_color(st.as_ref());
                let resp = Frame::NONE
                    .fill(if sel { CARD_SEL } else { CARD })
                    .stroke(Stroke::new(1.0, if sel { ACCENT.gamma_multiply(0.6) } else { BORDER }))
                    .corner_radius(8)
                    .inner_margin(Margin::symmetric(12, 10))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            status_dot(ui, dot);
                            ui.label(RichText::new(&p.name).strong().color(TEXT));
                        });
                        let proxy = match (&p.location, p.proxy()) {
                            (Location::Custom, Ok(Some(px))) => px.display_redacted(),
                            (Location::Custom, Ok(None)) => "Direct connection".into(),
                            (Location::Custom, Err(_)) => "⚠ invalid proxy".into(),
                            (loc, _) => format!("Location: {}", locations::describe(&self.cfg.proxy_pool, loc)),
                        };
                        ui.label(RichText::new(proxy).size(11.5).color(WEAK));
                        let region = match (&p.last_geo, p.auto_region) {
                            (Some(g), true) => format!("🌐 {} · {} · {}", g.country_code, g.timezone, g.locale),
                            (_, false) => format!("📍 manual · {} · {}", p.manual_region.timezone, p.manual_region.locale),
                            (None, true) => "🌐 region detected at launch".into(),
                        };
                        ui.label(RichText::new(region).size(11.5).color(WEAK));
                    })
                    .response
                    .interact(Sense::click());
                if resp.clicked() {
                    clicked = Some(p.id.clone());
                }
                ui.add_space(6.0);
            }
            if let Some(id) = clicked {
                self.selected = Some(id);
            }
        });
    }

    fn profile_editor(&mut self, ui: &mut egui::Ui, idx: usize, actions: &mut Vec<Action>) {
        let id = self.cfg.profiles[idx].id.clone();
        if self.proxy_buf_for.as_deref() != Some(&id) {
            self.proxy_buf = self.cfg.profiles[idx].proxy_string();
            self.proxy_buf_for = Some(id.clone());
            self.show_secret = false;
        }
        let state = self.sessions.get(&id);
        let active = state.as_ref().is_some_and(|s| s.phase.is_active());
        let mut dirty = false;

        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            // Title row
            ui.horizontal(|ui| {
                let p = &mut self.cfg.profiles[idx];
                let r = ui.add(
                    egui::TextEdit::singleline(&mut p.name)
                        .font(FontId::proportional(20.0))
                        .frame(egui::Frame::NONE)
                        .desired_width(ui.available_width() - 220.0),
                );
                dirty |= r.changed();
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let (c, label) = phase_color(state.as_ref());
                    chip(ui, &label, c);
                });
            });
            ui.add_space(10.0);

            // Session card (launch / stop)
            self.session_card(ui, &id, state.as_ref(), actions);
            ui.add_space(12.0);

            // Location card (Firefox-VPN-style picker over the proxy pool)
            self.location_card(ui, idx, active, actions);
            ui.add_space(12.0);

            // Proxy card (only used by the "Custom proxy" location)
            let custom = self.cfg.profiles[idx].location == Location::Custom;
            if !custom {
                card(ui, |ui| {
                    section_title(ui, "Proxy", "Chosen automatically from the location pool at launch.");
                    let label = locations::describe(&self.cfg.proxy_pool, &self.cfg.profiles[idx].location);
                    let own = self.cfg.profiles[idx].proxy().unwrap_or(None);
                    match locations::candidates(&self.cfg.proxy_pool, &self.cfg.profiles[idx].location, own) {
                        Ok(c) => {
                            ui.label(RichText::new(format!("✔ {label}: {}", c[0].label)).color(EMERALD));
                            if c.len() > 1 {
                                ui.label(RichText::new(format!("{} more proxy(s) as automatic failover", c.len() - 1)).size(11.5).color(WEAK));
                            }
                        }
                        Err(e) => {
                            ui.label(RichText::new(format!("✖ {e}")).color(DANGER));
                        }
                    }
                });
            }
            if custom {
            card(ui, |ui| {
                section_title(ui, "Proxy", "Chromium connects to a private loopback relay; credentials never reach the browser.");
                let p = &mut self.cfg.profiles[idx];
                egui::Grid::new("proxy_grid").num_columns(2).spacing([14.0, 10.0]).show(ui, |ui| {
                    ui.label(RichText::new("Proxy").color(WEAK));
                    ui.horizontal(|ui| {
                        let has_creds = self.proxy_buf.matches(':').count() >= 3 || self.proxy_buf.contains('@');
                        let edit = egui::TextEdit::singleline(&mut self.proxy_buf)
                            .hint_text("host:port  ·  host:port:user:pass  ·  socks5://user:pass@host:port  (empty = direct)")
                            .password(has_creds && !self.show_secret)
                            .desired_width((ui.available_width() - 48.0).max(200.0))
                            .interactive(!active);
                        if ui.add(edit).changed() {
                            p.set_proxy_string(&self.proxy_buf);
                            dirty = true;
                        }
                        let eye = if self.show_secret { "🙈" } else { "👁" };
                        if ui.add(egui::Button::new(eye).min_size(Vec2::new(36.0, 28.0))).on_hover_text("Show / hide credentials").clicked() {
                            self.show_secret = !self.show_secret;
                        }
                    });
                    ui.end_row();

                    ui.label(RichText::new("Scheme if omitted").color(WEAK));
                    ui.horizontal(|ui| {
                        for k in ProxyKind::ALL {
                            if ui.add_enabled(!active, egui::RadioButton::new(p.proxy_default_kind == k, k.label())).clicked() {
                                p.proxy_default_kind = k;
                                dirty = true;
                            }
                        }
                    });
                    ui.end_row();

                    ui.label(RichText::new("Parsed").color(WEAK));
                    match ProxyConfig::parse(&self.proxy_buf, p.proxy_default_kind) {
                        _ if self.proxy_buf.trim().is_empty() => {
                            ui.label(RichText::new("Direct connection — no relay, no DNS lock (host network is visible)").color(WARN));
                        }
                        Ok(px) => {
                            ui.label(RichText::new(format!("✔ {}{}", px.display_redacted(), if px.has_auth() { "  · authenticated" } else { "" })).color(EMERALD));
                        }
                        Err(e) => {
                            ui.label(RichText::new(format!("✖ {e}")).color(DANGER));
                        }
                    }
                    ui.end_row();
                });
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    let testing = self.test.as_ref().is_some_and(|t| t.profile_id == id);
                    let valid = p.proxy().is_ok();
                    if ui.add_enabled(!testing && valid, egui::Button::new("🔎  Test proxy & detect region")).clicked() {
                        actions.push(Action::Test(id.clone()));
                    }
                    if testing {
                        ui.spinner();
                        ui.label(RichText::new("Querying ipwho.is through the proxy…").color(WEAK));
                    }
                });
            });
            }
            ui.add_space(12.0);

            // Region card
            card(ui, |ui| {
                section_title(ui, "Region & environment sync", "Timezone, language and geolocation follow the proxy's exit IP.");
                let testing = self.test.as_ref().is_some_and(|t| t.profile_id == id);
                let test_result = self.test_results.get(&id).cloned();
                let p = &mut self.cfg.profiles[idx];
                if ui.add_enabled(!active, egui::Checkbox::new(&mut p.auto_region, "Auto-sync from proxy GeoIP (recommended)")).changed() {
                    dirty = true;
                }
                if ui
                    .add_enabled(!active, egui::Checkbox::new(&mut p.strict_proxy_only, "Strict proxy-only mode"))
                    .on_hover_text(
                        "On (recommended): the browser is not opened unless the proxy answers the pre-launch check. Off: it opens \
                         anyway and pages show proxy errors until the proxy works. Either way the browser can only reach the network \
                         through the proxy: there is no direct fallback, and pages cannot reach this computer or your local network.",
                    )
                    .changed()
                {
                    dirty = true;
                }
                if ui
                    .add_enabled(!active, egui::Checkbox::new(&mut p.sync_workers, "Sync timezone in Web Workers"))
                    .on_hover_text(
                        "Starts Worker / SharedWorker scripts through a small bootstrap so background threads report the same timezone and \
                         languages as the page. Sites whose Content-Security-Policy forbids blob: workers fall back to native workers \
                         automatically; switch this off if a site's workers misbehave.",
                    )
                    .changed()
                {
                    dirty = true;
                }
                ui.add_space(6.0);
                geo_indicator(ui, testing, test_result.as_ref(), state.as_ref().and_then(|s| s.geo.as_ref()).or(p.last_geo.as_ref()));
                ui.add_space(8.0);
                if !p.auto_region {
                    let r = &mut p.manual_region;
                    egui::Grid::new("manual_region").num_columns(4).spacing([12.0, 8.0]).show(ui, |ui| {
                        ui.label(RichText::new("Timezone").color(WEAK));
                        dirty |= ui.add_sized([220.0, 28.0], egui::TextEdit::singleline(&mut r.timezone).hint_text("Europe/Istanbul")).changed();
                        ui.label(RichText::new("Locale").color(WEAK));
                        let resp = ui.add_sized([110.0, 28.0], egui::TextEdit::singleline(&mut r.locale).hint_text("tr-TR"));
                        if resp.changed() {
                            dirty = true;
                        }
                        if resp.lost_focus() {
                            if let Some(n) = locale::normalize_locale(&r.locale) {
                                r.locale = n;
                            }
                        }
                        ui.end_row();
                        ui.label(RichText::new("Latitude").color(WEAK));
                        dirty |= ui.add(egui::DragValue::new(&mut r.latitude).range(-90.0..=90.0).speed(0.01).max_decimals(5)).changed();
                        ui.label(RichText::new("Longitude").color(WEAK));
                        dirty |= ui.add(egui::DragValue::new(&mut r.longitude).range(-180.0..=180.0).speed(0.01).max_decimals(5)).changed();
                        ui.end_row();
                        ui.label(RichText::new("Accuracy (m)").color(WEAK));
                        dirty |= ui.add(egui::DragValue::new(&mut r.accuracy).range(5.0..=5000.0).speed(1.0)).changed();
                        ui.end_row();
                    });
                    if let Some(g) = p.last_geo.clone() {
                        if ui.button("⤵  Use last detected values").clicked() {
                            p.manual_region = region_from_geo(&g);
                            dirty = true;
                        }
                    }
                }
                let eff = if p.auto_region { p.last_geo.as_ref().map(region_from_geo) } else { Some(p.manual_region.clone()) };
                ui.add_space(4.0);
                let text = match eff {
                    Some(r) => format!(
                        "Browser environment: TZ {} · --lang {} · Accept-Language {} · geolocation {:.4}, {:.4}",
                        r.timezone,
                        r.locale,
                        locale::accept_language_header(&r.locale),
                        r.latitude,
                        r.longitude
                    ),
                    None => "Browser environment: resolved from the proxy's exit IP at launch".into(),
                };
                ui.label(RichText::new(text).size(11.5).color(WEAK));
            });
            ui.add_space(12.0);

            // Extensions card
            card(ui, |ui| {
                section_title(ui, "Extensions", "Loaded with --load-extension into this profile only.");
                ui.horizontal(|ui| {
                    status_dot(ui, EMERALD);
                    ui.label(RichText::new("MeSaved Environment Helper (built-in MV3)").strong());
                    ui.label(RichText::new("WebRTC disable_non_proxied_udp · timezone · geolocation").size(11.5).color(WEAK));
                });
                if self.cfg.extensions.is_empty() {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("No library extensions yet.").color(WEAK));
                        if ui.link("Add from Chrome Web Store or an unpacked folder…").clicked() {
                            actions.push(Action::Goto(Page::Extensions));
                        }
                    });
                }
                let lib: Vec<(String, String, String, bool)> = self
                    .cfg
                    .extensions
                    .iter()
                    .map(|e| (e.id.clone(), e.name.clone(), e.version.clone(), e.path.join("manifest.json").is_file()))
                    .collect();
                let p = &mut self.cfg.profiles[idx];
                for (eid, name, version, ok) in lib {
                    let mut on = p.extensions.contains(&eid);
                    ui.horizontal(|ui| {
                        if ui.add_enabled(!active, egui::Checkbox::new(&mut on, format!("{name}  {version}"))).changed() {
                            if on {
                                p.extensions.push(eid.clone());
                            } else {
                                p.extensions.retain(|x| x != &eid);
                            }
                            dirty = true;
                        }
                        if !ok {
                            ui.label(RichText::new("folder missing").color(DANGER).size(11.5));
                        }
                    });
                }
            });
            ui.add_space(12.0);

            // Start page & notes
            card(ui, |ui| {
                section_title(ui, "Start page & notes", "");
                let p = &mut self.cfg.profiles[idx];
                egui::Grid::new("misc_grid").num_columns(2).spacing([14.0, 10.0]).show(ui, |ui| {
                    ui.label(RichText::new("Start URL").color(WEAK));
                    dirty |= ui
                        .add(egui::TextEdit::singleline(&mut p.start_url).hint_text("https://www.example.com/tr-tr/").desired_width(f32::INFINITY))
                        .changed();
                    ui.end_row();
                    ui.label(RichText::new("Notes").color(WEAK));
                    dirty |= ui.add(egui::TextEdit::multiline(&mut p.notes).desired_rows(2).desired_width(f32::INFINITY)).changed();
                    ui.end_row();
                });
            });
            ui.add_space(12.0);

            // Management row
            ui.horizontal(|ui| {
                let p = &self.cfg.profiles[idx];
                if ui.button("📂  Open profile folder").clicked() {
                    actions.push(Action::OpenFolder(p.user_data_dir()));
                }
                if ui.button("📋  Duplicate").clicked() {
                    actions.push(Action::Duplicate(id.clone()));
                }
                if ui.add_enabled(!active, egui::Button::new("♻  Clear browsing data")).clicked() {
                    actions.push(Action::AskClear(id.clone()));
                }
                if ui.add_enabled(!active, egui::Button::new(RichText::new("🗑  Delete profile").color(DANGER))).clicked() {
                    actions.push(Action::AskDelete(id.clone()));
                }
            });
            ui.add_space(20.0);
        });
        if dirty {
            self.mark_dirty();
        }
    }

    /// Firefox-VPN-style location picker: Recommended, one row per country
    /// reachable through the pool, or the profile's own proxy.
    fn location_card(&self, ui: &mut egui::Ui, idx: usize, active: bool, actions: &mut Vec<Action>) {
        let p = &self.cfg.profiles[idx];
        let id = p.id.clone();
        let countries = locations::countries(&self.cfg.proxy_pool);
        let healthy = self.cfg.proxy_pool.iter().filter(|x| x.is_healthy()).count();
        card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.label(RichText::new("Location").size(15.0).strong().color(TEXT));
                    ui.label(RichText::new("Choose where this profile's traffic exits. Region settings follow the exit automatically.").size(11.5).color(WEAK));
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.link("Manage locations…").clicked() {
                        actions.push(Action::Goto(Page::Locations));
                    }
                });
            });
            ui.add_space(8.0);
            let enabled = !active;
            let best = self.cfg.proxy_pool.iter().filter(|x| x.is_healthy()).filter_map(|x| x.latency_ms).min();
            let rec_sub = if healthy == 0 {
                "Finds the fastest location — add proxies on the Locations page first".to_string()
            } else {
                "Finds the fastest location".to_string()
            };
            let rec_right = best.map(|ms| format!("{healthy} working · best {ms} ms")).unwrap_or_default();
            if pick_row(ui, p.location == Location::Recommended, enabled, Some("⚡"), "Recommended", &rec_sub, &rec_right) {
                actions.push(Action::SetLocation(id.clone(), Location::Recommended));
            }
            for c in &countries {
                let selected = matches!(&p.location, Location::Country(code) if code.eq_ignore_ascii_case(&c.code));
                let mut right = format!("{} prox{}", c.count, if c.count == 1 { "y" } else { "ies" });
                if let Some(ms) = c.best_latency_ms {
                    right.push_str(&format!(" · {ms} ms"));
                }
                if !c.has_clean {
                    right.push_str(" · datacenter");
                }
                if pick_row(ui, selected, enabled, Some(&c.code), &c.name, "", &right) {
                    actions.push(Action::SetLocation(id.clone(), Location::Country(c.code.clone())));
                }
            }
            // A saved country that currently has no working proxy stays visible.
            if let Location::Country(code) = &p.location {
                if !countries.iter().any(|c| c.code.eq_ignore_ascii_case(code)) {
                    pick_row(ui, true, false, Some(code), code, "No working proxy for this location right now — re-check the pool", "");
                }
            }
            if let Location::Proxy(pid) = &p.location {
                let label = locations::describe(&self.cfg.proxy_pool, &Location::Proxy(pid.clone()));
                pick_row(ui, true, false, None, &label, "Pinned pool proxy", "");
            }
            let own = p.proxy().ok().flatten().map(|x| x.display_redacted()).unwrap_or_else(|| "direct connection".into());
            if pick_row(ui, p.location == Location::Custom, enabled, None, "Custom proxy", "Use the proxy entered below for this profile only", &own) {
                actions.push(Action::SetLocation(id.clone(), Location::Custom));
            }
        });
    }

    // ------------------------------------------------------------ locations

    fn page_locations(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        ui.label(RichText::new("Locations").size(20.0).strong());
        ui.label(
            RichText::new("A shared pool of proxies, grouped by the country each one exits in. Profiles pick a country (or “Recommended”) instead of a single proxy.")
                .color(WEAK),
        );
        ui.add_space(12.0);

        // Add proxies
        card(ui, |ui| {
            section_title(ui, "Add proxies", "One per line: host:port · host:port:user:pass · user:pass@host:port · http:// · https:// · socks5:// URLs. Stored encrypted (DPAPI).");
            ui.add(
                egui::TextEdit::multiline(&mut self.pool_input)
                    .desired_rows(3)
                    .desired_width(f32::INFINITY)
                    .font(TextStyle::Monospace)
                    .hint_text("user:pass@203.0.113.10:50100\nsocks5://user:pass@203.0.113.10:50101"),
            );
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("Scheme if omitted").color(WEAK));
                for k in ProxyKind::ALL {
                    if ui.radio(self.pool_kind == k, k.label()).clicked() {
                        self.pool_kind = k;
                    }
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.add_enabled(!self.pool_input.trim().is_empty(), egui::Button::new("➕  Add to pool & check")).clicked() {
                        let (new, errors) = locations::parse_bulk(&self.pool_input, self.pool_kind);
                        let existing: Vec<String> = self.cfg.proxy_pool.iter().map(|p| p.proxy_string()).collect();
                        let mut added = 0;
                        for p in new {
                            if !existing.contains(&p.proxy_string()) {
                                self.cfg.proxy_pool.push(p);
                                added += 1;
                            }
                        }
                        if errors.is_empty() {
                            self.pool_input.clear();
                            self.notify(format!("Added {added} proxy(s) — checking exit locations…"), false);
                        } else {
                            self.notify(format!("Added {added}; could not parse {}", errors.join("; ")), true);
                        }
                        self.mark_dirty();
                        // Check everything that has never been checked.
                        let fresh: Vec<String> = self.cfg.proxy_pool.iter().filter(|p| p.last_checked.is_none()).map(|p| p.id.clone()).collect();
                        for id in fresh {
                            self.check_pool(Some(&id), &ctx);
                        }
                    }
                });
            });
        });
        ui.add_space(12.0);

        // Countries overview
        let countries = locations::countries(&self.cfg.proxy_pool);
        if !countries.is_empty() {
            card(ui, |ui| {
                section_title(ui, "Available locations", "");
                ui.horizontal_wrapped(|ui| {
                    for c in &countries {
                        let ms = c.best_latency_ms.map(|m| format!(" · {m} ms")).unwrap_or_default();
                        chip(ui, &format!("{}  {} ({}){ms}", c.code, c.name, c.count), if c.has_clean { EMERALD } else { WARN });
                    }
                });
            });
            ui.add_space(12.0);
        }

        // Pool
        let mut remove: Option<String> = None;
        let mut check: Option<Option<String>> = None;
        let mut dirty = false;
        card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Proxy pool").size(15.0).strong());
                ui.label(RichText::new(format!("{} proxy(s)", self.cfg.proxy_pool.len())).color(WEAK));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let busy = !self.pool_jobs.is_empty();
                    if ui.add_enabled(!busy && !self.cfg.proxy_pool.is_empty(), egui::Button::new("↻  Check all")).clicked() {
                        check = Some(None);
                    }
                    if busy {
                        ui.spinner();
                        ui.label(RichText::new(format!("checking {}…", self.pool_jobs.len())).color(WEAK));
                    }
                });
            });
            ui.add_space(8.0);
            if self.cfg.proxy_pool.is_empty() {
                ui.label(RichText::new("No proxies yet. Paste some above; each one is tested through itself to find its exit country, ISP and latency.").color(WEAK));
            }
            let checking: Vec<String> = self.pool_jobs.iter().map(|(id, _)| id.clone()).collect();
            for p in &mut self.cfg.proxy_pool {
                let busy = checking.contains(&p.id);
                Frame::NONE.fill(INPUT).corner_radius(8).inner_margin(Margin::symmetric(12, 8)).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        if ui.checkbox(&mut p.enabled, "").on_hover_text("Use this proxy for Recommended / country locations").changed() {
                            dirty = true;
                        }
                        ui.vertical(|ui| {
                            ui.horizontal(|ui| {
                                match (&p.last_geo, &p.last_error) {
                                    (_, Some(_)) => chip(ui, "Unreachable", DANGER),
                                    (Some(g), None) => {
                                        let place = [g.city.as_str(), g.country.as_str()].iter().filter(|s| !s.is_empty()).cloned().collect::<Vec<_>>().join(", ");
                                        ui.label(RichText::new(format!("{}  {place}", g.country_code)).strong());
                                        let (c, label) = class_style(g);
                                        chip(ui, &label, c);
                                        if let Some(ms) = p.latency_ms {
                                            ui.label(RichText::new(format!("{ms} ms")).color(if ms < 400 { EMERALD } else { WARN }));
                                        }
                                    }
                                    (None, None) => chip(ui, if busy { "Checking…" } else { "Not checked" }, IDLE),
                                }
                                if busy {
                                    ui.spinner();
                                }
                            });
                            let mut detail = p.display();
                            if let Some(g) = p.last_geo.as_ref().filter(|_| p.last_error.is_none()) {
                                detail.push_str(&format!("  ·  exit {}", g.ip));
                                let owner = network_owner(g);
                                if !owner.is_empty() {
                                    detail.push_str(&format!("  ·  {owner}"));
                                }
                                detail.push_str(&format!("  ·  {}", g.timezone));
                            }
                            ui.label(RichText::new(detail).size(11.5).color(WEAK));
                            if let Some(e) = &p.last_error {
                                ui.label(RichText::new(e).size(11.5).color(DANGER));
                            }
                        });
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui.button("🗑").on_hover_text("Remove from pool").clicked() {
                                remove = Some(p.id.clone());
                            }
                            if ui.add_enabled(!busy, egui::Button::new("↻")).on_hover_text("Check this proxy").clicked() {
                                check = Some(Some(p.id.clone()));
                            }
                        });
                    });
                });
                ui.add_space(6.0);
            }
        });
        if let Some(id) = remove {
            self.cfg.proxy_pool.retain(|p| p.id != id);
            dirty = true;
        }
        if dirty {
            self.mark_dirty();
        }
        if let Some(target) = check {
            self.check_pool(target.as_deref(), &ctx);
        }
        ui.add_space(20.0);
    }

    fn session_card(&self, ui: &mut egui::Ui, id: &str, state: Option<&SessionState>, actions: &mut Vec<Action>) {
        card(ui, |ui| {
            ui.horizontal(|ui| {
                let active = state.is_some_and(|s| s.phase.is_active());
                let running = state.is_some_and(|s| s.phase == Phase::Running);
                if running {
                    if accent_button(ui, "■  Stop browser", DANGER).clicked() {
                        actions.push(Action::Stop(id.to_string()));
                    }
                } else {
                    let resp = ui.add_enabled(
                        !active,
                        egui::Button::new(RichText::new("▶  Launch Browser").size(16.0).strong().color(Color32::from_rgb(0x05, 0x16, 0x1b)))
                            .fill(ACCENT)
                            .corner_radius(7)
                            .min_size(Vec2::new(200.0, 40.0)),
                    );
                    if resp.clicked() {
                        actions.push(Action::Launch(id.to_string()));
                    }
                }
                ui.add_space(10.0);
                ui.vertical(|ui| match state {
                    None => {
                        ui.label(RichText::new("Ready").strong());
                        ui.label(RichText::new("Relay  ›  GeoIP check  ›  isolated Chromium with region sync").size(11.5).color(WEAK));
                    }
                    Some(s) => {
                        let (c, label) = phase_color(Some(s));
                        let detail = match &s.phase {
                            Phase::Starting(m) => m.clone(),
                            Phase::Running => format!(
                                "pid {} · up {}",
                                s.pid.map(|p| p.to_string()).unwrap_or_default(),
                                s.started_at.map(|t| fmt_duration(t.elapsed())).unwrap_or_default()
                            ),
                            Phase::Stopping => "Closing browser…".into(),
                            Phase::Exited(m) | Phase::Failed(m) => m.clone(),
                        };
                        ui.horizontal(|ui| {
                            if matches!(s.phase, Phase::Starting(_) | Phase::Stopping) {
                                ui.spinner();
                            }
                            ui.label(RichText::new(label).strong().color(c));
                        });
                        ui.label(RichText::new(detail).size(12.0).color(if matches!(s.phase, Phase::Failed(_)) { DANGER } else { WEAK }));
                        if let Some(relay) = s.relay {
                            let traffic = s
                                .stats
                                .as_ref()
                                .map(|st| {
                                    use std::sync::atomic::Ordering::Relaxed;
                                    format!(
                                        " · ⬆ {} ⬇ {} · {} conns",
                                        fmt_bytes(st.bytes_up.load(Relaxed)),
                                        fmt_bytes(st.bytes_down.load(Relaxed)),
                                        st.active.load(Relaxed)
                                    )
                                })
                                .unwrap_or_default();
                            ui.label(RichText::new(format!("Relay 127.0.0.1:{}  »  {}{traffic}", relay.port(), s.upstream)).size(11.5).color(WEAK));
                        }
                        for w in &s.warnings {
                            ui.label(RichText::new(format!("⚠ {w}")).size(11.5).color(WARN));
                        }
                    }
                });
            });
        });
        if state.is_some_and(|s| s.phase == Phase::Running) {
            ui.ctx().request_repaint_after(Duration::from_secs(1));
        }
    }

    // ----------------------------------------------------------- extensions

    fn page_extensions(&mut self, ui: &mut egui::Ui) {
        ui.label(RichText::new("Extensions").size(20.0).strong());
        ui.label(RichText::new("A shared library; enable entries per profile. Web Store installs keep their original extension id.").color(WEAK));
        ui.add_space(12.0);
        let ctx = ui.ctx().clone();
        card(ui, |ui| {
            section_title(ui, "Install from Chrome Web Store", "Paste a chromewebstore.google.com link or the 32-letter extension id.");
            ui.horizontal(|ui| {
                let busy = self.store_job.is_some();
                ui.add(
                    egui::TextEdit::singleline(&mut self.store_input)
                        .hint_text("https://chromewebstore.google.com/detail/…/cjpalhdlnbpafiamejdnhcphjbkeiagm")
                        .desired_width((ui.available_width() - 200.0).max(240.0)),
                );
                let valid = extensions::parse_store_id(&self.store_input).is_some();
                if ui.add_enabled(valid && !busy, egui::Button::new("⬇  Install")).clicked() {
                    let input = self.store_input.clone();
                    let prod = self.current_browser().and_then(|b| b.version).unwrap_or_else(|| "131.0.6778.86".into());
                    let handle = self.rt.handle().clone();
                    self.store_job = Some(Job::spawn(&handle, &ctx, async move { extensions::install_from_store(&input, &prod).await }));
                }
                if busy {
                    ui.spinner();
                }
            });
            if !self.store_input.trim().is_empty() && extensions::parse_store_id(&self.store_input).is_none() {
                ui.label(RichText::new("No extension id found in this text").color(DANGER).size(11.5));
            }
            ui.label(
                RichText::new("Tip: inside a running Chromium session you can also click “Add to Chrome” on the Web Store; such installs stay in that profile.")
                    .size(11.5)
                    .color(WEAK),
            );
        });
        ui.add_space(12.0);
        card(ui, |ui| {
            section_title(ui, "Custom unpacked extension", "Pick a folder containing manifest.json (referenced in place, so edits apply on next launch).");
            if ui.button("📂  Add unpacked extension folder…").clicked() {
                if let Some(dir) = rfd::FileDialog::new().set_title("Select an unpacked extension folder").pick_folder() {
                    match extensions::add_unpacked(&dir) {
                        Ok(e) => {
                            if self.cfg.extensions.iter().any(|x| x.path == e.path) {
                                self.notify("That folder is already in the library", true);
                            } else {
                                self.notify(format!("Added “{}” {}", e.name, e.version), false);
                                let eid = e.id.clone();
                                self.cfg.extensions.push(e);
                                if let Some(i) = self.selected_index() {
                                    self.cfg.profiles[i].extensions.push(eid);
                                }
                                self.mark_dirty();
                            }
                        }
                        Err(e) => self.notify(e, true),
                    }
                }
            }
        });
        ui.add_space(12.0);
        card(ui, |ui| {
            section_title(ui, "Library", "");
            if self.cfg.extensions.is_empty() {
                ui.label(RichText::new("No extensions yet.").color(WEAK));
            }
            let mut remove = None;
            egui::Grid::new("ext_grid").num_columns(5).striped(true).spacing([16.0, 8.0]).show(ui, |ui| {
                if !self.cfg.extensions.is_empty() {
                    for h in ["Name", "Version", "Source", "Used by", ""] {
                        ui.label(RichText::new(h).color(WEAK).size(11.5));
                    }
                    ui.end_row();
                }
                for e in &self.cfg.extensions {
                    let used = self.cfg.profiles.iter().filter(|p| p.extensions.contains(&e.id)).count();
                    let ok = e.path.join("manifest.json").is_file();
                    ui.label(RichText::new(&e.name).strong()).on_hover_text(e.path.display().to_string());
                    ui.label(&e.version);
                    ui.label(match (e.source, &e.store_id) {
                        (ExtensionSource::WebStore, Some(id)) => format!("Web Store · {}…", &id[..8]),
                        (ExtensionSource::WebStore, None) => "Web Store".into(),
                        (ExtensionSource::Unpacked, _) => {
                            if ok {
                                "Unpacked".into()
                            } else {
                                "Unpacked (missing)".into()
                            }
                        }
                    });
                    ui.label(format!("{used} profile{}", if used == 1 { "" } else { "s" }));
                    ui.horizontal(|ui| {
                        if ui.small_button("📂").on_hover_text("Open folder").clicked() {
                            open_path(&e.path);
                        }
                        if ui.small_button(RichText::new("Remove").color(DANGER)).clicked() {
                            remove = Some(e.id.clone());
                        }
                    });
                    ui.end_row();
                }
            });
            if let Some(id) = remove {
                if let Some(pos) = self.cfg.extensions.iter().position(|e| e.id == id) {
                    let e = self.cfg.extensions.remove(pos);
                    let _ = extensions::remove_files(&e);
                    for p in &mut self.cfg.profiles {
                        p.extensions.retain(|x| x != &id);
                    }
                    self.notify(format!("Removed “{}”", e.name), false);
                    self.mark_dirty();
                }
            }
        });
    }

    // -------------------------------------------------------------- browser

    fn page_browser(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        ui.label(RichText::new("Browser runtime").size(20.0).strong());
        ui.label(RichText::new("Every profile runs in its own --user-data-dir; nothing is shared with your everyday browser.").color(WEAK));
        ui.add_space(12.0);

        let current = self.current_browser();
        card(ui, |ui| {
            section_title(ui, "In use", "");
            match &current {
                Some(b) => {
                    ui.horizontal(|ui| {
                        status_dot(ui, if b.kind.is_branded_chrome() { WARN } else { EMERALD });
                        ui.label(RichText::new(b.describe()).strong());
                    });
                    ui.label(RichText::new(b.path.display().to_string()).size(11.5).color(WEAK));
                    if b.kind.is_branded_chrome() {
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(
                                "⚠ Branded Google Chrome 137+ ignores --load-extension, so the timezone/geolocation helper and unpacked \
                                 extensions may not load. Download portable Chromium below for the full feature set.",
                            )
                            .color(WARN),
                        );
                    }
                }
                None => {
                    ui.label(RichText::new("No Chromium-family browser found. Download portable Chromium below.").color(DANGER));
                }
            }
        });
        ui.add_space(12.0);

        card(ui, |ui| {
            section_title(ui, "Detected browsers", "Auto mode prefers portable Chromium, then Ungoogled/Chromium, then Chrome.");
            let mut choose: Option<Option<PathBuf>> = None;
            if ui.radio(self.cfg.settings.browser_path.is_none(), "Auto (best detected)").clicked() {
                choose = Some(None);
            }
            for b in &self.browsers {
                let sel = self.cfg.settings.browser_path.as_deref() == Some(b.path.as_path());
                ui.horizontal(|ui| {
                    if ui.radio(sel, b.describe()).clicked() {
                        choose = Some(Some(b.path.clone()));
                    }
                    ui.label(RichText::new(b.path.display().to_string()).size(11.5).color(WEAK));
                });
            }
            if let Some(custom) = self.cfg.settings.browser_path.clone() {
                if !self.browsers.iter().any(|b| b.path == custom) {
                    ui.horizontal(|ui| {
                        let _ = ui.radio(true, "Custom");
                        ui.label(RichText::new(custom.display().to_string()).size(11.5).color(WEAK));
                    });
                }
            }
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if ui.add_enabled(self.scan_job.is_none(), egui::Button::new("⟳  Rescan")).clicked() {
                    self.rescan_browsers(&ctx);
                }
                if self.scan_job.is_some() {
                    ui.spinner();
                }
                if ui.button("📂  Browse for chrome.exe…").clicked() {
                    let mut dlg = rfd::FileDialog::new().set_title("Select a Chromium / Chrome executable");
                    if cfg!(windows) {
                        dlg = dlg.add_filter("Chromium executable", &["exe"]);
                    }
                    if let Some(f) = dlg.pick_file() {
                        if BrowserInstall::from_path(&f).is_some() {
                            choose = Some(Some(f));
                        } else {
                            self.notify("That file is not a usable browser executable", true);
                        }
                    }
                }
            });
            if let Some(c) = choose {
                self.cfg.settings.browser_path = c;
                self.mark_dirty();
            }
        });
        ui.add_space(12.0);

        card(ui, |ui| {
            section_title(ui, "Portable Chromium", "Open-source Chromium snapshot downloaded into ./runtime/ (no installer, no Google account, --load-extension supported).");
            let busy = self.dl_job.is_some();
            ui.horizontal(|ui| {
                if ui.add_enabled(!busy, egui::Button::new("⬇  Download portable Chromium")).clicked() {
                    let progress = Arc::new(DownloadProgress::default());
                    self.dl_progress = Some(progress.clone());
                    let handle = self.rt.handle().clone();
                    self.dl_job = Some(Job::spawn(&handle, &ctx, async move { browser::download_portable(progress).await }));
                }
                if ui.button("📂  Open runtime folder").clicked() {
                    open_path(&config::runtime_dir());
                }
            });
            if let Some(p) = &self.dl_progress {
                let stage = p.stage.lock().unwrap().clone();
                if busy {
                    let frac = p.fraction();
                    let mut bar = egui::ProgressBar::new(frac.unwrap_or(0.0)).desired_width(ui.available_width().min(520.0));
                    bar = match frac {
                        Some(f) => bar.text(format!(
                            "{:.0}% · {} / {}",
                            f * 100.0,
                            fmt_bytes(p.downloaded.load(std::sync::atomic::Ordering::Relaxed)),
                            fmt_bytes(p.total.load(std::sync::atomic::Ordering::Relaxed))
                        )),
                        None => bar.animate(true),
                    };
                    ui.add(bar);
                    ctx.request_repaint_after(Duration::from_millis(200));
                }
                ui.label(RichText::new(stage).size(11.5).color(WEAK));
            }
        });
        ui.add_space(12.0);

        card(ui, |ui| {
            section_title(ui, "Leak protection applied to every proxied session", "");
            for (k, v) in [
                ("--proxy-server=http://127.0.0.1:<port>", "loopback relay adds upstream auth — no credential prompts"),
                ("--host-resolver-rules=\"MAP * ~NOTFOUND , EXCLUDE 127.0.0.1\"", "no local DNS; hostnames resolve at the proxy"),
                ("--force-webrtc-ip-handling-policy=disable_non_proxied_udp", "plus chrome.privacy policy from the helper extension"),
                ("--disable-quic", "UDP/HTTP3 cannot bypass the proxy"),
                ("--lang / --accept-lang / TZ", "language, Accept-Language and timezone match the exit region"),
                ("No --enable-automation, no remote debugging", "launched as a normal desktop Chromium"),
            ] {
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new(k).monospace().color(ACCENT).size(12.0));
                    ui.label(RichText::new(v).size(12.0).color(WEAK));
                });
            }
        });
    }

    // ------------------------------------------------------------- logs/about

    fn page_logs(&mut self, ui: &mut egui::Ui) {
        let lines = logging::snapshot();
        ui.horizontal(|ui| {
            ui.label(RichText::new("Logs").size(20.0).strong());
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.button("Clear").clicked() {
                    logging::clear();
                }
                if ui.button("📂  Open log file").clicked() {
                    open_path(&config::log_path());
                }
                if ui.button("📋  Copy all").clicked() {
                    let text = lines.iter().map(|l| format!("{} {:<5} {}", l.time, l.level, l.text)).collect::<Vec<_>>().join("\n");
                    ui.ctx().copy_text(text);
                }
            });
        });
        ui.add_space(8.0);
        Frame::NONE.fill(INPUT).stroke(Stroke::new(1.0, BORDER)).corner_radius(8).inner_margin(10).show(ui, |ui| {
            egui::ScrollArea::vertical().auto_shrink([false, false]).stick_to_bottom(true).show(ui, |ui| {
                for l in &lines {
                    let color = match l.level {
                        log::Level::Error => DANGER,
                        log::Level::Warn => WARN,
                        log::Level::Info => TEXT,
                        _ => WEAK,
                    };
                    ui.label(RichText::new(format!("{}  {:<5}  {}", l.time, l.level, l.text)).monospace().size(12.0).color(color));
                }
            });
        });
        ui.ctx().request_repaint_after(Duration::from_millis(500));
    }

    fn page_about(&mut self, ui: &mut egui::Ui) {
        ui.vertical_centered(|ui| {
            ui.add_space(30.0);
            if let Some(logo) = &self.logo {
                ui.add(egui::Image::new((logo.id(), Vec2::splat(128.0))));
            }
            ui.add_space(8.0);
            ui.label(RichText::new("MeSaved").size(28.0).strong());
            ui.label(RichText::new(format!("Version {} · Localization & Geo-QA Browser Manager", env!("CARGO_PKG_VERSION"))).color(WEAK));
            ui.add_space(16.0);
            ui.label(
                "Test regional storefronts and localized UIs exactly as local visitors see them: isolated Chromium profiles,\n\
                 authenticated HTTP/HTTPS/SOCKS5 proxies through a loopback relay, DNS & WebRTC leak protection,\n\
                 and timezone / language / geolocation synchronized with the proxy's GeoIP region.",
            );
            ui.add_space(16.0);
            if ui.button("📂  Open data folder").clicked() {
                open_path(config::home_dir());
            }
        });
    }

    // --------------------------------------------------------------- modals

    fn show_modals(&mut self, ctx: &egui::Context) {
        let Some(confirm) = &self.confirm else { return };
        let (title, body, danger_label) = match confirm {
            Confirm::DeleteProfile(id) => (
                "Delete profile?",
                format!("“{}” and all of its cookies, cache and storage will be permanently deleted.", self.cfg.profile(id).map(|p| p.name.as_str()).unwrap_or("?")),
                "Delete",
            ),
            Confirm::ClearProfileData(id) => (
                "Clear browsing data?",
                format!("Cookies, cache, history and local storage of “{}” will be erased. Settings are kept.", self.cfg.profile(id).map(|p| p.name.as_str()).unwrap_or("?")),
                "Clear data",
            ),
            Confirm::Quit => (
                "Close running browsers?",
                format!("{} browser session(s) are running. Their proxy relay lives in MeSaved, so they will be closed.", self.sessions.active_count()),
                "Close browsers & quit",
            ),
        };
        let mut result = None;
        egui::Modal::new(egui::Id::unique("confirm_modal")).show(ctx, |ui| {
            ui.set_width(420.0);
            ui.label(RichText::new(title).size(18.0).strong());
            ui.add_space(6.0);
            ui.label(body);
            ui.add_space(14.0);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if accent_button(ui, danger_label, DANGER).clicked() {
                    result = Some(true);
                }
                if ui.button("Cancel").clicked() {
                    result = Some(false);
                }
            });
        });
        let Some(ok) = result else { return };
        let confirm = self.confirm.take().unwrap();
        if !ok {
            return;
        }
        match confirm {
            Confirm::DeleteProfile(id) => {
                if let Some(pos) = self.cfg.profiles.iter().position(|p| p.id == id) {
                    let p = self.cfg.profiles.remove(pos);
                    let _ = std::fs::remove_dir_all(p.user_data_dir());
                    self.sessions.dismiss(&id);
                    self.selected = self.cfg.profiles.first().map(|p| p.id.clone());
                    self.notify(format!("Deleted “{}”", p.name), false);
                    self.mark_dirty();
                }
            }
            Confirm::ClearProfileData(id) => {
                if let Some(p) = self.cfg.profile(&id) {
                    let dir = p.user_data_dir();
                    match std::fs::remove_dir_all(&dir) {
                        Ok(()) => self.notify("Browsing data cleared", false),
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => self.notify("Nothing to clear yet", false),
                        Err(e) => self.notify(format!("Could not clear data: {e}"), true),
                    }
                }
            }
            Confirm::Quit => {
                self.sessions.stop_all_blocking();
                self.quit_confirmed = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
    }

    fn show_toast(&mut self, ctx: &egui::Context) {
        let Some(t) = &self.toast else { return };
        let age = t.at.elapsed();
        if age > Duration::from_secs(if t.error { 7 } else { 4 }) {
            self.toast = None;
            return;
        }
        egui::Area::new(egui::Id::unique("toast")).anchor(egui::Align2::RIGHT_BOTTOM, Vec2::new(-20.0, -40.0)).order(egui::Order::Foreground).show(ctx, |ui| {
            Frame::NONE
                .fill(CARD)
                .stroke(Stroke::new(1.0, if t.error { DANGER } else { EMERALD }))
                .corner_radius(8)
                .inner_margin(Margin::symmetric(14, 10))
                .show(ui, |ui| {
                    ui.set_max_width(420.0);
                    ui.label(RichText::new(&t.text).color(if t.error { DANGER } else { TEXT }));
                });
        });
        ctx.request_repaint_after(Duration::from_millis(250));
    }
}

impl eframe::App for App {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_jobs(ctx);
        if let Some(t) = self.dirty_at {
            if t.elapsed() > Duration::from_millis(600) {
                self.save_now();
            } else {
                ctx.request_repaint_after(Duration::from_millis(650));
            }
        }
        if ctx.input(|i| i.viewport().close_requested()) && !self.quit_confirmed {
            if self.dirty_at.is_some() {
                self.save_now();
            }
            if self.sessions.active_count() > 0 && self.cfg.settings.close_browsers_on_exit {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.confirm = Some(Confirm::Quit);
            }
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        egui::Panel::top("header")
            .exact_size(60.0)
            .frame(Frame::NONE.fill(NAV_BG).inner_margin(Margin::symmetric(16, 8)).stroke(Stroke::new(1.0, Color32::from_rgb(0x2a, 0x2a, 0x2a))))
            .show(ui, |ui| self.header(ui));
        egui::Panel::bottom("status")
            .exact_size(26.0)
            .frame(Frame::NONE.fill(NAV_BG).inner_margin(Margin::symmetric(14, 4)))
            .show(ui, |ui| self.status_bar(ui));
        egui::Panel::left("nav").exact_size(210.0).resizable(false).frame(Frame::NONE.fill(NAV_BG)).show(ui, |ui| self.nav(ui));
        egui::CentralPanel::default().frame(Frame::NONE.fill(BG).inner_margin(Margin::same(20))).show(ui, |ui| match self.page {
            Page::Profiles => self.page_profiles(ui),
            Page::Locations => {
                egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| self.page_locations(ui));
            }
            Page::Extensions => {
                egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| self.page_extensions(ui));
            }
            Page::Browser => {
                egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| self.page_browser(ui));
            }
            Page::Logs => self.page_logs(ui),
            Page::About => self.page_about(ui),
        });
        self.show_modals(&ctx);
        self.show_toast(&ctx);
    }

    fn on_exit(&mut self) {
        if self.dirty_at.is_some() {
            self.save_now();
        }
        self.sessions.stop_all_blocking();
        log::info!("MeSaved exiting");
    }
}

// ---------------------------------------------------------------------------
// Widgets & helpers
// ---------------------------------------------------------------------------

fn apply_theme(ctx: &egui::Context) {
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut fonts = egui::FontDefinitions::default();
    #[cfg(windows)]
    {
        use egui::FontFamily;
        let fonts_dir = std::env::var_os("WINDIR").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Windows")).join("Fonts");
        for (name, file) in [("segoe-ui-variable", "SegUIVar.ttf"), ("segoe-ui", "segoeui.ttf")] {
            if let Ok(bytes) = std::fs::read(fonts_dir.join(file)) {
                fonts.font_data.insert(name.into(), Arc::new(egui::FontData::from_owned(bytes)));
                fonts.families.entry(FontFamily::Proportional).or_default().insert(0, name.into());
                break;
            }
        }
        if let Ok(bytes) = std::fs::read(fonts_dir.join("seguisym.ttf")) {
            fonts.font_data.insert("segoe-symbol".into(), Arc::new(egui::FontData::from_owned(bytes)));
            fonts.families.entry(FontFamily::Proportional).or_default().push("segoe-symbol".into());
        }
    }
    ctx.set_fonts(fonts);

    let mut v = egui::Visuals::dark();
    v.panel_fill = BG;
    v.window_fill = CARD;
    v.extreme_bg_color = INPUT;
    v.text_edit_bg_color = Some(INPUT);
    v.faint_bg_color = Color32::from_rgb(0x26, 0x26, 0x26);
    v.window_corner_radius = CornerRadius::same(10);
    v.menu_corner_radius = CornerRadius::same(8);
    v.window_stroke = Stroke::new(1.0, BORDER);
    v.hyperlink_color = ACCENT;
    v.warn_fg_color = WARN;
    v.error_fg_color = DANGER;
    v.selection.bg_fill = ACCENT.gamma_multiply(0.35);
    v.selection.stroke = Stroke::new(1.0, ACCENT);
    let r = CornerRadius::same(6);
    v.widgets.noninteractive.bg_fill = CARD;
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, BORDER);
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0, TEXT);
    v.widgets.noninteractive.corner_radius = r;
    v.widgets.inactive.bg_fill = Color32::from_rgb(0x2f, 0x2f, 0x2f);
    v.widgets.inactive.weak_bg_fill = Color32::from_rgb(0x2f, 0x2f, 0x2f);
    v.widgets.inactive.bg_stroke = Stroke::new(1.0, Color32::from_rgb(0x40, 0x40, 0x40));
    v.widgets.inactive.fg_stroke = Stroke::new(1.0, TEXT);
    v.widgets.inactive.corner_radius = r;
    v.widgets.hovered.bg_fill = Color32::from_rgb(0x38, 0x38, 0x38);
    v.widgets.hovered.weak_bg_fill = Color32::from_rgb(0x38, 0x38, 0x38);
    v.widgets.hovered.bg_stroke = Stroke::new(1.0, ACCENT.gamma_multiply(0.6));
    v.widgets.hovered.fg_stroke = Stroke::new(1.0, Color32::WHITE);
    v.widgets.hovered.corner_radius = r;
    v.widgets.active.bg_fill = Color32::from_rgb(0x42, 0x42, 0x42);
    v.widgets.active.weak_bg_fill = Color32::from_rgb(0x42, 0x42, 0x42);
    v.widgets.active.bg_stroke = Stroke::new(1.0, ACCENT);
    v.widgets.active.fg_stroke = Stroke::new(1.0, Color32::WHITE);
    v.widgets.active.corner_radius = r;
    v.widgets.open.corner_radius = r;
    ctx.set_visuals_of(egui::Theme::Dark, v);
    ctx.set_theme(egui::ThemePreference::Dark);
    ctx.all_styles_mut(|s| {
        s.spacing.item_spacing = Vec2::new(8.0, 7.0);
        s.spacing.button_padding = Vec2::new(12.0, 6.0);
        s.spacing.interact_size.y = 28.0;
        s.text_styles.insert(TextStyle::Body, FontId::proportional(14.0));
        s.text_styles.insert(TextStyle::Button, FontId::proportional(14.0));
        s.text_styles.insert(TextStyle::Heading, FontId::proportional(20.0));
        s.text_styles.insert(TextStyle::Small, FontId::proportional(11.5));
        s.text_styles.insert(TextStyle::Monospace, FontId::monospace(13.0));
    });
}

fn card<R>(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    Frame::NONE
        .fill(CARD)
        .stroke(Stroke::new(1.0, BORDER))
        .corner_radius(10)
        .inner_margin(Margin::same(16))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui)
        })
        .inner
}

fn section_title(ui: &mut egui::Ui, title: &str, subtitle: &str) {
    ui.label(RichText::new(title).size(15.0).strong().color(TEXT));
    if !subtitle.is_empty() {
        ui.label(RichText::new(subtitle).size(11.5).color(WEAK));
    }
    ui.add_space(8.0);
}

fn accent_button(ui: &mut egui::Ui, text: &str, color: Color32) -> egui::Response {
    let fg = if color == DANGER { Color32::from_rgb(0x2a, 0x08, 0x08) } else { Color32::from_rgb(0x05, 0x16, 0x1b) };
    ui.add(egui::Button::new(RichText::new(text).strong().color(fg)).fill(color).corner_radius(6).min_size(Vec2::new(0.0, 30.0)))
}

fn chip(ui: &mut egui::Ui, text: &str, color: Color32) {
    Frame::NONE
        .fill(color.gamma_multiply(0.16))
        .stroke(Stroke::new(1.0, color.gamma_multiply(0.55)))
        .corner_radius(12)
        .inner_margin(Margin::symmetric(10, 3))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                status_dot(ui, color);
                ui.label(RichText::new(text).size(12.0).color(TEXT));
            });
        });
}

/// One selectable row of the location picker. Returns true when clicked.
fn pick_row(ui: &mut egui::Ui, selected: bool, enabled: bool, badge: Option<&str>, title: &str, subtitle: &str, right: &str) -> bool {
    let h = if subtitle.is_empty() { 36.0 } else { 48.0 };
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), h), if enabled { Sense::click() } else { Sense::hover() });
    let fill = if selected {
        PICK.gamma_multiply(0.45)
    } else if resp.hovered() && enabled {
        CARD_HOVER
    } else {
        Color32::TRANSPARENT
    };
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(8), fill);
    let cy = rect.center().y;
    let mut x = rect.left() + 12.0;
    if selected {
        painter.text(egui::pos2(x, cy), egui::Align2::LEFT_CENTER, "✔", FontId::proportional(14.0), TEXT);
    }
    x += 26.0;
    if let Some(b) = badge {
        let br = egui::Rect::from_center_size(egui::pos2(x + 15.0, cy), Vec2::new(30.0, 19.0));
        painter.rect_filled(br, CornerRadius::same(4), Color32::from_rgb(0x3d, 0x3d, 0x46));
        painter.text(br.center(), egui::Align2::CENTER_CENTER, b, FontId::proportional(11.5), TEXT);
        x += 40.0;
    }
    let dim = if enabled || selected { TEXT } else { WEAK };
    if subtitle.is_empty() {
        painter.text(egui::pos2(x, cy), egui::Align2::LEFT_CENTER, title, FontId::proportional(14.0), dim);
    } else {
        painter.text(egui::pos2(x, cy - 9.0), egui::Align2::LEFT_CENTER, title, FontId::proportional(14.0), dim);
        painter.text(egui::pos2(x, cy + 9.0), egui::Align2::LEFT_CENTER, subtitle, FontId::proportional(11.5), if selected { TEXT } else { WEAK });
    }
    if !right.is_empty() {
        painter.text(egui::pos2(rect.right() - 12.0, cy), egui::Align2::RIGHT_CENTER, right, FontId::proportional(12.0), if selected { TEXT } else { WEAK });
    }
    ui.add_space(2.0);
    enabled && resp.clicked()
}

fn status_dot(ui: &mut egui::Ui, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(10.0), Sense::hover());
    ui.painter().circle_filled(rect.center(), 4.5, color);
}

fn phase_color(s: Option<&SessionState>) -> (Color32, String) {
    match s.map(|s| &s.phase) {
        None => (IDLE, "Idle".into()),
        Some(Phase::Starting(_)) => (WARN, "Starting".into()),
        Some(Phase::Running) => (EMERALD, "Running".into()),
        Some(Phase::Stopping) => (WARN, "Stopping".into()),
        Some(Phase::Exited(_)) => (IDLE, "Closed".into()),
        Some(Phase::Failed(_)) => (DANGER, "Failed".into()),
    }
}

/// Colour + text of the exit-node classification badge.
fn class_style(g: &GeoInfo) -> (Color32, String) {
    let (class, heuristic) = g.exit_class();
    let color = match class {
        ExitClass::Residential => EMERALD,
        ExitClass::Mobile => ACCENT,
        ExitClass::Datacenter => WARN,
        ExitClass::FlaggedProxy => DANGER,
        ExitClass::Unknown => IDLE,
    };
    (color, if heuristic { format!("{} (by ISP name)", class.label()) } else { class.label().to_string() })
}

/// "Turk Telekom · AS9121" (ISP / org + ASN), empty when unknown.
fn network_owner(g: &GeoInfo) -> String {
    let who = if !g.isp.is_empty() { g.isp.as_str() } else if !g.org.is_empty() { g.org.as_str() } else { g.as_name.as_str() };
    let mut parts: Vec<String> = Vec::new();
    if !who.is_empty() {
        parts.push(who.to_string());
    }
    if !g.org.is_empty() && g.org != who {
        parts.push(g.org.clone());
    }
    if !g.asn.is_empty() {
        parts.push(g.asn.clone());
    }
    parts.join(" · ")
}

fn geo_indicator(ui: &mut egui::Ui, testing: bool, test: Option<&Result<GeoInfo, String>>, known: Option<&GeoInfo>) {
    let mut shown: Option<&GeoInfo> = None;
    let (color, lines): (Color32, Vec<String>) = if testing {
        (WARN, vec!["Checking exit IP through the proxy…".into()])
    } else if let Some(Err(e)) = test {
        (DANGER, vec!["Proxy check failed".into(), e.clone()])
    } else if let Some(g) = test.and_then(|r| r.as_ref().ok()).or(known) {
        let place = [g.city.as_str(), g.region.as_str(), g.country.as_str()].iter().filter(|s| !s.is_empty()).cloned().collect::<Vec<_>>().join(", ");
        shown = Some(g);
        (
            EMERALD,
            vec![
                format!("Exit IP {} — {}", g.ip, place),
                format!("Timezone {}  ·  Language {}  ·  Geolocation {:.4}, {:.4}", g.timezone, g.locale, g.latitude, g.longitude),
                format!("via {} · checked {}", g.provider, fmt_ago(g.checked_at)),
            ],
        )
    } else {
        (IDLE, vec!["Not checked yet — detected automatically at launch, or click “Test proxy”.".into()])
    };
    Frame::NONE.fill(color.gamma_multiply(0.08)).stroke(Stroke::new(1.0, color.gamma_multiply(0.5))).corner_radius(8).inner_margin(Margin::symmetric(12, 10)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            if testing {
                ui.spinner();
            } else {
                status_dot(ui, color);
            }
            ui.vertical(|ui| {
                for (i, l) in lines.iter().enumerate() {
                    if i == 0 {
                        ui.label(RichText::new(l).strong().color(TEXT));
                    } else {
                        ui.label(RichText::new(l).size(12.0).color(WEAK));
                    }
                    // Exit-node diagnostics right under the IP line.
                    if let (0, Some(g)) = (i, shown) {
                        ui.horizontal(|ui| {
                            let (c, label) = class_style(g);
                            chip(ui, &label, c);
                            let owner = network_owner(g);
                            if !owner.is_empty() {
                                ui.label(RichText::new(owner).size(12.0).color(TEXT));
                            }
                        });
                    }
                }
            });
        });
    });
}

fn fmt_bytes(b: u64) -> String {
    const U: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut v = b as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{b} B")
    } else {
        format!("{v:.1} {}", U[i])
    }
}

fn fmt_duration(d: Duration) -> String {
    let s = d.as_secs();
    if s >= 3600 {
        format!("{}h {:02}m", s / 3600, (s / 60) % 60)
    } else {
        format!("{}m {:02}s", s / 60, s % 60)
    }
}

fn fmt_ago(ts: u64) -> String {
    let now = now_unix();
    let d = now.saturating_sub(ts);
    match d {
        0..=59 => "just now".into(),
        60..=3599 => format!("{} min ago", d / 60),
        3600..=86_399 => format!("{} h ago", d / 3600),
        _ => format!("{} days ago", d / 86_400),
    }
}

fn open_path(p: &Path) {
    let target = if p.exists() { p.to_path_buf() } else { p.parent().map(Path::to_path_buf).unwrap_or_else(|| p.to_path_buf()) };
    let _ = std::fs::create_dir_all(if target.is_dir() || !target.exists() { &target } else { target.parent().unwrap_or(&target) });
    #[cfg(windows)]
    let r = std::process::Command::new("explorer").arg(&target).spawn();
    #[cfg(target_os = "macos")]
    let r = std::process::Command::new("open").arg(&target).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let r = std::process::Command::new("xdg-open").arg(&target).spawn();
    if let Err(e) = r {
        log::warn!("cannot open {}: {e}", target.display());
    }
}
