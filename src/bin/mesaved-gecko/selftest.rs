//! `MeSaved-Gecko.exe --self-test`: headless verification of the packaged
//! binary. No browser is started and no internet is needed.
//!
//! Checks the embedded icon, profile generation (`user.js` leak-prevention
//! and strict-egress prefs, `policies.json`), the toolbar extension package
//! (including its local-network guard), launch argument hygiene, the relay
//! (forwarding, live hot-swap, kill switch, private-network guard), the control
//! API's token enforcement, secret storage and, on Windows, the taskbar
//! identity. Prints a report, writes `MeSaved-Gecko-selftest.log` next to the
//! executable (or the temp dir) and returns the exit code (0 = all passed).

use std::fmt::Write as _;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::browser::{self, LaunchSpec, FORBIDDEN_ARGS};
use crate::ext::{self, Session};
use crate::profile::{self, Env, LaunchSettings};
use crate::{control, gecko};
use mesaved::config::{GeoInfo, ProxyConfig, ProxyKind};

struct Report {
    text: String,
    failures: usize,
}

impl Report {
    fn check(&mut self, name: &str, r: Result<String, String>) {
        let line = match r {
            Ok(detail) => format!("[PASS] {name}: {detail}"),
            Err(e) => {
                self.failures += 1;
                format!("[FAIL] {name}: {e}")
            }
        };
        println!("{line}");
        let _ = writeln!(self.text, "{line}");
    }
}

fn sample_geo() -> GeoInfo {
    GeoInfo { ip: "203.0.113.7".into(), country: "Türkiye".into(), country_code: "TR".into(), city: "Istanbul".into(), latitude: 41.0138, longitude: 28.9497, timezone: "Europe/Istanbul".into(), locale: "tr-TR".into(), ..Default::default() }
}

fn check_user_js() -> Result<String, String> {
    let settings = LaunchSettings { relay_port: 45678, control_port: 45679, env: Env::for_geo(&sample_geo(), true), webrtc_disabled: false };
    let js = profile::user_js(&settings, true);
    let required: [(&str, &str); 19] = [
        ("network.proxy.type", "1"),
        ("network.proxy.http", "\"127.0.0.1\""),
        ("network.proxy.http_port", "45678"),
        ("network.proxy.ssl_port", "45678"),
        ("network.proxy.socks_port", "45678"),
        ("network.proxy.socks_version", "5"),
        ("network.proxy.socks_remote_dns", "true"),
        ("network.proxy.failover_direct", "false"),
        ("network.dns.disablePrefetch", "true"),
        ("network.trr.mode", "5"),
        ("media.peerconnection.ice.proxy_only_if_behind_proxy", "true"),
        ("media.peerconnection.ice.default_address_only", "true"),
        ("media.peerconnection.ice.no_host", "true"),
        ("dom.webdriver.enabled", "false"),
        ("xpinstall.signatures.required", "false"),
        ("extensions.autoDisableScopes", "0"),
        ("toolkit.legacyUserProfileCustomizations.stylesheets", "true"),
        ("intl.accept_languages", "\"tr-TR,tr,en-US,en\""),
        ("permissions.default.geo", "1"),
    ];
    for (name, value) in required {
        let line = format!("user_pref(\"{name}\", {value});");
        if !js.contains(&line) {
            return Err(format!("user.js is missing {line}"));
        }
    }
    if !js.contains("geo.provider.network.url\", \"data:application/json,") || !js.contains("browser.uiCustomization.state") {
        return Err("user.js lacks the geolocation data URL or the toolbar placement".into());
    }
    Ok(format!("{} prefs: relay proxy, remote DNS, TRR off, WebRTC proxy-only, no webdriver, region tr-TR", js.matches("user_pref(").count()))
}

/// Every strict-egress preference, for a proxied and a direct-mode launch.
fn check_strict_prefs() -> Result<String, String> {
    let proxied = LaunchSettings { relay_port: 45678, control_port: 45679, env: Env::for_geo(&sample_geo(), true), webrtc_disabled: false };
    let report = profile::verify_strict_egress(&profile::user_js(&proxied, true), 45678, 45679)?;
    let direct = LaunchSettings { relay_port: 45678, control_port: 45679, env: Env::direct(true), webrtc_disabled: true };
    profile::verify_strict_egress(&profile::user_js(&direct, false), 45678, 45679)?;
    let policies = profile::verify_strict_policies(&profile::policies_json())?;
    Ok(format!("{report}; policies: {policies}"))
}

fn check_scenarios<F>(suite: F) -> Result<String, String>
where
    F: std::future::Future<Output = std::io::Result<Vec<String>>>,
{
    check_async(async { suite.await.map(|lines| lines.join("; ")).map_err(|e| e.to_string()) })
}

fn check_policies() -> Result<String, String> {
    let v: serde_json::Value = serde_json::from_str(&profile::policies_json()).map_err(|e| format!("policies.json is not valid JSON: {e}"))?;
    let p = &v["policies"];
    for key in ["DisableTelemetry", "DisablePocket", "DisableFirefoxAccounts", "DisableFirefoxStudies", "DisableAppUpdate"] {
        if p[key] != true {
            return Err(format!("policy {key} is not set"));
        }
    }
    if p["ExtensionSettings"][profile::EXTENSION_ID]["installation_mode"] != "allowed" {
        return Err("the bundled extension is not allowed by policy".into());
    }
    if !profile::USER_CHROME_CSS.contains("--mesaved-accent") || !profile::user_content_css().contains("MeSaved") {
        return Err("userChrome.css / userContent.css are incomplete".into());
    }
    Ok(format!("{} policies, userChrome.css {} bytes", p.as_object().map(|o| o.len()).unwrap_or(0), profile::USER_CHROME_CSS.len()))
}

fn check_extension() -> Result<String, String> {
    let session = Session { port: 45679, token: ext::random_token(), event: format!("mesaved:{}", &ext::random_token()[..32]), env: Env::for_geo(&sample_geo(), true), proxied: true };
    let xpi = ext::build_xpi(&session)?;
    ext::verify_xpi(&xpi, &session)
}

fn check_args() -> Result<String, String> {
    let spec = LaunchSpec {
        exe: PathBuf::from("runtime/gecko/firefox.exe"),
        profile_dir: PathBuf::from("profiles-gecko/default"),
        timezone: "Europe/Istanbul".into(),
        urls: vec!["https://example.com/".into()],
        headless: false,
    };
    let args = browser::build_args(&spec);
    for need in ["-no-remote", "-new-instance", "-profile"] {
        if !args.iter().any(|a| a == need) {
            return Err(format!("missing {need}"));
        }
    }
    for bad in FORBIDDEN_ARGS {
        if args.iter().any(|a| a.eq_ignore_ascii_case(bad) || a.starts_with(&format!("{bad}="))) {
            return Err(format!("automation switch {bad} present"));
        }
    }
    let env = browser::build_env(&spec);
    for (name, want) in [("MOZ_NO_REMOTE", "1"), ("MOZ_LEGACY_PROFILES", "1"), ("TZ", "Europe/Istanbul")] {
        if env.iter().find(|(n, _)| *n == name).and_then(|(_, v)| v.as_deref()) != Some(want) {
            return Err(format!("environment lacks {name}={want}"));
        }
    }
    Ok(format!("{} — MOZ_NO_REMOTE=1 MOZ_LEGACY_PROFILES=1 TZ synced; no marionette / remote debugging", args.join(" ")))
}

fn check_parsing() -> Result<String, String> {
    let cases = [
        ("10.0.0.1:8080", ProxyKind::Http, false),
        ("10.0.0.1:8080:user:p@ss", ProxyKind::Http, true),
        ("socks5://user:pass@10.0.0.1:1080", ProxyKind::Socks5, true),
        ("https://user:pass@proxy.example:443", ProxyKind::Https, true),
    ];
    for (raw, kind, auth) in cases {
        let p = ProxyConfig::parse(raw, ProxyKind::Http).map_err(|e| format!("{raw}: {e}"))?;
        if p.kind != kind || p.has_auth() != auth {
            return Err(format!("{raw} parsed as {p:?}"));
        }
    }
    let secret = "socks5://user:s3cret@10.0.0.1:1080";
    let stored = mesaved::secret::protect(secret);
    if mesaved::secret::unprotect(&stored).as_deref() != Some(secret) {
        return Err("stored proxy does not decrypt".into());
    }
    if cfg!(windows) && stored.contains("s3cret") {
        return Err("proxy password is stored in clear text".into());
    }
    Ok(format!("{} formats; secrets round-trip{}", cases.len(), if cfg!(windows) { " through DPAPI" } else { "" }))
}

fn check_async<F>(f: F) -> Result<String, String>
where
    F: std::future::Future<Output = Result<String, String>>,
{
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().map_err(|e| e.to_string())?;
    rt.block_on(async { tokio::time::timeout(Duration::from_secs(30), f).await.unwrap_or_else(|_| Err("timed out".into())) })
}

fn check_relay() -> Result<String, String> {
    check_async(async {
        let a = mesaved::proxy::fixtures::verify_relay_end_to_end().await.map_err(|e| e.to_string())?;
        let b = mesaved::proxy::fixtures::verify_hot_swap().await.map_err(|e| e.to_string())?;
        Ok(format!("{}; live switch: {}", a.join("; "), b.join("; ")))
    })
}

fn check_runtime() -> Result<String, String> {
    if gecko::release_from_url("https://download-installer.cdn.mozilla.net/pub/firefox/releases/153.9.0esr/win64/en-US/Firefox%20Setup%20153.9.0esr.exe").is_none()
        || gecko::core_relative("core/firefox.exe").is_none()
        || gecko::core_relative("core/../x").is_some()
    {
        return Err("installer handling is broken".into());
    }
    Ok(match gecko::Runtime::locate() {
        Some(rt) => format!("{} present in {}", rt.describe(), rt.dir.display()),
        None => format!("not downloaded yet (fetched on first start into {}); installer checks OK", gecko::gecko_dir().display()),
    })
}

pub fn run() -> i32 {
    mesaved::attach_parent_console();
    let started = Instant::now();
    let mut rep = Report { text: String::new(), failures: 0 };
    let header = format!("MeSaved (Gecko edition) {} self-test ({} {})", env!("CARGO_PKG_VERSION"), std::env::consts::OS, std::env::consts::ARCH);
    println!("\n{header}\n{}", "=".repeat(header.len()));
    let _ = writeln!(rep.text, "{header}");

    rep.check("icon embedding", mesaved::icon::verify_embedded());
    rep.check("user.js (proxy, DNS, WebRTC, region)", check_user_js());
    rep.check("strict egress prefs & policies", check_strict_prefs());
    rep.check("policies.json & Proton styling", check_policies());
    rep.check("toolbar extension package", check_extension());
    rep.check("clean isolated launch", check_args());
    rep.check("proxy parsing & secret storage", check_parsing());
    rep.check("proxy relay & live switching", check_relay());
    rep.check("kill switch (no direct fallback)", check_scenarios(mesaved::proxy::fixtures::verify_fail_closed()));
    rep.check("local-network probe guard", check_scenarios(mesaved::proxy::fixtures::verify_private_guard()));
    rep.check("control API token enforcement", check_async(control::verify_auth()));
    rep.check("portable Gecko runtime", check_runtime());
    #[cfg(windows)]
    rep.check("taskbar identity", crate::win::verify_identity());

    let summary = if rep.failures == 0 { format!("ALL CHECKS PASSED in {:.2}s", started.elapsed().as_secs_f32()) } else { format!("{} CHECK(S) FAILED", rep.failures) };
    println!("{summary}\n");
    let _ = writeln!(rep.text, "{summary}");

    let log_dir = std::env::current_exe().ok().and_then(|e| e.parent().map(PathBuf::from)).unwrap_or_else(std::env::temp_dir);
    if std::fs::write(log_dir.join("MeSaved-Gecko-selftest.log"), &rep.text).is_err() {
        let _ = std::fs::write(std::env::temp_dir().join("MeSaved-Gecko-selftest.log"), &rep.text);
    }
    if rep.failures == 0 {
        0
    } else {
        1
    }
}
