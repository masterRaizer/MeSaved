//! The bundled toolbar extension (`mesaved-ui@mesaved.local`).
//!
//! Built fresh for every launch as an `.xpi` (a zip) and dropped into the
//! profile's `extensions/` folder. The package carries this session's
//! control-API port and bearer token (`session.json`, readable only by the
//! extension's own pages) and the launch region baked into the MAIN-world
//! content script.

use std::io::{Cursor, Write};

use serde_json::{json, Value};

use crate::profile::{Env, EXTENSION_ID};
use mesaved::config::now_unix;

const BACKGROUND_JS: &str = include_str!("ext/background.js");
const BRIDGE_JS: &str = include_str!("ext/bridge.js");
const INJECT_JS: &str = include_str!("ext/inject.js");
const POPUP_HTML: &str = include_str!("ext/popup/popup.html");
const POPUP_CSS: &str = include_str!("ext/popup/popup.css");
const POPUP_JS: &str = include_str!("ext/popup/popup.js");
const OPTIONS_HTML: &str = include_str!("ext/options/options.html");

const CONFIG_MARKER: &str = "/*__MESAVED_CONFIG__*/ null";
const EVENT_MARKER: &str = "/*__MESAVED_EVENT__*/ null";
const SHIM_MARKER: &str = "/*__MESAVED_SHIM__*/ null";

/// Per-launch values handed to the extension.
#[derive(Debug, Clone)]
pub struct Session {
    pub port: u16,
    pub token: String,
    /// Name of the private page event channel (random per launch).
    pub event: String,
    pub env: Env,
    /// A proxy carries the traffic at launch (false: direct connection).
    /// Tells the local-network guard what to do before the first state arrives.
    pub proxied: bool,
}

/// 32 random bytes as hex, from the operating system's CSPRNG.
pub fn random_token() -> String {
    let mut bytes = [0u8; 32];
    mesaved::random_bytes(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Extension versions are up to four numbers; days.seconds keeps each launch newer.
pub fn version_for(unix: u64) -> String {
    format!("1.0.{}.{}", unix / 86_400, unix % 86_400)
}

pub fn manifest(version: &str) -> Value {
    json!({
        "manifest_version": 2,
        "name": "MeSaved",
        "version": version,
        "description": "MeSaved location picker: switch proxy locations and keep timezone, language and geolocation in step with the exit region.",
        "browser_specific_settings": { "gecko": { "id": EXTENSION_ID, "strict_min_version": "128.0" } },
        "icons": { "48": "icons/icon.png", "96": "icons/icon.png", "128": "icons/icon.png" },
        "permissions": ["<all_urls>", "webRequest", "webRequestBlocking", "privacy", "tabs"],
        "background": { "scripts": ["background.js"], "persistent": true },
        "browser_action": {
            "default_icon": { "16": "icons/icon.png", "32": "icons/icon.png", "64": "icons/icon.png" },
            "default_title": "MeSaved — location",
            "default_popup": "popup/popup.html",
            "default_area": "navbar",
            "browser_style": false
        },
        "options_ui": { "page": "options/options.html", "browser_style": false },
        "content_scripts": [
            { "matches": ["<all_urls>"], "js": ["inject.js"], "run_at": "document_start", "all_frames": true, "match_about_blank": true, "world": "MAIN" },
            { "matches": ["<all_urls>"], "js": ["bridge.js"], "run_at": "document_start", "all_frames": true, "match_about_blank": true }
        ],
        "incognito": "spanning"
    })
}

fn js_literal<T: serde::Serialize>(v: &T) -> String {
    // `</script>`-style sequences cannot occur in a content script file, but
    // U+2028/2029 are escaped so the literal is valid in every JS engine.
    serde_json::to_string(v).expect("serialisable").replace('\u{2028}', "\\u2028").replace('\u{2029}', "\\u2029")
}

pub fn inject_js(session: &Session) -> String {
    INJECT_JS
        .replacen(CONFIG_MARKER, &js_literal(&session.env), 1)
        .replacen(EVENT_MARKER, &js_literal(&session.event), 1)
        .replacen(SHIM_MARKER, mesaved::shim::function_source(), 1)
}

pub fn bridge_js(session: &Session) -> String {
    BRIDGE_JS.replacen(EVENT_MARKER, &js_literal(&session.event), 1)
}

pub fn session_json(session: &Session) -> String {
    json!({ "port": session.port, "token": session.token, "event": session.event, "env": session.env, "proxied": session.proxied }).to_string()
}

/// Files of the package, in archive order (`manifest.json` first).
pub fn files(session: &Session, version: &str) -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("manifest.json", serde_json::to_vec_pretty(&manifest(version)).expect("static JSON")),
        ("background.js", BACKGROUND_JS.as_bytes().to_vec()),
        ("bridge.js", bridge_js(session).into_bytes()),
        ("inject.js", inject_js(session).into_bytes()),
        ("session.json", session_json(session).into_bytes()),
        ("popup/popup.html", POPUP_HTML.as_bytes().to_vec()),
        ("popup/popup.css", POPUP_CSS.as_bytes().to_vec()),
        ("popup/popup.js", POPUP_JS.as_bytes().to_vec()),
        ("options/options.html", OPTIONS_HTML.as_bytes().to_vec()),
        ("icons/icon.png", mesaved::icon::PNG_128.to_vec()),
    ]
}

/// Build the `.xpi` for a launch.
pub fn build_xpi(session: &Session) -> Result<Vec<u8>, String> {
    build_xpi_versioned(session, &version_for(now_unix()))
}

pub fn build_xpi_versioned(session: &Session, version: &str) -> Result<Vec<u8>, String> {
    let mut buf = Cursor::new(Vec::new());
    {
        let mut zip = zip::ZipWriter::new(&mut buf);
        let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated).unix_permissions(0o644);
        for (name, data) in files(session, version) {
            zip.start_file(name, opts).map_err(|e| format!("xpi: {name}: {e}"))?;
            zip.write_all(&data).map_err(|e| format!("xpi: {name}: {e}"))?;
        }
        zip.finish().map_err(|e| format!("xpi: {e}"))?;
    }
    Ok(buf.into_inner())
}

/// Read a packaged file back (tests and the self-test).
pub fn read_xpi_file(xpi: &[u8], name: &str) -> Result<Vec<u8>, String> {
    use std::io::Read;
    let mut archive = zip::ZipArchive::new(Cursor::new(xpi)).map_err(|e| format!("not a zip: {e}"))?;
    let mut f = archive.by_name(name).map_err(|e| format!("{name}: {e}"))?;
    let mut out = Vec::new();
    f.read_to_end(&mut out).map_err(|e| format!("{name}: {e}"))?;
    Ok(out)
}

/// Structural checks shared by the unit tests and `--self-test`.
pub fn verify_xpi(xpi: &[u8], session: &Session) -> Result<String, String> {
    let manifest: Value = serde_json::from_slice(&read_xpi_file(xpi, "manifest.json")?).map_err(|e| format!("manifest.json: {e}"))?;
    if manifest["browser_specific_settings"]["gecko"]["id"] != EXTENSION_ID {
        return Err("manifest has the wrong add-on id".into());
    }
    if manifest["browser_action"]["default_popup"] != "popup/popup.html" || manifest["browser_action"]["default_area"] != "navbar" {
        return Err("toolbar button is not declared for the navigation bar".into());
    }
    let scripts = manifest["content_scripts"].as_array().ok_or("no content scripts")?;
    if scripts.len() != 2 || scripts[0]["world"] != "MAIN" || scripts[0]["run_at"] != "document_start" {
        return Err("the environment shim is not a document_start MAIN-world script".into());
    }
    let mut names = 0;
    for (name, _) in files(session, "1.0.0.0") {
        if read_xpi_file(xpi, name)?.is_empty() {
            return Err(format!("{name} is empty"));
        }
        names += 1;
    }
    let sess: Value = serde_json::from_slice(&read_xpi_file(xpi, "session.json")?).map_err(|e| format!("session.json: {e}"))?;
    if sess["port"] != session.port || sess["token"] != session.token.as_str() || session.token.len() < 32 {
        return Err("session.json does not carry this launch's port and token".into());
    }
    if sess["proxied"] != session.proxied {
        return Err("session.json does not say whether the launch is proxied".into());
    }
    // The local-network guard: a blocking request listener needs these three.
    let permissions: Vec<&str> = manifest["permissions"].as_array().map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
    for need in ["<all_urls>", "webRequest", "webRequestBlocking"] {
        if !permissions.contains(&need) {
            return Err(format!("the manifest lacks the {need} permission"));
        }
    }
    let background = String::from_utf8(read_xpi_file(xpi, "background.js")?).map_err(|e| e.to_string())?;
    let listener = "browser.webRequest.onBeforeRequest.addListener(guardLocalNetwork, { urls: [\"<all_urls>\", \"ws://*/*\", \"wss://*/*\"] }, [\"blocking\"]);";
    let (Some(registered), Some(first_await)) = (background.find(listener), background.find("await ")) else {
        return Err("background.js does not register the local-network guard".into());
    };
    if registered > first_await {
        return Err("the local-network guard is registered after asynchronous start-up code".into());
    }
    for need in ["function isPrivateHost(", "port === SESSION.port", "from.startsWith(OWN_ORIGIN)", "{ cancel: true }"] {
        if !background.contains(need) {
            return Err(format!("the local-network guard is incomplete ({need})"));
        }
    }
    let inject = String::from_utf8(read_xpi_file(xpi, "inject.js")?).map_err(|e| e.to_string())?;
    if inject.contains("__MESAVED_") || !inject.contains("function mesavedEnv(") || !inject.contains(&session.event) {
        return Err("inject.js still has unfilled placeholders".into());
    }
    if inject.contains(&session.token) || String::from_utf8_lossy(&read_xpi_file(xpi, "bridge.js")?).contains(&session.token) {
        return Err("the bearer token leaked into a content script".into());
    }
    Ok(format!("{names} files, {} bytes, id {EXTENSION_ID}, version {}; blocking local-network guard registered at start-up", xpi.len(), manifest["version"].as_str().unwrap_or("?")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use mesaved::config::GeoInfo;

    fn session() -> Session {
        let geo = GeoInfo { country_code: "TR".into(), timezone: "Europe/Istanbul".into(), locale: "tr-TR".into(), latitude: 41.0, longitude: 29.0, ..Default::default() };
        Session { port: 40123, token: random_token(), event: format!("mesaved-{}", random_token()), env: Env::for_geo(&geo, true), proxied: true }
    }

    #[test]
    fn tokens_are_long_random_hex() {
        let a = random_token();
        let b = random_token();
        assert_eq!(a.len(), 64);
        assert!(a.bytes().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }

    #[test]
    fn versions_increase_with_time_and_fit_firefox_limits() {
        let v1 = version_for(1_796_000_000);
        let v2 = version_for(1_796_000_001);
        let parse = |v: &str| v.split('.').map(|p| p.parse::<u64>().unwrap()).collect::<Vec<_>>();
        assert!(parse(&v2) > parse(&v1));
        assert!(parse(&v1).iter().all(|n| *n < 1_000_000_000) && parse(&v1).len() == 4);
        assert!(parse(&version_for(1_796_083_200)) > parse(&version_for(1_796_083_199)));
    }

    #[test]
    fn xpi_is_a_complete_firefox_package() {
        let s = session();
        let xpi = build_xpi(&s).unwrap();
        assert_eq!(&xpi[..2], b"PK");
        let summary = verify_xpi(&xpi, &s).unwrap();
        assert!(summary.contains(EXTENSION_ID), "{summary}");
        // manifest.json must be the first entry for Firefox's fast path.
        let archive = zip::ZipArchive::new(Cursor::new(&xpi)).unwrap();
        assert_eq!(archive.name_for_index(0).unwrap().unwrap(), "manifest.json");
        let m: Value = serde_json::from_slice(&read_xpi_file(&xpi, "manifest.json").unwrap()).unwrap();
        assert_eq!(m["manifest_version"], 2);
        let perms: Vec<&str> = m["permissions"].as_array().unwrap().iter().map(|p| p.as_str().unwrap()).collect();
        for p in ["<all_urls>", "webRequest", "webRequestBlocking", "privacy"] {
            assert!(perms.contains(&p), "{p}");
        }
        // No native messaging (that would need registry keys).
        assert!(!perms.contains(&"nativeMessaging"));
        assert!(m.get("web_accessible_resources").is_none(), "pages must not be able to read session.json");
    }

    #[test]
    fn inject_script_carries_region_and_shim_but_no_secret() {
        let s = session();
        let js = inject_js(&s);
        assert!(js.contains(r#""timezone":"Europe/Istanbul""#));
        assert!(js.contains(r#""languages":["tr-TR","tr","en-US","en"]"#));
        assert!(js.contains(r#""live":true"#));
        assert!(js.contains(&format!("const EVT = \"{}\";", s.event)));
        assert!(js.contains("const mesavedEnv = function mesavedEnv(CFG, BOOT) {"));
        assert!(!js.contains(&s.token));
        assert!(bridge_js(&s).contains(&s.event));
        let sess: Value = serde_json::from_str(&session_json(&s)).unwrap();
        assert_eq!(sess["env"]["accept_language"], "tr-TR,tr;q=0.9,en-US;q=0.8,en;q=0.7");
    }

    #[test]
    fn tampered_or_stale_packages_fail_verification() {
        let s = session();
        let xpi = build_xpi(&s).unwrap();
        let mut other = s.clone();
        other.token = random_token();
        assert!(verify_xpi(&xpi, &other).is_err());
        assert!(verify_xpi(b"not a zip", &s).is_err());
    }
}
