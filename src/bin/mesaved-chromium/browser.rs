//! Chromium runtime: detection, portable download, profile preparation,
//! command-line construction and process control.
//!
//! Sessions are launched as ordinary desktop browsers: no automation
//! switches, no remote-debugging port, no DevTools attachment.

use std::fs;
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use mesaved::config::{runtime_dir, RegionSettings};
use mesaved::locale::accept_languages;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Switches that would mark the session as automated or expose a control
/// channel. MeSaved never passes them; tests assert this.
pub const FORBIDDEN_SWITCHES: &[&str] = &[
    "--enable-automation",
    "--remote-debugging-port",
    "--remote-debugging-pipe",
    "--remote-debugging-address",
    "--headless",
    "--test-type",
    "--disable-blink-features",
    "--auto-open-devtools-for-tabs",
    "--no-sandbox",
];

/// Host-resolver rule that blocks every local DNS lookup except the relay.
pub const HOST_RESOLVER_RULES: &str = "MAP * ~NOTFOUND , EXCLUDE 127.0.0.1";

// ---------------------------------------------------------------------------
// Detection
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowserKind {
    Portable,
    Chromium,
    Ungoogled,
    Chrome,
    ChromeBeta,
    ChromeDev,
    ChromeCanary,
    Custom,
}

impl BrowserKind {
    pub fn label(self) -> &'static str {
        match self {
            BrowserKind::Portable => "Portable Chromium (MeSaved runtime)",
            BrowserKind::Chromium => "Chromium",
            BrowserKind::Ungoogled => "Ungoogled Chromium",
            BrowserKind::Chrome => "Google Chrome",
            BrowserKind::ChromeBeta => "Google Chrome Beta",
            BrowserKind::ChromeDev => "Google Chrome Dev",
            BrowserKind::ChromeCanary => "Google Chrome Canary",
            BrowserKind::Custom => "Custom browser",
        }
    }

    /// Branded Google Chrome (137+) ignores `--load-extension`, which the
    /// helper extension and custom unpacked extensions rely on.
    pub fn is_branded_chrome(self) -> bool {
        matches!(self, BrowserKind::Chrome | BrowserKind::ChromeBeta | BrowserKind::ChromeDev | BrowserKind::ChromeCanary)
    }

    fn rank(self) -> u8 {
        match self {
            BrowserKind::Custom => 0,
            BrowserKind::Portable => 1,
            BrowserKind::Ungoogled => 2,
            BrowserKind::Chromium => 3,
            BrowserKind::Chrome => 4,
            BrowserKind::ChromeBeta => 5,
            BrowserKind::ChromeDev => 6,
            BrowserKind::ChromeCanary => 7,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserInstall {
    pub path: PathBuf,
    pub kind: BrowserKind,
    pub version: Option<String>,
}

impl BrowserInstall {
    pub fn from_path(path: &Path) -> Option<BrowserInstall> {
        if !path.is_file() {
            return None;
        }
        Some(BrowserInstall { path: path.to_path_buf(), kind: classify(path), version: detect_version(path) })
    }

    pub fn major_version(&self) -> Option<u32> {
        self.version.as_deref()?.split('.').next()?.parse().ok()
    }

    pub fn describe(&self) -> String {
        format!("{} {}", self.kind.label(), self.version.as_deref().unwrap_or("(unknown version)"))
    }
}

fn classify(path: &Path) -> BrowserKind {
    let p = path.to_string_lossy().to_ascii_lowercase().replace('\\', "/");
    let rt = runtime_dir().to_string_lossy().to_ascii_lowercase().replace('\\', "/");
    if p.starts_with(&rt) {
        BrowserKind::Portable
    } else if p.contains("ungoogled") {
        BrowserKind::Ungoogled
    } else if p.contains("chrome sxs") || p.contains("canary") {
        BrowserKind::ChromeCanary
    } else if p.contains("chrome beta") || p.contains("chrome-beta") {
        BrowserKind::ChromeBeta
    } else if p.contains("chrome dev") || p.contains("chrome-unstable") {
        BrowserKind::ChromeDev
    } else if p.contains("google/chrome") || p.contains("google-chrome") || p.contains("google chrome") {
        BrowserKind::Chrome
    } else if p.contains("chromium") || p.contains("chrome-win") || p.contains("chrome-linux") {
        BrowserKind::Chromium
    } else {
        BrowserKind::Custom
    }
}

fn is_version(s: &str) -> bool {
    let parts: Vec<&str> = s.split('.').collect();
    parts.len() == 4 && parts.iter().all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
}

fn version_key(v: &str) -> Vec<u32> {
    v.split('.').map(|p| p.parse().unwrap_or(0)).collect()
}

/// Version from sibling `<version>/` folders or `<version>.manifest` files
/// (Windows layout), or `--version` output elsewhere.
pub fn detect_version(exe: &Path) -> Option<String> {
    let dir = exe.parent()?;
    let mut best: Option<String> = None;
    if let Ok(rd) = fs::read_dir(dir) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            let cand = name.strip_suffix(".manifest").unwrap_or(&name).to_string();
            if is_version(&cand) && best.as_ref().is_none_or(|b| version_key(&cand) > version_key(b)) {
                best = Some(cand);
            }
        }
    }
    if best.is_some() {
        return best;
    }
    #[cfg(not(windows))]
    {
        // Never let a misbehaving executable block detection.
        use std::io::Read;
        let mut child = Command::new(exe).arg("--version").stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            match child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) if std::time::Instant::now() < deadline => std::thread::sleep(std::time::Duration::from_millis(50)),
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
            }
        }
        let mut text = String::new();
        child.stdout.take()?.read_to_string(&mut text).ok()?;
        return text.split_whitespace().find(|w| is_version(w)).map(str::to_string);
    }
    #[cfg(windows)]
    None
}

fn candidate_paths() -> Vec<PathBuf> {
    let mut v = Vec::new();
    // Portable runtimes first.
    if let Ok(rd) = fs::read_dir(runtime_dir()) {
        let mut dirs: Vec<PathBuf> = rd.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
        dirs.sort();
        dirs.reverse();
        for d in dirs {
            for sub in ["chrome-win", "chrome-win64", "chrome-linux", "chrome-linux64", "."] {
                for exe in ["chrome.exe", "chrome"] {
                    v.push(d.join(sub).join(exe));
                }
            }
        }
    }
    #[cfg(windows)]
    {
        let env = |k: &str| std::env::var_os(k).map(PathBuf::from);
        let roots: Vec<PathBuf> = ["LOCALAPPDATA", "PROGRAMFILES", "PROGRAMFILES(X86)", "PROGRAMW6432"].iter().filter_map(|k| env(k)).collect();
        for rel in [
            r"Chromium\Application\chrome.exe",
            r"ungoogled-chromium\Application\chrome.exe",
            r"Google\Chrome\Application\chrome.exe",
            r"Google\Chrome Beta\Application\chrome.exe",
            r"Google\Chrome Dev\Application\chrome.exe",
            r"Google\Chrome SxS\Application\chrome.exe",
        ] {
            for r in &roots {
                v.push(r.join(rel));
            }
        }
        for hive in ["HKCU", "HKLM"] {
            if let Some(p) = reg_app_path(hive) {
                v.push(p);
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        for app in ["Chromium", "Google Chrome", "Google Chrome Beta", "Google Chrome Canary"] {
            v.push(PathBuf::from(format!("/Applications/{app}.app/Contents/MacOS/{app}")));
        }
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        for name in ["chromium", "chromium-browser", "ungoogled-chromium", "google-chrome", "google-chrome-stable", "google-chrome-beta"] {
            if let Some(path) = std::env::var_os("PATH") {
                for dir in std::env::split_paths(&path) {
                    v.push(dir.join(name));
                }
            }
        }
    }
    v
}

#[cfg(windows)]
fn reg_app_path(hive: &str) -> Option<PathBuf> {
    use std::os::windows::process::CommandExt;
    let key = format!(r"{hive}\SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths\chrome.exe");
    let out = Command::new("reg").args(["query", &key, "/ve"]).creation_flags(CREATE_NO_WINDOW).output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text.lines().find(|l| l.contains("REG_SZ"))?;
    let val = line.split("REG_SZ").nth(1)?.trim().trim_matches('"');
    Some(PathBuf::from(val))
}

/// All browsers found on this machine, best candidates first, de-duplicated.
pub fn detect() -> Vec<BrowserInstall> {
    let mut found: Vec<BrowserInstall> = Vec::new();
    for p in candidate_paths() {
        let canon = fs::canonicalize(&p).unwrap_or(p.clone());
        if found.iter().any(|f| fs::canonicalize(&f.path).unwrap_or(f.path.clone()) == canon) {
            continue;
        }
        if let Some(b) = BrowserInstall::from_path(&p) {
            found.push(b);
        }
    }
    found.sort_by_key(|b| b.kind.rank());
    found
}

// ---------------------------------------------------------------------------
// Portable Chromium download
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
pub struct DownloadProgress {
    pub downloaded: AtomicU64,
    pub total: AtomicU64,
    pub stage: Mutex<String>,
}

impl DownloadProgress {
    fn set_stage(&self, s: impl Into<String>) {
        let s = s.into();
        log::info!("portable Chromium: {s}");
        *self.stage.lock().unwrap() = s;
    }
    pub fn fraction(&self) -> Option<f32> {
        let t = self.total.load(Ordering::Relaxed);
        (t > 0).then(|| self.downloaded.load(Ordering::Relaxed) as f32 / t as f32)
    }
}

struct SnapshotPlatform {
    dir: &'static str,
    zip: &'static str,
    exe: &'static str,
    cft: &'static str,
}

fn snapshot_platform() -> SnapshotPlatform {
    if cfg!(windows) {
        SnapshotPlatform { dir: "Win_x64", zip: "chrome-win.zip", exe: "chrome.exe", cft: "win64" }
    } else if cfg!(target_os = "macos") {
        SnapshotPlatform { dir: "Mac", zip: "chrome-mac.zip", exe: "Chromium", cft: "mac-x64" }
    } else {
        SnapshotPlatform { dir: "Linux_x64", zip: "chrome-linux.zip", exe: "chrome", cft: "linux64" }
    }
}

const SNAPSHOT_BASE: &str = "https://commondatastorage.googleapis.com/chromium-browser-snapshots";
const CFT_JSON: &str = "https://googlechromelabs.github.io/chrome-for-testing/last-known-good-versions-with-downloads.json";

/// Download the latest open-source Chromium snapshot into `./runtime/`
/// (falling back to the Chrome-for-Testing stable build).
pub async fn download_portable(progress: Arc<DownloadProgress>) -> Result<BrowserInstall, String> {
    mesaved::install_crypto_provider();
    let client = reqwest::Client::builder()
        .user_agent(concat!("MeSaved/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(std::time::Duration::from_secs(20))
        .build()
        .map_err(|e| e.to_string())?;
    let plat = snapshot_platform();
    fs::create_dir_all(runtime_dir()).map_err(|e| e.to_string())?;

    progress.set_stage("Looking up latest Chromium snapshot…");
    let primary: Result<(String, String), String> = async {
        let rev = client
            .get(format!("{SNAPSHOT_BASE}/{}/LAST_CHANGE", plat.dir))
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|e| e.to_string())?
            .text()
            .await
            .map_err(|e| e.to_string())?;
        let rev = rev.trim().to_string();
        if rev.is_empty() || !rev.chars().all(|c| c.is_ascii_digit()) {
            return Err(format!("unexpected LAST_CHANGE value {rev:?}"));
        }
        Ok((format!("{SNAPSHOT_BASE}/{}/{rev}/{}", plat.dir, plat.zip), format!("chromium-r{rev}")))
    }
    .await;

    let (url, name) = match primary {
        Ok(v) => v,
        Err(e) => {
            log::warn!("snapshot lookup failed ({e}); trying Chrome for Testing");
            progress.set_stage("Snapshot unavailable, using Chrome for Testing stable…");
            let v: Value = client.get(CFT_JSON).send().await.map_err(|e| e.to_string())?.json().await.map_err(|e| e.to_string())?;
            let stable = &v["channels"]["Stable"];
            let ver = stable["version"].as_str().unwrap_or("stable").to_string();
            let url = stable["downloads"]["chrome"]
                .as_array()
                .and_then(|a| a.iter().find(|d| d["platform"] == plat.cft))
                .and_then(|d| d["url"].as_str())
                .ok_or("Chrome for Testing has no build for this platform")?
                .to_string();
            (url, format!("cft-{ver}"))
        }
    };

    let dest = runtime_dir().join(&name);
    if let Some(existing) = find_exe(&dest, plat.exe) {
        progress.set_stage(format!("Already installed: {name}"));
        return BrowserInstall::from_path(&existing).ok_or_else(|| "installed runtime is not usable".into());
    }

    progress.set_stage(format!("Downloading {name}…"));
    let zip_path = runtime_dir().join(format!("{name}.zip.part"));
    {
        let mut resp = client.get(&url).send().await.and_then(|r| r.error_for_status()).map_err(|e| format!("download failed: {e}"))?;
        progress.total.store(resp.content_length().unwrap_or(0), Ordering::Relaxed);
        progress.downloaded.store(0, Ordering::Relaxed);
        let mut file = tokio::fs::File::create(&zip_path).await.map_err(|e| e.to_string())?;
        use tokio::io::AsyncWriteExt;
        while let Some(chunk) = resp.chunk().await.map_err(|e| format!("download interrupted: {e}"))? {
            file.write_all(&chunk).await.map_err(|e| e.to_string())?;
            progress.downloaded.fetch_add(chunk.len() as u64, Ordering::Relaxed);
        }
        file.flush().await.map_err(|e| e.to_string())?;
    }

    progress.set_stage("Extracting…");
    let staging = runtime_dir().join(format!("{name}.extracting"));
    let zp = zip_path.clone();
    let st = staging.clone();
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        if st.exists() {
            fs::remove_dir_all(&st).map_err(|e| e.to_string())?;
        }
        let f = fs::File::open(&zp).map_err(|e| e.to_string())?;
        let mut archive = zip::ZipArchive::new(io::BufReader::new(f)).map_err(|e| format!("bad archive: {e}"))?;
        archive.extract(&st).map_err(|e| format!("extract failed: {e}"))?;
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())??;
    let _ = fs::remove_file(&zip_path);
    fs::rename(&staging, &dest).map_err(|e| format!("cannot finalize runtime: {e}"))?;

    let exe = find_exe(&dest, plat.exe).ok_or("downloaded archive does not contain a Chromium executable")?;
    progress.set_stage(format!("Installed {name}"));
    BrowserInstall::from_path(&exe).ok_or_else(|| "downloaded runtime is not usable".into())
}

fn find_exe(root: &Path, exe: &str) -> Option<PathBuf> {
    fn walk(dir: &Path, exe: &str, depth: u32) -> Option<PathBuf> {
        let direct = dir.join(exe);
        if direct.is_file() {
            return Some(direct);
        }
        if depth == 0 {
            return None;
        }
        for e in fs::read_dir(dir).ok()?.flatten() {
            if e.path().is_dir() {
                if let Some(p) = walk(&e.path(), exe, depth - 1) {
                    return Some(p);
                }
            }
        }
        None
    }
    walk(root, exe, 4)
}

// ---------------------------------------------------------------------------
// Profile preparation
// ---------------------------------------------------------------------------

fn set_path(root: &mut Value, path: &str, val: Value) {
    let mut cur = root;
    let parts: Vec<&str> = path.split('.').collect();
    for (i, key) in parts.iter().enumerate() {
        if !cur.is_object() {
            *cur = json!({});
        }
        let obj = cur.as_object_mut().unwrap();
        if i == parts.len() - 1 {
            obj.insert((*key).to_string(), val);
            return;
        }
        cur = obj.entry((*key).to_string()).or_insert_with(|| json!({}));
    }
}

fn read_json(path: &Path) -> Value {
    fs::read_to_string(path).ok().and_then(|t| serde_json::from_str(&t).ok()).filter(Value::is_object).unwrap_or_else(|| json!({}))
}

fn write_json(path: &Path, v: &Value) -> io::Result<()> {
    if let Some(p) = path.parent() {
        fs::create_dir_all(p)?;
    }
    fs::write(path, serde_json::to_vec(v).map_err(io::Error::other)?)
}

/// Seed `Default/Preferences` and `Local State` so the profile's languages,
/// WebRTC policy, geolocation permission and UI locale match the region.
pub fn prepare_profile(user_data_dir: &Path, profile_name: &str, region: &RegionSettings, geolocation: bool, proxied: bool) -> io::Result<()> {
    let prefs_path = user_data_dir.join("Default").join("Preferences");
    let mut prefs = read_json(&prefs_path);
    let langs = accept_languages(&region.locale);
    set_path(&mut prefs, "intl.accept_languages", json!(langs));
    set_path(&mut prefs, "intl.selected_languages", json!(langs));
    set_path(&mut prefs, "spellcheck.dictionaries", json!([region.locale]));
    set_path(&mut prefs, "webrtc.ip_handling_policy", json!(crate::helper_ext::WEBRTC_POLICY));
    set_path(&mut prefs, "webrtc.multiple_routes_enabled", json!(false));
    set_path(&mut prefs, "webrtc.nonproxied_udp_enabled", json!(false));
    set_path(&mut prefs, "profile.name", json!(profile_name));
    set_path(&mut prefs, "profile.exit_type", json!("Normal"));
    set_path(&mut prefs, "profile.exited_cleanly", json!(true));
    set_path(&mut prefs, "browser.check_default_browser", json!(false));
    set_path(&mut prefs, "translate.enabled", json!(false));
    // Geolocation answers come from the region (helper extension); allow so
    // the Permissions API state is consistent with the delivered positions.
    set_path(&mut prefs, "profile.default_content_setting_values.geolocation", json!(if geolocation { 1 } else { 0 }));
    if proxied {
        // No speculative DNS lookups or connections ahead of a navigation.
        set_path(&mut prefs, "net.network_prediction_options", json!(NETWORK_PREDICTION_NEVER));
        set_path(&mut prefs, "dns_prefetching.enabled", json!(false));
    }
    write_json(&prefs_path, &prefs)?;

    let ls_path = user_data_dir.join("Local State");
    let mut ls = read_json(&ls_path);
    if proxied {
        // Chromium's own resolvers (DNS-over-HTTPS, the built-in async client)
        // would talk to DNS servers directly; names are resolved by the proxy.
        set_path(&mut ls, "dns_over_https.mode", json!("off"));
        set_path(&mut ls, "dns_over_https.templates", json!(""));
        set_path(&mut ls, "async_dns.enabled", json!(false));
    }
    set_path(&mut ls, "intl.app_locale", json!(region.locale));
    set_path(&mut ls, "browser.has_seen_welcome_page", json!(true));
    write_json(&ls_path, &ls)
}

// ---------------------------------------------------------------------------
// Command line
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct LaunchSpec {
    pub exe: PathBuf,
    pub kind: BrowserKind,
    pub user_data_dir: PathBuf,
    /// Local relay address (`None` = direct connection, no proxy flags).
    pub relay: Option<SocketAddr>,
    pub region: RegionSettings,
    /// Helper extension first, then the profile's library extensions.
    pub extension_dirs: Vec<PathBuf>,
    pub start_url: Option<String>,
}

/// `net.network_prediction_options`: 2 = never predict (no prefetch / preconnect).
pub const NETWORK_PREDICTION_NEVER: u8 = 2;

/// Send loopback requests to the proxy too (Chromium bypasses it for them by
/// default), where the relay refuses them: pages cannot scan this machine.
pub const PROXY_BYPASS_NONE: &str = "--proxy-bypass-list=<-loopback>";

/// Added whenever a proxy is in use, so that nothing leaves beside it:
/// no UDP transport, no loopback bypass, and none of Chromium's own
/// background services (component and extension updates, variations,
/// domain-reliability uploads, account sync, metrics uploads).
pub const STRICT_EGRESS_SWITCHES: [&str; 7] = [
    "--disable-quic",
    PROXY_BYPASS_NONE,
    "--disable-background-networking",
    "--disable-component-update",
    "--disable-domain-reliability",
    "--disable-sync",
    "--metrics-recording-only",
];

/// Features switched off whenever a proxy is in use: both resolve names
/// without going through the proxy.
pub const STRICT_EGRESS_DISABLED_FEATURES: [&str; 2] = ["AsyncDns", "DnsOverHttpsUpgrade"];

/// Check that `args` (as produced for a proxied launch) contain every
/// strict-egress switch and point at `relay` only.
pub fn verify_strict_egress_args(args: &[String], relay: SocketAddr) -> Result<String, String> {
    let has = |x: &str| args.iter().any(|a| a == x);
    for switch in STRICT_EGRESS_SWITCHES {
        if !has(switch) {
            return Err(format!("missing {switch}"));
        }
    }
    for required in [
        format!("--proxy-server=http://{relay}"),
        format!("--host-resolver-rules={HOST_RESOLVER_RULES}"),
        "--force-webrtc-ip-handling-policy=disable_non_proxied_udp".to_string(),
    ] {
        if !has(&required) {
            return Err(format!("missing {required}"));
        }
    }
    let features: Vec<&String> = args.iter().filter(|a| a.starts_with("--disable-features=")).collect();
    if features.len() != 1 {
        return Err(format!("expected exactly one --disable-features switch (a second one would override the first), found {}", features.len()));
    }
    for f in STRICT_EGRESS_DISABLED_FEATURES {
        if !features[0]["--disable-features=".len()..].split(',').any(|x| x == f) {
            return Err(format!("feature {f} is not disabled"));
        }
    }
    if args.iter().any(|a| a.starts_with("--proxy-bypass-list=") && a != PROXY_BYPASS_NONE || a.starts_with("--no-proxy-server") || a.starts_with("--proxy-pac-url") || a.starts_with("--proxy-auto-detect")) {
        return Err("a switch weakens the proxy rule".into());
    }
    Ok(format!(
        "{} + <-loopback>, resolver rules, WebRTC policy, features off: {}",
        STRICT_EGRESS_SWITCHES.iter().filter(|s| **s != PROXY_BYPASS_NONE).copied().collect::<Vec<_>>().join(" "),
        STRICT_EGRESS_DISABLED_FEATURES.join(",")
    ))
}

/// Check the strict-egress settings `prepare_profile` writes for a proxied profile.
pub fn verify_strict_egress_prefs(user_data_dir: &Path) -> Result<String, String> {
    let prefs = read_json(&user_data_dir.join("Default").join("Preferences"));
    let ls = read_json(&user_data_dir.join("Local State"));
    let checks = [
        ("Preferences net.network_prediction_options", &prefs["net"]["network_prediction_options"], json!(NETWORK_PREDICTION_NEVER)),
        ("Preferences dns_prefetching.enabled", &prefs["dns_prefetching"]["enabled"], json!(false)),
        ("Preferences webrtc.ip_handling_policy", &prefs["webrtc"]["ip_handling_policy"], json!(crate::helper_ext::WEBRTC_POLICY)),
        ("Preferences webrtc.nonproxied_udp_enabled", &prefs["webrtc"]["nonproxied_udp_enabled"], json!(false)),
        ("Local State dns_over_https.mode", &ls["dns_over_https"]["mode"], json!("off")),
        ("Local State async_dns.enabled", &ls["async_dns"]["enabled"], json!(false)),
    ];
    for (name, got, want) in &checks {
        if *got != want {
            return Err(format!("{name} is {got}, expected {want}"));
        }
    }
    Ok("DoH off, async DNS off, no prefetch/preconnect, WebRTC non-proxied UDP off".into())
}

pub fn build_args(spec: &LaunchSpec) -> Vec<String> {
    let mut a = vec![
        format!("--user-data-dir={}", spec.user_data_dir.display()),
        "--profile-directory=Default".into(),
        "--no-first-run".into(),
        "--no-default-browser-check".into(),
        format!("--lang={}", spec.region.locale),
        format!("--accept-lang={}", accept_languages(&spec.region.locale)),
        "--force-webrtc-ip-handling-policy=disable_non_proxied_udp".into(),
    ];
    // Chromium honours only the last --disable-features switch: collect, emit once.
    let mut disabled_features: Vec<&str> = Vec::new();
    if let Some(relay) = spec.relay {
        a.push(format!("--proxy-server=http://{relay}"));
        a.push(format!("--host-resolver-rules={HOST_RESOLVER_RULES}"));
        a.extend(STRICT_EGRESS_SWITCHES.iter().map(|s| s.to_string()));
        disabled_features.extend(STRICT_EGRESS_DISABLED_FEATURES);
    }
    if !spec.extension_dirs.is_empty() {
        let list: Vec<String> = spec.extension_dirs.iter().map(|p| p.display().to_string()).collect();
        a.push(format!("--load-extension={}", list.join(",")));
        if spec.kind.is_branded_chrome() {
            // Re-enables --load-extension on Chrome builds that still honour it.
            disabled_features.push("DisableLoadExtensionCommandLineSwitch");
        }
    }
    if !disabled_features.is_empty() {
        a.push(format!("--disable-features={}", disabled_features.join(",")));
    }
    if let Some(url) = spec.start_url.as_ref().filter(|u| !u.trim().is_empty()) {
        a.push(url.trim().to_string());
    }
    a
}

/// Environment for the browser process: `TZ` (honoured by Chromium's ICU on
/// Linux/macOS; on Windows the helper extension applies the zone) and `LANG`.
pub fn build_env(spec: &LaunchSpec) -> Vec<(String, String)> {
    vec![
        ("TZ".into(), spec.region.timezone.clone()),
        ("LANG".into(), format!("{}.UTF-8", spec.region.locale.replace('-', "_"))),
        ("LANGUAGE".into(), spec.region.locale.replace('-', "_")),
    ]
}

pub fn spawn(spec: &LaunchSpec) -> io::Result<Child> {
    let mut cmd = Command::new(&spec.exe);
    cmd.args(build_args(spec)).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    for (k, v) in build_env(spec) {
        cmd.env(k, v);
    }
    if let Some(dir) = spec.exe.parent() {
        cmd.current_dir(dir);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    log::info!(
        "launching {} with {} args (relay: {})",
        spec.exe.display(),
        build_args(spec).len(),
        spec.relay.map(|r| r.to_string()).unwrap_or_else(|| "none".into())
    );
    cmd.spawn()
}

pub use mesaved::process::terminate_tree;

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(relay: bool, kind: BrowserKind) -> LaunchSpec {
        LaunchSpec {
            exe: PathBuf::from("chrome.exe"),
            kind,
            user_data_dir: PathBuf::from("C:/MeSaved/profiles/abc"),
            relay: relay.then(|| "127.0.0.1:49152".parse().unwrap()),
            region: RegionSettings { timezone: "Europe/Istanbul".into(), locale: "tr-TR".into(), latitude: 41.0, longitude: 29.0, accuracy: 30.0 },
            extension_dirs: vec![PathBuf::from("C:/helper"), PathBuf::from("C:/ext one")],
            start_url: Some("https://example.com/tr".into()),
        }
    }

    #[test]
    fn args_enforce_isolation_and_leak_protection() {
        let a = build_args(&spec(true, BrowserKind::Portable));
        assert!(a.contains(&"--user-data-dir=C:/MeSaved/profiles/abc".to_string()));
        assert!(a.contains(&"--proxy-server=http://127.0.0.1:49152".to_string()));
        assert!(a.contains(&"--host-resolver-rules=MAP * ~NOTFOUND , EXCLUDE 127.0.0.1".to_string()));
        assert!(a.contains(&"--force-webrtc-ip-handling-policy=disable_non_proxied_udp".to_string()));
        assert!(a.contains(&"--lang=tr-TR".to_string()));
        assert!(a.contains(&"--accept-lang=tr-TR,tr,en-US,en".to_string()));
        assert!(a.contains(&"--load-extension=C:/helper,C:/ext one".to_string()));
        assert_eq!(a.last().unwrap(), "https://example.com/tr");
    }

    #[test]
    fn proxied_launch_has_every_strict_egress_switch() {
        let relay: SocketAddr = "127.0.0.1:49152".parse().unwrap();
        for kind in [BrowserKind::Portable, BrowserKind::Chrome] {
            let a = build_args(&spec(true, kind));
            verify_strict_egress_args(&a, relay).unwrap();
            for switch in ["--disable-quic", "--proxy-bypass-list=<-loopback>", "--disable-background-networking", "--disable-component-update", "--disable-domain-reliability", "--disable-sync", "--metrics-recording-only"] {
                assert!(a.contains(&switch.to_string()), "{switch}");
            }
        }
        // The verifier notices a missing switch, a weakened bypass list and a split feature list.
        let good = build_args(&spec(true, BrowserKind::Portable));
        let without = |x: &str| good.iter().filter(|a| *a != x).cloned().collect::<Vec<_>>();
        assert!(verify_strict_egress_args(&without("--disable-quic"), relay).is_err());
        assert!(verify_strict_egress_args(&without(PROXY_BYPASS_NONE), relay).is_err());
        let mut weak = good.clone();
        weak.push("--proxy-bypass-list=localhost".into());
        assert!(verify_strict_egress_args(&weak, relay).is_err());
        let mut split = good.clone();
        split.push("--disable-features=Other".into());
        assert!(verify_strict_egress_args(&split, relay).is_err());
        assert!(verify_strict_egress_args(&build_args(&spec(false, BrowserKind::Portable)), relay).is_err());
    }

    #[test]
    fn args_never_contain_automation_switches() {
        for relay in [true, false] {
            for kind in [BrowserKind::Portable, BrowserKind::Chrome] {
                let a = build_args(&spec(relay, kind));
                for arg in &a {
                    for bad in FORBIDDEN_SWITCHES {
                        assert!(!arg.starts_with(bad), "forbidden switch {arg}");
                    }
                    assert!(!arg.contains("webdriver"));
                }
            }
        }
    }

    #[test]
    fn direct_mode_has_no_proxy_or_resolver_rules() {
        let a = build_args(&spec(false, BrowserKind::Chromium));
        assert!(!a.iter().any(|x| x.starts_with("--proxy-server") || x.starts_with("--host-resolver-rules") || x.starts_with("--proxy-bypass-list")));
        assert!(!a.iter().any(|x| STRICT_EGRESS_SWITCHES.contains(&x.as_str()) || x.starts_with("--disable-features")));
    }

    #[test]
    fn branded_chrome_gets_load_extension_reenable() {
        let a = build_args(&spec(true, BrowserKind::Chrome));
        assert!(a.contains(&"--disable-features=AsyncDns,DnsOverHttpsUpgrade,DisableLoadExtensionCommandLineSwitch".to_string()));
        let b = build_args(&spec(true, BrowserKind::Portable));
        assert!(b.contains(&"--disable-features=AsyncDns,DnsOverHttpsUpgrade".to_string()));
        let c = build_args(&spec(false, BrowserKind::Chrome));
        assert!(c.contains(&"--disable-features=DisableLoadExtensionCommandLineSwitch".to_string()));
        for args in [a, b, c] {
            assert_eq!(args.iter().filter(|x| x.starts_with("--disable-features")).count(), 1);
        }
    }

    #[test]
    fn env_sets_timezone() {
        let e = build_env(&spec(true, BrowserKind::Portable));
        assert!(e.contains(&("TZ".into(), "Europe/Istanbul".into())));
    }

    #[test]
    fn prepares_preferences() {
        let dir = std::env::temp_dir().join(format!("mesaved-prefs-{}", mesaved::config::new_id()));
        fs::create_dir_all(dir.join("Default")).unwrap();
        fs::write(dir.join("Default/Preferences"), r#"{"keep":{"me":1},"intl":{"other":true}}"#).unwrap();
        let r = RegionSettings { timezone: "Asia/Tokyo".into(), locale: "ja-JP".into(), latitude: 35.0, longitude: 139.0, accuracy: 20.0 };
        prepare_profile(&dir, "QA JP", &r, true, false).unwrap();
        let direct = read_json(&dir.join("Local State"));
        assert!(direct.get("dns_over_https").is_none(), "a direct profile keeps Chromium's own DNS settings");
        assert!(verify_strict_egress_prefs(&dir).is_err());
        prepare_profile(&dir, "QA JP", &r, true, true).unwrap();
        verify_strict_egress_prefs(&dir).unwrap();
        let p = read_json(&dir.join("Default/Preferences"));
        assert_eq!(p["net"]["network_prediction_options"], 2);
        assert_eq!(read_json(&dir.join("Local State"))["dns_over_https"]["mode"], "off");
        assert_eq!(read_json(&dir.join("Local State"))["async_dns"]["enabled"], false);
        assert_eq!(p["keep"]["me"], 1);
        assert_eq!(p["intl"]["other"], true);
        assert_eq!(p["intl"]["accept_languages"], "ja-JP,ja,en-US,en");
        assert_eq!(p["webrtc"]["ip_handling_policy"], "disable_non_proxied_udp");
        assert_eq!(p["profile"]["default_content_setting_values"]["geolocation"], 1);
        let ls = read_json(&dir.join("Local State"));
        assert_eq!(ls["intl"]["app_locale"], "ja-JP");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn classifies_paths() {
        assert_eq!(classify(Path::new(r"C:\Program Files\Google\Chrome\Application\chrome.exe")), BrowserKind::Chrome);
        assert_eq!(classify(Path::new(r"C:\Users\x\AppData\Local\Google\Chrome SxS\Application\chrome.exe")), BrowserKind::ChromeCanary);
        assert_eq!(classify(Path::new(r"C:\Users\x\AppData\Local\Chromium\Application\chrome.exe")), BrowserKind::Chromium);
        assert_eq!(classify(Path::new(r"D:\tools\ungoogled-chromium_131\chrome.exe")), BrowserKind::Ungoogled);
        assert!(BrowserKind::Chrome.is_branded_chrome());
        assert!(!BrowserKind::Portable.is_branded_chrome());
    }

    #[test]
    fn detects_version_from_layout() {
        let dir = std::env::temp_dir().join(format!("mesaved-ver-{}", mesaved::config::new_id()));
        fs::create_dir_all(dir.join("131.0.6778.86")).unwrap();
        fs::create_dir_all(dir.join("131.0.6778.108")).unwrap();
        fs::write(dir.join("chrome.exe"), b"").unwrap();
        assert_eq!(detect_version(&dir.join("chrome.exe")).as_deref(), Some("131.0.6778.108"));
        fs::remove_dir_all(dir).unwrap();
    }
}
