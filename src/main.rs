//! MeSaved — isolated Localization & Geo-QA Browser Manager for Windows 11.
//!
//! Launches Chromium profiles with isolated `--user-data-dir`s behind a local
//! authenticating proxy relay, with DNS/WebRTC leak protection and the
//! browser's timezone, language and geolocation synchronized to the proxy's
//! GeoIP region.

#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod browser;
#[cfg(test)]
mod e2e;
mod config;
mod extensions;
mod geoip;
mod helper_ext;
mod icon;
mod locale;
mod locations;
mod logging;
mod proxy;
mod secret;
mod selftest;
mod session;
mod ui;

/// Install the `ring` rustls crypto provider once (used by reqwest and the
/// relay's TLS connections to HTTPS proxies).
pub fn install_crypto_provider() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        // `ring` builds with plain cc on MSVC and MinGW (aws-lc-rs would need
        // CMake/NASM); it is deprecated only for lacking post-quantum key exchange.
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

fn print_help() {
    println!(
        "MeSaved {}\n\nUSAGE:\n  MeSaved.exe              start the desktop application\n  MeSaved.exe --self-test  verify icon, helper extension and proxy relay, then exit (0 = pass)\n  MeSaved.exe --launch \"<profile>\"  launch one profile without the GUI and wait for it to close\n  MeSaved.exe --version    print the version\n\nData directory: next to MeSaved.exe when writable, else %LOCALAPPDATA%\\MeSaved (override with MESAVED_HOME).",
        env!("CARGO_PKG_VERSION")
    );
}

/// `MeSaved.exe --launch "<profile name or id>"`: start one profile without
/// the GUI (desktop shortcuts, scripted QA runs) and wait until the browser
/// closes. Exit code 0 when the session ran, 1 when it failed.
fn cli_launch(target: Option<&str>) -> i32 {
    #[cfg(windows)]
    unsafe {
        windows_sys::Win32::System::Console::AttachConsole(windows_sys::Win32::System::Console::ATTACH_PARENT_PROCESS);
    }
    let Some(target) = target.filter(|t| !t.starts_with("--")) else {
        eprintln!("usage: MeSaved.exe --launch \"<profile name or id>\"");
        return 2;
    };
    let _ = config::ensure_dirs();
    logging::init();
    let cfg = config::AppConfig::load();
    let Some(profile) = cfg.profiles.iter().find(|p| p.id == target || p.name.eq_ignore_ascii_case(target)).cloned() else {
        eprintln!("no profile named {target:?}; available: {}", cfg.profiles.iter().map(|p| p.name.as_str()).collect::<Vec<_>>().join(", "));
        return 2;
    };
    let browser = cfg
        .settings
        .browser_path
        .as_deref()
        .and_then(browser::BrowserInstall::from_path)
        .or_else(|| browser::detect().into_iter().next());
    let Some(browser) = browser else {
        eprintln!("no Chromium found — open MeSaved and download portable Chromium first");
        return 2;
    };
    let extension_dirs = profile.extensions.iter().filter_map(|id| cfg.extension(id).map(|e| e.path.clone())).collect();
    let candidates = match locations::candidates(&cfg, &profile) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    println!("[{}] location: {} ({} candidate proxy(s))", profile.name, locations::describe(&cfg, &profile.location), candidates.len());
    let rt = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("cannot start async runtime: {e}");
            return 2;
        }
    };
    let sessions = session::SessionManager::new(rt.handle().clone());
    let id = profile.id.clone();
    let name = profile.name.clone();
    if let Err(e) = sessions.launch(session::LaunchRequest { profile, candidates, browser, extension_dirs }) {
        eprintln!("{e}");
        return 1;
    }
    let mut last = String::new();
    loop {
        std::thread::sleep(std::time::Duration::from_millis(200));
        let Some(st) = sessions.get(&id) else { continue };
        let line = match &st.phase {
            session::Phase::Starting(m) => m.clone(),
            session::Phase::Running => {
                let region = st.region.as_ref().map(|r| format!("{} · {}", r.timezone, r.locale)).unwrap_or_default();
                let geo = st.geo.as_ref().map(|g| format!(" · exit {} · network {}", g.summary(), g.network_summary())).unwrap_or_default();
                format!("running (pid {}) · {region}{geo}", st.pid.unwrap_or(0))
            }
            other => format!("{other:?}"),
        };
        if line != last {
            println!("[{name}] {line}");
            for w in &st.warnings {
                println!("[{name}] warning: {w}");
            }
            last = line;
        }
        if !st.phase.is_active() {
            // Remember the detected region like the GUI does.
            let mut cfg = config::AppConfig::load();
            if let Some(p) = cfg.profile_mut(&id) {
                p.last_launched_at = Some(config::now_unix());
                if st.geo.is_some() {
                    p.last_geo = st.geo.clone();
                }
                let _ = cfg.save();
            }
            return if matches!(st.phase, session::Phase::Failed(_)) { 1 } else { 0 };
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--self-test" || a == "/selftest") {
        install_crypto_provider();
        std::process::exit(selftest::run());
    }
    if args.iter().any(|a| a == "--version" || a == "-V") {
        #[cfg(windows)]
        unsafe {
            windows_sys::Win32::System::Console::AttachConsole(windows_sys::Win32::System::Console::ATTACH_PARENT_PROCESS);
        }
        println!("MeSaved {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    if args.iter().any(|a| a == "--help" || a == "-h" || a == "/?") {
        #[cfg(windows)]
        unsafe {
            windows_sys::Win32::System::Console::AttachConsole(windows_sys::Win32::System::Console::ATTACH_PARENT_PROCESS);
        }
        print_help();
        return;
    }

    if let Some(pos) = args.iter().position(|a| a == "--launch") {
        install_crypto_provider();
        std::process::exit(cli_launch(args.get(pos + 1).map(String::as_str)));
    }

    install_crypto_provider();
    if let Err(e) = config::ensure_dirs() {
        eprintln!("cannot create data directories in {}: {e}", config::home_dir().display());
    }
    logging::init();
    log::info!("MeSaved {} starting (data: {})", env!("CARGO_PKG_VERSION"), config::home_dir().display());

    let rt = match tokio::runtime::Builder::new_multi_thread().worker_threads(4).thread_name("mesaved-io").enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            log::error!("cannot start async runtime: {e}");
            std::process::exit(2);
        }
    };
    if let Err(e) = ui::run(rt) {
        log::error!("UI error: {e}");
        std::process::exit(1);
    }
}
