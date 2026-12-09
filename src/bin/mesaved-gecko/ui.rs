//! The only MeSaved windows of the Gecko edition:
//!
//! * a minimal progress window while the portable Firefox ESR runtime is
//!   downloaded and unpacked (first start, or `--update-runtime`);
//! * the optional `--manager` fallback (runtime, profiles, folders).
//!
//! Day-to-day controls live in the browser's toolbar panel instead.

#[cfg(windows)]
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use egui::{Color32, CornerRadius, FontId, Frame, Margin, RichText, Stroke, TextStyle, Vec2};

use crate::core::GeckoConfig;
use crate::gecko::{self, Progress, Runtime};
use crate::profile;

const BG: Color32 = Color32::from_rgb(0x1c, 0x1b, 0x22);
const CARD: Color32 = Color32::from_rgb(0x2b, 0x2a, 0x33);
const BORDER: Color32 = Color32::from_rgb(0x42, 0x41, 0x4d);
const TEXT: Color32 = Color32::from_rgb(0xfb, 0xfb, 0xfe);
const DIM: Color32 = Color32::from_rgb(0xb1, 0xb1, 0xbd);
const ACCENT: Color32 = Color32::from_rgb(0x2d, 0xd4, 0xbf);
const DANGER: Color32 = Color32::from_rgb(0xf8, 0x71, 0x71);

fn apply_theme(ctx: &egui::Context) {
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut fonts = egui::FontDefinitions::default();
    #[cfg(windows)]
    {
        let dir = std::env::var_os("WINDIR").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Windows")).join("Fonts");
        for (name, file) in [("segoe-ui-variable", "SegUIVar.ttf"), ("segoe-ui", "segoeui.ttf")] {
            if let Ok(bytes) = std::fs::read(dir.join(file)) {
                fonts.font_data.insert(name.into(), Arc::new(egui::FontData::from_owned(bytes)));
                fonts.families.entry(egui::FontFamily::Proportional).or_default().insert(0, name.into());
                break;
            }
        }
    }
    ctx.set_fonts(fonts);
    let mut v = egui::Visuals::dark();
    v.panel_fill = BG;
    v.window_fill = CARD;
    v.extreme_bg_color = Color32::from_rgb(0x15, 0x14, 0x1a);
    v.selection.bg_fill = ACCENT;
    v.selection.stroke = Stroke::new(1.0, Color32::from_rgb(0x06, 0x23, 0x1f));
    v.hyperlink_color = ACCENT;
    v.error_fg_color = DANGER;
    let r = CornerRadius::same(4);
    for w in [&mut v.widgets.noninteractive, &mut v.widgets.inactive, &mut v.widgets.hovered, &mut v.widgets.active, &mut v.widgets.open] {
        w.corner_radius = r;
    }
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0, TEXT);
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, BORDER);
    v.widgets.inactive.weak_bg_fill = Color32::from_rgb(0x3a, 0x39, 0x44);
    v.widgets.inactive.fg_stroke = Stroke::new(1.0, TEXT);
    v.widgets.hovered.weak_bg_fill = Color32::from_rgb(0x4a, 0x49, 0x55);
    v.widgets.hovered.bg_stroke = Stroke::new(1.0, ACCENT);
    v.widgets.active.weak_bg_fill = Color32::from_rgb(0x55, 0x54, 0x60);
    ctx.set_visuals_of(egui::Theme::Dark, v);
    ctx.set_theme(egui::ThemePreference::Dark);
    ctx.all_styles_mut(|s| {
        s.spacing.item_spacing = Vec2::new(8.0, 8.0);
        s.spacing.button_padding = Vec2::new(12.0, 6.0);
        s.text_styles.insert(TextStyle::Body, FontId::proportional(14.0));
        s.text_styles.insert(TextStyle::Button, FontId::proportional(14.0));
        s.text_styles.insert(TextStyle::Heading, FontId::proportional(20.0));
        s.text_styles.insert(TextStyle::Small, FontId::proportional(12.0));
    });
}

fn logo(ctx: &egui::Context) -> Option<egui::TextureHandle> {
    let img = image::load_from_memory_with_format(mesaved::icon::PNG_128, image::ImageFormat::Png).ok()?.into_rgba8();
    let size = [img.width() as usize, img.height() as usize];
    Some(ctx.load_texture("mesaved-logo", egui::ColorImage::from_rgba_unmultiplied(size, img.as_raw()), egui::TextureOptions::LINEAR))
}

fn viewport(title: &str, size: [f32; 2], resizable: bool) -> egui::ViewportBuilder {
    let mut vp = egui::ViewportBuilder::default().with_title(title).with_app_id("MeSaved.GeckoBrowser").with_inner_size(size).with_resizable(resizable);
    if !resizable {
        vp = vp.with_maximize_button(false);
    }
    if let Some(icon) = mesaved::icon::window_icon() {
        vp = vp.with_icon(Arc::new(icon));
    }
    vp
}

fn megabytes(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / 1_048_576.0)
}

// ---------------------------------------------------------------------------
// Runtime download (shared by the splash and the manager)
// ---------------------------------------------------------------------------

type InstallResult = Arc<Mutex<Option<Result<Runtime, String>>>>;

struct Install {
    progress: Arc<Progress>,
    result: InstallResult,
}

impl Install {
    fn start(ctx: &egui::Context) -> Install {
        let progress = Arc::new(Progress::default());
        let result: InstallResult = Arc::new(Mutex::new(None));
        let (p, r, c) = (progress.clone(), result.clone(), ctx.clone());
        std::thread::spawn(move || {
            let outcome = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(rt) => rt.block_on(gecko::install(p)),
                Err(e) => Err(format!("cannot start the downloader: {e}")),
            };
            if let Err(e) = &outcome {
                log::error!("runtime install failed: {e}");
            }
            *r.lock().unwrap_or_else(|e| e.into_inner()) = Some(outcome);
            c.request_repaint();
        });
        Install { progress, result }
    }

    fn outcome(&self) -> Option<Result<Runtime, String>> {
        self.result.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn show(&self, ui: &mut egui::Ui) {
        use std::sync::atomic::Ordering::Relaxed;
        let p = &self.progress;
        ui.label(RichText::new(p.stage()).color(TEXT));
        ui.add(egui::ProgressBar::new(p.fraction()).desired_width(ui.available_width()).fill(ACCENT));
        let (done, total) = (p.downloaded.load(Relaxed), p.total.load(Relaxed));
        let (files, all) = (p.extracted_files.load(Relaxed), p.total_files.load(Relaxed));
        let detail = if all > 0 {
            format!("{files} of {all} files unpacked")
        } else if total > 0 {
            format!("{} of {}", megabytes(done), megabytes(total))
        } else if done > 0 {
            megabytes(done)
        } else {
            String::new()
        };
        ui.label(RichText::new(detail).small().color(DIM));
        ui.ctx().request_repaint_after(Duration::from_millis(120));
    }
}

// ---------------------------------------------------------------------------
// Splash
// ---------------------------------------------------------------------------

struct Splash {
    install: Install,
    logo: Option<egui::TextureHandle>,
    out: Arc<Mutex<Option<Runtime>>>,
    error: Option<String>,
}

impl eframe::App for Splash {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if self.error.is_none() {
            match self.install.outcome() {
                Some(Ok(rt)) => {
                    *self.out.lock().unwrap_or_else(|e| e.into_inner()) = Some(rt);
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                Some(Err(e)) => self.error = Some(e),
                None => {}
            }
        }
        egui::CentralPanel::default().frame(Frame::NONE.fill(BG).inner_margin(Margin::same(22))).show(ui, |ui| {
            ui.horizontal(|ui| {
                if let Some(t) = &self.logo {
                    ui.add(egui::Image::new(t).fit_to_exact_size(Vec2::splat(40.0)));
                }
                ui.vertical(|ui| {
                    ui.label(RichText::new("MeSaved").heading().strong().color(TEXT));
                    ui.label(RichText::new("Setting up the browser runtime").color(DIM));
                });
            });
            ui.add_space(10.0);
            match self.error.clone() {
                None => {
                    self.install.show(ui);
                    ui.add_space(4.0);
                    ui.label(RichText::new("Firefox ESR is downloaded from Mozilla, verified, and unpacked next to MeSaved. Nothing is installed on this PC.").small().color(DIM));
                }
                Some(e) => {
                    ui.label(RichText::new("The runtime could not be set up.").color(DANGER).strong());
                    ui.label(RichText::new(e).color(TEXT));
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        if ui.button("Try again").clicked() {
                            self.error = None;
                            self.install = Install::start(&ctx);
                        }
                        if ui.button("Close").clicked() {
                            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        }
                    });
                }
            }
        });
    }
}

/// Download + unpack the runtime behind a small progress window.
/// `None` when the user closed the window before it finished.
pub fn install_runtime_with_splash() -> Option<Runtime> {
    let out: Arc<Mutex<Option<Runtime>>> = Arc::new(Mutex::new(None));
    let result = out.clone();
    let options = eframe::NativeOptions { viewport: viewport("MeSaved", [470.0, 220.0], false), centered: true, ..Default::default() };
    let run = eframe::run_native(
        "MeSaved",
        options,
        Box::new(move |cc| {
            apply_theme(&cc.egui_ctx);
            Ok(Box::new(Splash { install: Install::start(&cc.egui_ctx), logo: logo(&cc.egui_ctx), out: result, error: None }))
        }),
    );
    if let Err(e) = run {
        log::error!("splash window failed: {e}");
    }
    let rt = out.lock().unwrap_or_else(|e| e.into_inner()).take();
    rt
}

// ---------------------------------------------------------------------------
// Manager (optional fallback)
// ---------------------------------------------------------------------------

struct Manager {
    logo: Option<egui::TextureHandle>,
    runtime: Option<Runtime>,
    install: Option<Install>,
    cfg: GeckoConfig,
    new_profile: String,
    note: String,
}

impl Manager {
    fn reload(&mut self) {
        self.cfg = GeckoConfig::load_from(&crate::core::config_path());
    }

    fn launch(&mut self, name: &str) {
        let Ok(exe) = std::env::current_exe() else {
            self.note = "Cannot locate MeSaved's own executable.".into();
            return;
        };
        match std::process::Command::new(exe).args(["--profile", name]).spawn() {
            Ok(_) => self.note = format!("Starting “{name}”…"),
            Err(e) => self.note = format!("Cannot start “{name}”: {e}"),
        }
    }
}

fn open_folder(path: &std::path::Path) {
    let _ = std::fs::create_dir_all(path);
    #[cfg(windows)]
    let _ = std::process::Command::new("explorer").arg(path).spawn();
    #[cfg(not(windows))]
    let _ = std::process::Command::new("xdg-open").arg(path).spawn();
}

impl eframe::App for Manager {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if let Some(outcome) = self.install.as_ref().and_then(Install::outcome) {
            match outcome {
                Ok(rt) => {
                    self.note = format!("{} is ready.", rt.describe());
                    self.runtime = Some(rt);
                }
                Err(e) => self.note = e,
            }
            self.install = None;
        }
        egui::CentralPanel::default().frame(Frame::NONE.fill(BG).inner_margin(Margin::same(20))).show(ui, |ui| {
            ui.horizontal(|ui| {
                if let Some(t) = &self.logo {
                    ui.add(egui::Image::new(t).fit_to_exact_size(Vec2::splat(36.0)));
                }
                ui.vertical(|ui| {
                    ui.label(RichText::new("MeSaved — Gecko edition").heading().strong().color(TEXT));
                    ui.label(RichText::new("Locations, proxies and sync options are in the browser's toolbar panel.").color(DIM));
                });
            });
            ui.add_space(6.0);

            let card = Frame::NONE.fill(CARD).stroke(Stroke::new(1.0, BORDER)).corner_radius(CornerRadius::same(8)).inner_margin(Margin::same(14));
            card.show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(RichText::new("Browser runtime").strong().color(TEXT));
                match (&self.install, &self.runtime) {
                    (Some(install), _) => install.show(ui),
                    (None, Some(rt)) => {
                        ui.label(RichText::new(format!("{} — {}", rt.describe(), rt.dir.display())).color(DIM));
                        if ui.button("Update to the latest Firefox ESR").on_hover_text("Close MeSaved's browser windows first.").clicked() {
                            self.install = Some(Install::start(&ctx));
                        }
                    }
                    (None, None) => {
                        ui.label(RichText::new("Not downloaded yet.").color(DIM));
                        if ui.button("Download Firefox ESR").clicked() {
                            self.install = Some(Install::start(&ctx));
                        }
                    }
                }
            });

            card.show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Profiles").strong().color(TEXT));
                    ui.label(RichText::new(format!("{} saved proxies", self.cfg.proxies.len())).small().color(DIM));
                });
                let names: Vec<String> = self.cfg.profiles.iter().map(|p| p.name.clone()).collect();
                egui::ScrollArea::vertical().max_height(180.0).show(ui, |ui| {
                    for name in names {
                        ui.horizontal(|ui| {
                            let enabled = self.runtime.is_some() && self.install.is_none();
                            if ui.add_enabled(enabled, egui::Button::new("Open")).clicked() {
                                self.launch(&name);
                            }
                            if ui.button("Folder").clicked() {
                                open_folder(&profile::profile_dir(&name));
                            }
                            ui.label(RichText::new(&name).color(TEXT));
                        });
                    }
                });
                ui.horizontal(|ui| {
                    ui.add(egui::TextEdit::singleline(&mut self.new_profile).hint_text("New profile name").desired_width(220.0));
                    if ui.button("Create").clicked() {
                        let name = self.new_profile.trim().to_string();
                        self.reload();
                        if !profile::valid_profile_name(&name) {
                            self.note = "Use 1–40 letters, digits, spaces, “-”, “_” or “.” for a profile name.".into();
                        } else if self.cfg.profiles.iter().any(|p| p.name.eq_ignore_ascii_case(&name)) {
                            self.note = format!("A profile named “{name}” already exists.");
                        } else {
                            self.cfg.profiles.push(crate::core::GeckoProfile::named(&name));
                            match self.cfg.save_to(&crate::core::config_path()) {
                                Ok(()) => {
                                    self.note = format!("Profile “{name}” created.");
                                    self.new_profile.clear();
                                }
                                Err(e) => self.note = format!("Cannot save: {e}"),
                            }
                        }
                    }
                });
            });

            ui.horizontal(|ui| {
                if ui.button("Open data folder").clicked() {
                    open_folder(mesaved::config::home_dir());
                }
                if ui.button("Refresh").clicked() {
                    self.reload();
                    self.runtime = Runtime::locate();
                }
            });
            if !self.note.is_empty() {
                ui.label(RichText::new(&self.note).color(DIM));
            }
        });
    }
}

/// `--manager`: the optional control window.
pub fn run_manager() -> eframe::Result<()> {
    let options = eframe::NativeOptions { viewport: viewport("MeSaved — Gecko edition", [560.0, 520.0], true).with_min_inner_size([480.0, 420.0]), centered: true, ..Default::default() };
    eframe::run_native(
        "MeSaved",
        options,
        Box::new(|cc| {
            apply_theme(&cc.egui_ctx);
            Ok(Box::new(Manager {
                logo: logo(&cc.egui_ctx),
                runtime: Runtime::locate(),
                install: None,
                cfg: GeckoConfig::load_from(&crate::core::config_path()),
                new_profile: String::new(),
                note: String::new(),
            }))
        }),
    )
}

/// Answer to "the saved proxy is dead; what now?".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(windows), allow(dead_code))] // only the Windows dialog can answer
pub enum DeadProxyChoice {
    /// Check the proxy again.
    Retry,
    /// Open the browser with all traffic blocked (to pick another location).
    OpenBlocked,
    Quit,
}

pub fn dead_proxy_text(profile: &str, reason: &str) -> String {
    format!(
        "The proxy for profile “{profile}” is not working, so the browser was not opened (Strict proxy-only mode).\n\n\
         Reason: {reason}\n\n\
         Try Again — check the proxy again.\n\
         Continue — open the browser with ALL traffic blocked, so you can pick another location from the MeSaved toolbar button.\n\
         Cancel — quit.\n\n\
         Nothing is sent outside the proxy in any of these cases."
    )
}

/// Strict proxy-only mode: the profile's proxy did not come up. Never opens
/// the browser on its own; without a way to ask (no Windows desktop) the
/// answer is to quit, and `--open-blocked` is the explicit way past it.
pub fn ask_dead_proxy(profile: &str, reason: &str) -> DeadProxyChoice {
    let text = dead_proxy_text(profile, reason);
    log::error!("MeSaved: {}", text.replace('\n', " "));
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, IDCONTINUE, IDTRYAGAIN, MB_CANCELTRYCONTINUE, MB_DEFBUTTON2, MB_ICONWARNING, MB_SETFOREGROUND};
        let wide = |s: &str| s.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
        let (t, m) = (wide("MeSaved — proxy not working"), wide(&text));
        // SAFETY: both strings are NUL-terminated and outlive the call.
        let answer = unsafe { MessageBoxW(std::ptr::null_mut(), m.as_ptr(), t.as_ptr(), MB_CANCELTRYCONTINUE | MB_ICONWARNING | MB_DEFBUTTON2 | MB_SETFOREGROUND) };
        match answer {
            IDTRYAGAIN => DeadProxyChoice::Retry,
            IDCONTINUE => DeadProxyChoice::OpenBlocked,
            _ => DeadProxyChoice::Quit,
        }
    }
    #[cfg(not(windows))]
    {
        eprintln!("MeSaved: {text}\n\n(No dialog on this system: run again with --open-blocked to open the browser with traffic blocked.)");
        DeadProxyChoice::Quit
    }
}

/// A plain message when something stops the browser from starting and there
/// is no console to print to.
pub fn show_error(title: &str, message: &str) {
    log::error!("{title}: {message}");
    eprintln!("{title}: {message}");
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};
        let wide = |s: &str| s.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
        let (t, m) = (wide(title), wide(message));
        // SAFETY: both strings are NUL-terminated and outlive the call.
        unsafe {
            MessageBoxW(std::ptr::null_mut(), m.as_ptr(), t.as_ptr(), MB_OK | MB_ICONERROR);
        }
    }
}
