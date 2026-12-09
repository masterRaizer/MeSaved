//! MeSaved — Gecko edition.
//!
//! A supervisor for a portable, isolated Firefox ESR runtime. Double-click
//! and the browser opens: genuine Firefox UI (dark Proton), with MeSaved's
//! location picker in the toolbar. This process stays in the background and
//! owns everything around the browser:
//!
//! * the loopback proxy relay all traffic goes through (upstream switched
//!   live, kill switch when no exit is available);
//! * the token-protected control API the toolbar extension talks to;
//! * profile generation (`user.js`, userChrome, the extension package);
//! * the browser windows' own Windows taskbar identity;
//! * a clean shutdown when the last browser window closes.

#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod browser;
mod control;
mod core;
#[cfg(test)]
mod e2e;
mod ext;
mod gecko;
mod profile;
mod selftest;
mod ui;
mod win;

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::core::{Core, GeckoConfig};
use crate::gecko::Runtime;
use mesaved::{config, install_crypto_provider, logging};

/// How long the first connect may delay the browser window.
const INITIAL_CONNECT_TIMEOUT: Duration = Duration::from_secs(12);
/// Strict proxy-only mode gives the proxy longer before calling it dead.
const STRICT_CONNECT_TIMEOUT: Duration = Duration::from_secs(25);

/// Strict proxy-only mode: a profile whose proxy toggle is on does not get a
/// browser window unless the proxy answered (or the user said to go ahead).
fn needs_confirmation(profile: &core::GeckoProfile, status: core::Status) -> bool {
    profile.connected && profile.strict_proxy_only && status != core::Status::Connected
}

fn print_help() {
    println!(
        "MeSaved (Gecko edition) {}\n\n\
         USAGE:\n  \
         MeSaved-Gecko.exe [URL…]              open the browser (downloads Firefox ESR on first start)\n  \
         MeSaved-Gecko.exe --profile <name>    open (or create) an isolated profile\n  \
         MeSaved-Gecko.exe --open-blocked      if the saved proxy is dead, open anyway with all traffic blocked\n  \
         \x20                                     (to pick another location) instead of asking\n  \
         MeSaved-Gecko.exe --manager           optional control window: runtime, profiles, folders\n  \
         MeSaved-Gecko.exe --update-runtime    replace the runtime with the latest Firefox ESR\n  \
         MeSaved-Gecko.exe --self-test         verify the build without starting a browser (0 = pass)\n  \
         MeSaved-Gecko.exe --version           print the version\n\n\
         Data lives next to MeSaved-Gecko.exe when that folder is writable (runtime\\gecko, profiles-gecko, data),\n\
         else in %LOCALAPPDATA%\\MeSaved. Override with MESAVED_HOME.",
        env!("CARGO_PKG_VERSION")
    );
}

#[derive(Debug, Default, PartialEq)]
struct Options {
    profile: Option<String>,
    urls: Vec<String>,
    /// Skip the dead-proxy question: open with traffic blocked.
    open_blocked: bool,
}

fn parse_options(args: &[String]) -> Result<Options, String> {
    let mut opts = Options::default();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--profile" | "-P" => {
                let name = it.next().ok_or("--profile needs a name")?;
                if !profile::valid_profile_name(name) {
                    return Err(format!("“{name}” is not a usable profile name (letters, digits, spaces, - _ . ; at most 40)"));
                }
                opts.profile = Some(name.clone());
            }
            "--open-blocked" => opts.open_blocked = true,
            u if browser::is_web_url(u) => opts.urls.push(u.to_string()),
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    Ok(opts)
}

fn absolute(p: &Path) -> PathBuf {
    std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf())
}

/// If a supervisor already runs this profile, ask it for a new window.
async fn hand_over(profile_dir: &Path) -> bool {
    let Some((pid, port, token)) = browser::read_session_file(profile_dir) else { return false };
    if pid == std::process::id() || !mesaved::process::process_alive(pid) {
        return false;
    }
    matches!(control::request(port, Some(&token), "POST", "/api/window", None, &[]).await, Ok((200, _)))
}

/// Wait until the browser is really gone: the process we started has exited
/// and nothing holds the profile lock (Firefox may have restarted itself).
async fn wait_closed(mut child: std::process::Child, profile_dir: PathBuf) {
    let _ = tokio::task::spawn_blocking(move || child.wait()).await;
    tokio::time::sleep(Duration::from_millis(700)).await;
    while browser::profile_in_use(&profile_dir) {
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// Runs the browser session(s); returns the process exit code.
async fn supervise(runtime: Runtime, opts: Options) -> Result<i32, String> {
    let cfg_path = core::config_path();
    let target = opts.profile.clone().unwrap_or_else(|| GeckoConfig::load_from(&cfg_path).active_profile);
    if hand_over(&absolute(&profile::profile_dir(&target))).await {
        log::info!("profile “{target}” is already open; asked the running MeSaved for a new window");
        return Ok(0);
    }

    let core = Core::start(cfg_path, core::network_lookup()).await.map_err(|e| format!("cannot start the proxy relay: {e}"))?;
    core.set_runtime_label(&runtime.describe());
    core.activate_profile(&target)?;
    let token = ext::random_token();
    let control = control::ControlServer::start(core.clone(), token.clone()).await.map_err(|e| format!("cannot start the control API: {e}"))?;
    // No page may reach the control API through the relay, on any route.
    core.bridge.protect_loopback_port(control.port());
    if let Err(e) = profile::install_policies(&runtime.dir) {
        log::warn!("cannot write policies.json into the runtime: {e}");
    }
    let relaunch_exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("MeSaved-Gecko.exe"));
    let mut urls = opts.urls.clone();

    loop {
        let active = core.active_profile();
        let dir = absolute(&profile::profile_dir(&active.name));
        log::info!("profile “{}” → {}", active.name, dir.display());

        // Decide the route first: the region is baked into the profile.
        // Whatever happens here, the relay passes nothing until a proxy
        // answered (or the profile is set to a direct connection).
        let mut quit = false;
        let status = loop {
            let timeout = if active.strict_proxy_only { STRICT_CONNECT_TIMEOUT } else { INITIAL_CONNECT_TIMEOUT };
            let status = core.initial_route(timeout).await;
            if !needs_confirmation(&active, status) {
                break status;
            }
            let reason = match core.connection_message() {
                m if !m.is_empty() => m,
                _ => format!("the proxy did not answer within {} seconds", timeout.as_secs()),
            };
            log::warn!("strict proxy-only mode: the proxy of profile “{}” is not usable: {reason}", active.name);
            if opts.open_blocked {
                log::warn!("--open-blocked: opening the browser with all traffic blocked");
                break status;
            }
            let (name, why) = (active.name.clone(), reason.clone());
            match tokio::task::spawn_blocking(move || ui::ask_dead_proxy(&name, &why)).await.unwrap_or(ui::DeadProxyChoice::Quit) {
                ui::DeadProxyChoice::Retry => continue,
                ui::DeadProxyChoice::OpenBlocked => {
                    log::warn!("opening the browser with all traffic blocked, as chosen");
                    break status;
                }
                ui::DeadProxyChoice::Quit => {
                    quit = true;
                    break status;
                }
            }
        };
        if quit {
            log::info!("browser not started: the proxy is not usable (strict proxy-only mode)");
            control.stop();
            core.shutdown();
            return Ok(3);
        }
        if active.connected && status != core::Status::Connected {
            log::warn!("the proxy is not ready; the browser opens with all traffic blocked until it answers");
        }
        let env = core.env();
        core.set_launch_env(env.clone());
        core.reset_extension_seen();

        let session = ext::Session { port: control.port(), token: token.clone(), event: format!("mesaved:{}", &ext::random_token()[..32]), env: env.clone(), proxied: status != core::Status::Direct };
        let xpi = ext::build_xpi(&session)?;
        let settings = profile::LaunchSettings { relay_port: core.bridge.port(), control_port: control.port(), env: env.clone(), webrtc_disabled: active.webrtc_disabled };
        profile::write_profile(&dir, &settings, &xpi).map_err(|e| format!("cannot prepare the profile in {}: {e}", dir.display()))?;
        if let Err(e) = browser::write_session_file(&dir, control.port(), &token) {
            log::warn!("cannot write the session file: {e}");
        }

        let spec = browser::LaunchSpec { exe: runtime.exe.clone(), profile_dir: dir.clone(), timezone: env.timezone.clone(), urls: std::mem::take(&mut urls), headless: false };
        let child = browser::spawn(&spec).map_err(|e| format!("cannot start {}: {e}", runtime.exe.display()))?;
        let pid = child.id();
        log::info!("browser started (pid {pid}); relay 127.0.0.1:{} → {}", core.bridge.port(), core.bridge.upstream_label());

        #[cfg(windows)]
        let watcher = win::IdentityWatcher::start(runtime.exe.clone(), relaunch_exe.clone());
        #[cfg(not(windows))]
        let _ = &relaunch_exe;

        let closed = wait_closed(child, dir.clone());
        tokio::pin!(closed);
        let switch = tokio::select! {
            _ = &mut closed => false,
            _ = core.restart.notified() => true,
        };
        if switch {
            log::info!("profile switch requested; closing the browser");
            let owner = browser::lock_owner(&dir);
            let _ = tokio::task::spawn_blocking(move || {
                mesaved::process::terminate_tree(pid);
                if let Some(other) = owner.filter(|o| *o != pid) {
                    mesaved::process::terminate_tree(other);
                }
            })
            .await;
            if tokio::time::timeout(Duration::from_secs(25), &mut closed).await.is_err() {
                log::warn!("the browser did not close in time");
            }
        }
        #[cfg(windows)]
        drop(watcher);
        let _ = std::fs::remove_file(browser::session_file(&dir));

        match core.take_pending_profile() {
            Some(next) if switch => {
                core.activate_profile(&next)?;
                continue;
            }
            _ => break,
        }
    }

    log::info!("browser closed; stopping the relay and the control API");
    control.stop();
    core.shutdown();
    Ok(0)
}

fn run_browser(opts: Options, force_update: bool) -> i32 {
    install_crypto_provider();
    if let Err(e) = config::ensure_dirs() {
        eprintln!("cannot create data directories in {}: {e}", config::home_dir().display());
    }
    logging::init(&config::data_dir().join("mesaved-gecko.log"));
    log::info!("MeSaved Gecko edition {} starting (data: {})", env!("CARGO_PKG_VERSION"), config::home_dir().display());
    #[cfg(windows)]
    win::set_process_identity();

    let runtime = match Runtime::locate().filter(|_| !force_update) {
        Some(rt) => rt,
        None if std::env::var_os("MESAVED_GECKO_DIR").is_some() => {
            ui::show_error("MeSaved", "MESAVED_GECKO_DIR does not contain a Firefox executable.");
            return 2;
        }
        None if cfg!(not(windows)) => {
            ui::show_error("MeSaved", "The portable runtime is Firefox ESR for Windows. On this system, point MESAVED_GECKO_DIR at a Firefox ESR folder.");
            return 2;
        }
        None => match ui::install_runtime_with_splash() {
            Some(rt) => rt,
            None => {
                log::info!("runtime setup was cancelled");
                return 1;
            }
        },
    };
    if force_update {
        log::info!("runtime updated: {}", runtime.describe());
        return 0;
    }
    log::info!("runtime: {} in {}", runtime.describe(), runtime.dir.display());

    let rt = match tokio::runtime::Builder::new_multi_thread().worker_threads(4).thread_name("mesaved-io").enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            ui::show_error("MeSaved", &format!("Cannot start the async runtime: {e}"));
            return 2;
        }
    };
    let result = rt.block_on(supervise(runtime, opts));
    rt.shutdown_timeout(Duration::from_secs(2));
    match result {
        Ok(code) => code,
        Err(e) => {
            ui::show_error("MeSaved", &e);
            1
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let has = |names: &[&str]| args.iter().any(|a| names.contains(&a.as_str()));
    if has(&["--self-test", "/selftest"]) {
        install_crypto_provider();
        std::process::exit(selftest::run());
    }
    if has(&["--version", "-V"]) {
        mesaved::attach_parent_console();
        println!("MeSaved (Gecko edition) {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    if has(&["--help", "-h", "/?"]) {
        mesaved::attach_parent_console();
        print_help();
        return;
    }
    if has(&["--manager"]) {
        install_crypto_provider();
        let _ = config::ensure_dirs();
        logging::init(&config::data_dir().join("mesaved-gecko.log"));
        #[cfg(windows)]
        win::set_process_identity();
        if let Err(e) = ui::run_manager() {
            log::error!("manager window failed: {e}");
            std::process::exit(1);
        }
        return;
    }
    let force_update = has(&["--update-runtime"]);
    let rest: Vec<String> = args.into_iter().filter(|a| a != "--update-runtime").collect();
    let opts = match parse_options(&rest) {
        Ok(o) => o,
        Err(e) => {
            mesaved::attach_parent_console();
            eprintln!("{e}\n");
            print_help();
            std::process::exit(2);
        }
    };
    std::process::exit(run_browser(opts, force_update));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn strict_mode_gates_the_launch_on_a_working_proxy() {
        use crate::core::{GeckoProfile, Status};
        let proxied = GeckoProfile { connected: true, ..GeckoProfile::named("Shop TR") };
        assert!(proxied.strict_proxy_only, "on by default");
        assert!(!needs_confirmation(&proxied, Status::Connected));
        assert!(needs_confirmation(&proxied, Status::Blocked));
        assert!(needs_confirmation(&proxied, Status::Connecting));
        // Strict mode off: the browser may open, with traffic blocked by the relay.
        let relaxed = GeckoProfile { strict_proxy_only: false, ..proxied.clone() };
        assert!(!needs_confirmation(&relaxed, Status::Blocked));
        // No proxy wanted: nothing to gate.
        assert!(!needs_confirmation(&GeckoProfile::named("local"), Status::Direct));

        let text = ui::dead_proxy_text("Shop TR", "No working proxy");
        assert!(text.contains("Shop TR") && text.contains("No working proxy") && text.contains("Strict proxy-only mode"), "{text}");
        assert_eq!(parse_options(&args(&["--open-blocked"])).unwrap().open_blocked, true);
        assert_eq!(parse_options(&args(&[])).unwrap().open_blocked, false);
    }

    #[test]
    fn options_accept_profiles_and_web_urls_only() {
        assert_eq!(parse_options(&args(&[])).unwrap(), Options::default());
        let o = parse_options(&args(&["--profile", "Shop TR", "https://example.com/tr"])).unwrap();
        assert_eq!(o.profile.as_deref(), Some("Shop TR"));
        assert_eq!(o.urls, ["https://example.com/tr"]);
        assert!(parse_options(&args(&["--profile"])).is_err());
        assert!(parse_options(&args(&["--profile", "../x"])).is_err());
        // Nothing is forwarded to Firefox's own command line.
        for bad in ["-marionette", "--remote-debugging-port=9222", "file:///c:/x", "about:config", "-headless"] {
            assert!(parse_options(&args(&[bad])).is_err(), "{bad}");
        }
    }
}
