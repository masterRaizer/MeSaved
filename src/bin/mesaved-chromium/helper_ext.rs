//! Generation of the bundled Manifest V3 helper extension.
//!
//! The helper is regenerated for every launch (it embeds the session's
//! region) and loaded with `--load-extension`. It contains:
//!
//! * `background.js` – service worker that pins
//!   `chrome.privacy.network.webRTCIPHandlingPolicy` to
//!   `disable_non_proxied_udp`;
//! * `inject.js` – MAIN-world `document_start` content script aligning the
//!   timezone (Intl / Date / Temporal) and geolocation with the proxy region.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::json;

use mesaved::config::RegionSettings;

pub const HELPER_NAME: &str = "MeSaved Environment Helper";
pub const WEBRTC_POLICY: &str = "disable_non_proxied_udp";
const INJECT_TEMPLATE: &str = include_str!("helper/inject.js");
const BACKGROUND_JS: &str = include_str!("helper/background.js");
const CONFIG_MARKER: &str = "/*__MESAVED_CONFIG__*/ null";
const SHIM_MARKER: &str = "/*__MESAVED_SHIM__*/ null";
const TZ_MARKER: &str = "/*__MESAVED_TZ__*/ \"\"";

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct GeoPoint {
    pub latitude: f64,
    pub longitude: f64,
    pub accuracy: f64,
}

/// Values baked into the helper for one browser session.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct HelperConfig {
    pub timezone: String,
    pub locale: String,
    /// `navigator.languages` (same list as `--accept-lang`).
    pub languages: Vec<String>,
    pub geolocation: Option<GeoPoint>,
    /// Bootstrap Web Workers / SharedWorkers with the same shim.
    pub workers: bool,
}

impl HelperConfig {
    pub fn from_region(r: &RegionSettings) -> Self {
        let geo = (r.latitude.is_finite() && r.longitude.is_finite() && !(r.latitude == 0.0 && r.longitude == 0.0)).then(|| GeoPoint {
            latitude: r.latitude,
            longitude: r.longitude,
            accuracy: if r.accuracy.is_finite() && r.accuracy > 0.0 { r.accuracy } else { 50.0 },
        });
        let languages = mesaved::locale::accept_languages(&r.locale).split(',').map(str::to_string).filter(|l| !l.is_empty()).collect();
        HelperConfig { timezone: r.timezone.clone(), locale: r.locale.clone(), languages, geolocation: geo, workers: true }
    }

    pub fn with_workers(mut self, on: bool) -> Self {
        self.workers = on;
        self
    }
}

pub fn manifest(cfg: &HelperConfig) -> serde_json::Value {
    json!({
        "manifest_version": 3,
        "name": HELPER_NAME,
        "short_name": "MeSaved Helper",
        "version": env!("CARGO_PKG_VERSION"),
        "description": format!(
            "Keeps this MeSaved profile consistent with its proxy region ({} · {}) and blocks non-proxied WebRTC.",
            cfg.timezone, cfg.locale
        ),
        "minimum_chrome_version": "111",
        // `scripting` + host access serve one purpose: the worker's start-up
        // check that every already-open page got the region shim.
        "permissions": ["privacy", "scripting", "storage"],
        "host_permissions": ["<all_urls>"],
        "background": { "service_worker": "background.js" },
        "content_scripts": [{
            "matches": ["<all_urls>"],
            "js": ["inject.js"],
            "run_at": "document_start",
            "all_frames": true,
            "match_about_blank": true,
            "match_origin_as_fallback": true,
            "world": "MAIN"
        }],
        "icons": { "128": "icon.png" }
    })
}

/// Render the content script with the session configuration embedded.
pub fn inject_script(cfg: &HelperConfig) -> String {
    let json = serde_json::to_string(cfg).expect("helper config serializes");
    // Keep the payload inert inside a <script>-less JS context: escape `<` so a
    // hostile locale string can never terminate anything.
    let json = json.replace('<', "\\u003c");
    INJECT_TEMPLATE.replacen(CONFIG_MARKER, &json, 1).replacen(SHIM_MARKER, mesaved::shim::function_source(), 1)
}

/// Render the service worker with the profile's time zone (empty when the
/// region is unknown, which switches the start-up check off).
pub fn background_script(cfg: &HelperConfig) -> String {
    let tz = serde_json::to_string(&cfg.timezone).expect("time zone serializes").replace('<', "\\u003c");
    BACKGROUND_JS.replacen(TZ_MARKER, &tz, 1)
}

/// All files of the extension as `(relative path, bytes)`.
pub fn render(cfg: &HelperConfig) -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("manifest.json", serde_json::to_vec_pretty(&manifest(cfg)).expect("manifest serializes")),
        ("background.js", background_script(cfg).into_bytes()),
        ("inject.js", inject_script(cfg).into_bytes()),
        ("icon.png", mesaved::icon::png_128()),
    ]
}

/// Write the helper into `dir` (replacing any previous version).
pub fn write(dir: &Path, cfg: &HelperConfig) -> io::Result<PathBuf> {
    if dir.exists() {
        fs::remove_dir_all(dir)?;
    }
    fs::create_dir_all(dir)?;
    for (name, bytes) in render(cfg) {
        fs::write(dir.join(name), bytes)?;
    }
    Ok(dir.to_path_buf())
}

/// Structural validation used by tests and `--self-test`.
pub fn verify_dir(dir: &Path, cfg: &HelperConfig) -> Result<(), String> {
    let text = fs::read_to_string(dir.join("manifest.json")).map_err(|e| format!("manifest.json unreadable: {e}"))?;
    let m: serde_json::Value = serde_json::from_str(&text).map_err(|e| format!("manifest.json invalid: {e}"))?;
    if m["manifest_version"] != 3 {
        return Err("manifest_version is not 3".into());
    }
    if !m["permissions"].as_array().is_some_and(|p| p.iter().any(|x| x == "privacy")) {
        return Err("missing 'privacy' permission".into());
    }
    let cs = &m["content_scripts"][0];
    if cs["world"] != "MAIN" || cs["run_at"] != "document_start" || cs["all_frames"] != true {
        return Err("content script must run in MAIN world at document_start in all frames".into());
    }
    for f in ["background.js", "inject.js", "icon.png"] {
        if !dir.join(f).is_file() {
            return Err(format!("{f} missing"));
        }
    }
    let bg = fs::read_to_string(dir.join("background.js")).map_err(|e| e.to_string())?;
    if !bg.contains("webRTCIPHandlingPolicy") || !bg.contains(WEBRTC_POLICY) {
        return Err("background.js does not enforce the WebRTC policy".into());
    }
    if bg.contains("__MESAVED_TZ__") || !bg.contains(&format!("const EXPECTED_TZ = {};", serde_json::to_string(&cfg.timezone).unwrap_or_default())) {
        return Err("background.js does not carry the profile's time zone".into());
    }
    let inj = fs::read_to_string(dir.join("inject.js")).map_err(|e| e.to_string())?;
    if inj.contains(CONFIG_MARKER) || !inj.contains(&format!("\"timezone\":\"{}\"", cfg.timezone)) {
        return Err("inject.js does not carry the session configuration".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> HelperConfig {
        HelperConfig::from_region(&RegionSettings {
            timezone: "Europe/Istanbul".into(),
            locale: "tr-TR".into(),
            latitude: 41.0082,
            longitude: 28.9784,
            accuracy: 35.0,
        })
    }

    #[test]
    fn manifest_is_mv3_with_privacy_and_main_world() {
        let m = manifest(&cfg());
        assert_eq!(m["manifest_version"], 3);
        assert_eq!(m["permissions"], json!(["privacy", "scripting", "storage"]));
        assert_eq!(m["background"]["service_worker"], "background.js");
        let cs = &m["content_scripts"][0];
        assert_eq!(cs["world"], "MAIN");
        assert_eq!(cs["run_at"], "document_start");
        assert_eq!(cs["matches"], json!(["<all_urls>"]));
        assert!(m["description"].as_str().unwrap().contains("Europe/Istanbul"));
        // Host access exists only for the worker's start-up shim check;
        // nothing that looks like automation is requested.
        assert_eq!(m["host_permissions"], json!(["<all_urls>"]));
        for forbidden in ["debugger", "nativeMessaging", "webRequest", "cookies", "tabs\""] {
            assert!(!m.to_string().contains(forbidden), "{forbidden}");
        }
    }

    #[test]
    fn inject_embeds_config() {
        let s = inject_script(&cfg());
        assert!(!s.contains(CONFIG_MARKER));
        assert!(s.contains(r#""timezone":"Europe/Istanbul""#));
        assert!(s.contains(r#""latitude":41.0082"#));
        assert!(s.contains(r#""locale":"tr-TR""#));
    }

    #[test]
    fn inject_carries_shim_languages_and_worker_toggle() {
        let on = inject_script(&cfg());
        assert!(!on.contains(SHIM_MARKER), "shim placeholder left in the script");
        assert!(on.contains("function mesavedEnv(CFG, BOOT)"));
        assert!(on.contains(r#""languages":["tr-TR","tr","en-US","en"]"#));
        assert!(on.contains(r#""workers":true"#));
        // The worker bootstrap and its CSP fallback are part of the shim.
        for needle in ["importScripts(", "SharedWorker", "securitypolicyviolation", "__mesavedAlive"] {
            assert!(on.contains(needle), "missing {needle}");
        }
        let off = inject_script(&cfg().with_workers(false));
        assert!(off.contains(r#""workers":false"#));
    }

    #[test]
    fn inject_escapes_markup() {
        let mut c = cfg();
        c.locale = "</script><x>".into();
        let s = inject_script(&c);
        assert!(!s.contains("</script>"));
    }

    #[test]
    fn zero_coordinates_disable_geolocation_override() {
        let c = HelperConfig::from_region(&RegionSettings::default());
        assert!(c.geolocation.is_none());
        assert!(inject_script(&c).contains(r#""geolocation":null"#));
    }

    #[test]
    fn writes_and_verifies_extension_dir() {
        let dir = std::env::temp_dir().join(format!("mesaved-helper-{}", mesaved::config::new_id()));
        let c = cfg();
        write(&dir, &c).unwrap();
        verify_dir(&dir, &c).unwrap();
        // Background worker pins the WebRTC policy.
        let bg = fs::read_to_string(dir.join("background.js")).unwrap();
        assert!(bg.contains("disable_non_proxied_udp"));
        // ... and re-checks pages that loaded before the extension was ready.
        assert!(bg.contains("const EXPECTED_TZ = \"Europe/Istanbul\";"));
        // Re-writing replaces stale files.
        fs::write(dir.join("stale.js"), "x").unwrap();
        write(&dir, &c).unwrap();
        assert!(!dir.join("stale.js").exists());
        fs::remove_dir_all(&dir).unwrap();
    }
}
