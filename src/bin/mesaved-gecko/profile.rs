//! Firefox profile generation: `user.js`, `chrome/userChrome.css`,
//! `chrome/userContent.css` and the runtime's `distribution/policies.json`.
//!
//! Everything a session needs is written into `./profiles-gecko/<name>/`
//! before Firefox starts; nothing is read from or written to
//! `%APPDATA%\Mozilla`.

use std::fmt::Write as _;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::json;

use mesaved::config::{home_dir, GeoInfo};
use mesaved::locale;

/// Id of the bundled toolbar extension.
pub const EXTENSION_ID: &str = "mesaved-ui@mesaved.local";
/// Toolbar widget id Firefox derives from [`EXTENSION_ID`].
pub const WIDGET_ID: &str = "mesaved-ui_mesaved_local-browser-action";
/// Firefox's stock network geolocation endpoint (restored on a direct connection).
pub const DEFAULT_GEO_PROVIDER: &str = "https://www.googleapis.com/geolocation/v1/geolocate?key=%GOOGLE_LOCATION_SERVICE_API_KEY%";
/// Languages of an unconfigured en-US Firefox (used on a direct connection).
pub const DEFAULT_LANGUAGES: [&str; 2] = ["en-US", "en"];

pub fn profiles_root() -> PathBuf {
    home_dir().join("profiles-gecko")
}

pub fn profile_dir(name: &str) -> PathBuf {
    profiles_root().join(name)
}

/// Profile names become folder names: keep them boring.
pub fn valid_profile_name(name: &str) -> bool {
    let n = name.trim();
    !n.is_empty()
        && n.len() <= 40
        && n == name
        && !n.starts_with('.')
        && !n.ends_with('.')
        && n.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '_' | '-' | '.'))
        && !matches!(n.to_ascii_uppercase().as_str(), "CON" | "PRN" | "AUX" | "NUL" | "COM1" | "LPT1")
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GeoPoint {
    pub latitude: f64,
    pub longitude: f64,
    pub accuracy: f64,
}

/// Page-visible environment for a region. Also the configuration object the
/// in-page shim receives.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Env {
    /// IANA zone, empty = the host zone (direct connection).
    pub timezone: String,
    pub locale: String,
    pub languages: Vec<String>,
    /// `Accept-Language` exactly as Firefox formats it for `languages`.
    pub accept_language: String,
    pub geolocation: Option<GeoPoint>,
    /// Apply the shim inside Web Workers / SharedWorkers too.
    pub workers: bool,
    /// The Gecko edition switches regions while pages are open.
    pub live: bool,
}

impl Env {
    /// Direct connection: nothing is overridden.
    pub fn direct(workers: bool) -> Env {
        let languages: Vec<String> = DEFAULT_LANGUAGES.iter().map(|s| s.to_string()).collect();
        Env { timezone: String::new(), locale: DEFAULT_LANGUAGES[0].into(), accept_language: firefox_accept_language(&languages), languages, geolocation: None, workers, live: true }
    }

    /// Region of a proxy exit.
    pub fn for_geo(geo: &GeoInfo, workers: bool) -> Env {
        let loc = locale::normalize_locale(&geo.locale).unwrap_or_else(|| locale::locale_for_country(&geo.country_code));
        let languages: Vec<String> = locale::accept_languages(&loc).split(',').map(str::to_string).collect();
        let has_point = geo.latitude != 0.0 || geo.longitude != 0.0;
        Env {
            timezone: geo.timezone.clone(),
            locale: loc,
            accept_language: firefox_accept_language(&languages),
            languages,
            geolocation: has_point.then(|| GeoPoint { latitude: round5(geo.latitude), longitude: round5(geo.longitude), accuracy: 50.0 }),
            workers,
            live: true,
        }
    }

    pub fn from_geo_option(geo: Option<&GeoInfo>, workers: bool) -> Env {
        geo.map(|g| Env::for_geo(g, workers)).unwrap_or_else(|| Env::direct(workers))
    }
}

fn round5(v: f64) -> f64 {
    (v * 100_000.0).round() / 100_000.0
}

/// `Accept-Language` the way current Gecko derives it from
/// `intl.accept_languages`: q drops by 0.1 per entry, e.g.
/// `tr-TR,tr;q=0.9,en-US;q=0.8,en;q=0.7` (verified against Firefox ESR 153).
pub fn firefox_accept_language(languages: &[String]) -> String {
    let mut out = String::new();
    for (i, lang) in languages.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(lang);
        if i > 0 {
            let _ = write!(out, ";q=0.{}", 10usize.saturating_sub(i).max(1));
        }
    }
    out
}

/// Values baked into a profile at launch.
#[derive(Debug, Clone)]
pub struct LaunchSettings {
    pub relay_port: u16,
    /// The supervisor's control API: the only loopback address that is not
    /// sent to the relay (the toolbar extension talks to it directly).
    pub control_port: u16,
    pub env: Env,
    pub webrtc_disabled: bool,
}

fn js_string(s: &str) -> String {
    serde_json::to_string(s).expect("strings always serialise")
}

/// The network geolocation response Gecko expects, as a `data:` URL: the
/// browser's own provider then reports the proxy region without any request
/// leaving the machine.
pub fn geolocation_data_url(p: &GeoPoint) -> String {
    format!("data:application/json,{{\"location\":{{\"lat\":{},\"lng\":{}}},\"accuracy\":{}}}", p.latitude, p.longitude, p.accuracy)
}

/// `browser.uiCustomization.state` for a new profile: MeSaved's button sits
/// directly after the address bar.
pub fn ui_customization_state() -> String {
    json!({
        "placements": {
            "widget-overflow-fixed-list": [],
            "unified-extensions-area": [],
            "nav-bar": [
                "back-button", "forward-button", "stop-reload-button", "customizableui-special-spring1", "vertical-spacer",
                "urlbar-container", WIDGET_ID, "customizableui-special-spring2", "downloads-button", "unified-extensions-button"
            ],
            "toolbar-menubar": ["menubar-items"],
            "TabsToolbar": ["tabbrowser-tabs", "new-tab-button", "alltabs-button"],
            "vertical-tabs": [],
            "PersonalToolbar": ["personal-bookmarks"]
        },
        "seen": [WIDGET_ID, "developer-button", "save-to-pocket-button", "fxa-toolbar-menu-button"],
        "dirtyAreaCache": ["nav-bar", "toolbar-menubar", "TabsToolbar", "PersonalToolbar", "vertical-tabs"],
        "currentVersion": 20,
        "newElementCount": 2
    })
    .to_string()
}

/// Preferences applied on every start (they win over `prefs.js`).
/// `first_run` adds the ones that must only seed a new profile.
pub fn user_js(s: &LaunchSettings, first_run: bool) -> String {
    let mut out = String::from(
        "// Generated by MeSaved on every launch. Do not edit: changes are overwritten.\n\
         // Custom preferences belong in about:config (kept in prefs.js) unless listed here.\n\n",
    );
    let mut pref = |name: &str, value: String| {
        let _ = writeln!(out, "user_pref({}, {});", js_string(name), value);
    };
    let b = |v: bool| v.to_string();
    let i = |v: i64| v.to_string();
    let st = |v: &str| js_string(v);
    let port = s.relay_port as i64;

    // --- Network: everything goes to MeSaved's loopback relay, which adds the
    // upstream credentials (no auth prompt) and can switch upstream live.
    pref("network.proxy.type", i(1));
    pref("network.proxy.http", st("127.0.0.1"));
    pref("network.proxy.http_port", i(port));
    pref("network.proxy.ssl", st("127.0.0.1"));
    pref("network.proxy.ssl_port", i(port));
    pref("network.proxy.socks", st("127.0.0.1"));
    pref("network.proxy.socks_port", i(port));
    pref("network.proxy.socks_version", i(5));
    pref("network.proxy.share_proxy_settings", b(true));
    // Loopback is proxied like everything else, so a page that probes
    // 127.0.0.1 / localhost meets the relay (which refuses local-network
    // destinations while a proxy is active). The one exception is the
    // supervisor's control API, which the toolbar extension reaches directly;
    // the extension itself keeps pages away from that port.
    pref("network.proxy.allow_hijacking_localhost", b(true));
    pref("network.proxy.no_proxies_on", st(&format!("127.0.0.1:{}", s.control_port)));
    // Never fall back to a direct connection when the relay refuses.
    pref("network.proxy.failover_direct", b(false));
    pref("network.proxy.allow_bypass", b(false));
    pref("network.proxy.autoconfig_url", st(""));
    pref("signon.autologin.proxy", b(false));

    // --- DNS: resolve at the proxy only.
    pref("network.proxy.socks_remote_dns", b(true));
    pref("network.proxy.socks5_remote_dns", b(true));
    pref("network.dns.disablePrefetch", b(true));
    pref("network.dns.disablePrefetchFromHTTPS", b(true));
    pref("network.trr.mode", i(5));
    pref("network.trr.uri", st(""));
    pref("network.dns.native_https_query", b(false));
    // No AAAA lookups or IPv6 connections next to an IPv4-only proxy.
    pref("network.dns.disableIPv6", b(true));
    pref("network.predictor.enabled", b(false));
    pref("network.prefetch-next", b(false));
    pref("network.http.speculative-parallel-limit", i(0));
    pref("browser.urlbar.speculativeConnect.enabled", b(false));
    pref("browser.places.speculativeConnect.enabled", b(false));
    // These services probe the network with the system resolver.
    pref("network.connectivity-service.enabled", b(false));
    pref("network.captive-portal-service.enabled", b(false));
    // The push service keeps a background connection of its own.
    pref("dom.push.enabled", b(false));
    pref("dom.push.connection.enabled", b(false));
    // QUIC is UDP and cannot ride an HTTP proxy.
    pref("network.http.http3.enable", b(false));
    // `file://///server/share` would make Windows open an SMB connection.
    pref("network.file.disable_unc_paths", b(true));

    // --- WebRTC: no host candidates, nothing outside the proxy.
    pref("media.peerconnection.ice.proxy_only_if_behind_proxy", b(true));
    pref("media.peerconnection.ice.default_address_only", b(true));
    pref("media.peerconnection.ice.no_host", b(true));
    pref("media.peerconnection.ice.obfuscate_host_addresses", b(true));
    pref("media.peerconnection.enabled", b(!s.webrtc_disabled));

    // --- Region
    pref("intl.accept_languages", st(&s.env.languages.join(",")));
    pref("privacy.spoof_english", i(1));
    pref("javascript.use_us_english_locale", b(false));
    pref("geo.enabled", b(true));
    pref("geo.provider.ms-windows-location", b(false));
    pref("geo.provider.use_corelocation", b(false));
    pref("geo.provider.use_gpsd", b(false));
    pref("geo.provider.use_geoclue", b(false));
    pref("geo.provider.geoclue.always_high_accuracy", b(false));
    match &s.env.geolocation {
        Some(p) => {
            pref("geo.provider.network.url", st(&geolocation_data_url(p)));
            // The position is the proxy region's, so sites may have it.
            pref("permissions.default.geo", i(1));
        }
        None => {
            // Direct connection: Firefox's own provider and its permission
            // prompt (a real position is never shared automatically).
            pref("geo.provider.network.url", st(DEFAULT_GEO_PROVIDER));
            pref("permissions.default.geo", i(0));
        }
    }

    // --- A normal desktop session: no automation surface.
    pref("dom.webdriver.enabled", b(false));
    pref("devtools.debugger.remote-enabled", b(false));
    pref("devtools.chrome.enabled", b(false));
    pref("privacy.resistFingerprinting", b(false));

    // --- Bundled toolbar extension + normal add-on installs
    pref("xpinstall.signatures.required", b(false));
    pref("extensions.autoDisableScopes", i(0));
    pref("extensions.enabledScopes", i(15));
    pref("extensions.sideloadScopes", i(15));
    pref("extensions.startupScanScopes", i(15));
    pref("extensions.installDistroAddons", b(false));

    // --- Look: native dark Proton, plus MeSaved's userChrome polish
    pref("toolkit.legacyUserProfileCustomizations.stylesheets", b(true));
    pref("ui.systemUsesDarkTheme", i(1));
    pref("browser.theme.toolbar-theme", i(0));
    pref("browser.theme.content-theme", i(0));
    pref("browser.tabs.inTitlebar", i(1));
    pref("browser.startup.preXulSkeletonUI", b(false));
    pref("browser.aboutConfig.showWarning", b(false));

    // --- Quiet: no telemetry, studies, default-browser or account prompts
    pref("toolkit.telemetry.enabled", b(false));
    pref("toolkit.telemetry.unified", b(false));
    pref("toolkit.telemetry.archive.enabled", b(false));
    pref("toolkit.telemetry.server", st("data:,"));
    pref("toolkit.telemetry.newProfilePing.enabled", b(false));
    pref("toolkit.telemetry.shutdownPingSender.enabled", b(false));
    pref("toolkit.telemetry.updatePing.enabled", b(false));
    pref("toolkit.telemetry.bhrPing.enabled", b(false));
    pref("toolkit.telemetry.firstShutdownPing.enabled", b(false));
    pref("toolkit.telemetry.reportingpolicy.firstRun", b(false));
    pref("datareporting.healthreport.uploadEnabled", b(false));
    pref("datareporting.policy.dataSubmissionEnabled", b(false));
    pref("datareporting.policy.dataSubmissionPolicyBypassNotification", b(true));
    pref("datareporting.usage.uploadEnabled", b(false));
    pref("app.shield.optoutstudies.enabled", b(false));
    pref("app.normandy.enabled", b(false));
    pref("app.normandy.api_url", st(""));
    pref("browser.ping-centre.telemetry", b(false));
    pref("browser.newtabpage.activity-stream.feeds.telemetry", b(false));
    pref("browser.newtabpage.activity-stream.telemetry", b(false));
    pref("browser.newtabpage.activity-stream.showSponsored", b(false));
    pref("browser.newtabpage.activity-stream.showSponsoredTopSites", b(false));
    pref("browser.newtabpage.activity-stream.feeds.section.topstories", b(false));
    pref("browser.newtabpage.activity-stream.feeds.topsites", b(false));
    pref("browser.newtabpage.activity-stream.showWeather", b(false));
    pref("browser.crashReports.unsubmittedCheck.enabled", b(false));
    pref("browser.tabs.crashReporting.sendReport", b(false));
    pref("breakpad.reportURL", st(""));
    pref("browser.shell.checkDefaultBrowser", b(false));
    pref("browser.shell.didSkipDefaultBrowserCheckOnFirstRun", b(true));
    pref("default-browser-agent.enabled", b(false));
    pref("browser.aboutwelcome.enabled", b(false));
    pref("browser.preonboarding.enabled", b(false));
    pref("browser.startup.homepage_override.mstone", st("ignore"));
    pref("startup.homepage_welcome_url", st(""));
    pref("startup.homepage_welcome_url.additional", st(""));
    pref("startup.homepage_override_url", st(""));
    pref("browser.uitour.enabled", b(false));
    pref("browser.messaging-system.whatsNewPanel.enabled", b(false));
    pref("browser.newtabpage.activity-stream.asrouter.userprefs.cfr.addons", b(false));
    pref("browser.newtabpage.activity-stream.asrouter.userprefs.cfr.features", b(false));
    pref("extensions.pocket.enabled", b(false));
    pref("identity.fxaccounts.enabled", b(false));
    pref("extensions.getAddons.showPane", b(true));
    pref("extensions.htmlaboutaddons.recommendations.enabled", b(false));
    // Updates come from MeSaved (`--update-runtime`), never from Firefox's
    // own updater (which uses ProgramData and a system service).
    pref("app.update.auto", b(false));
    pref("app.update.service.enabled", b(false));
    pref("app.update.background.scheduling.enabled", b(false));
    // A session that ended with the supervisor is not a crash to recover from.
    pref("browser.sessionstore.resume_from_crash", b(false));
    pref("toolkit.startup.max_resumed_crashes", i(-1));
    // No "Open previous tabs?" bar: sessions here are deliberate, not lost.
    pref("browser.startup.couldRestoreSession.count", i(-1));
    pref("browser.taskbar.lists.enabled", b(false));
    pref("browser.shell.shortcutFavicons", b(false));

    if first_run {
        // Seed only: afterwards the user's own toolbar layout and theme win.
        pref("browser.uiCustomization.state", st(&ui_customization_state()));
        pref("extensions.activeThemeID", st("firefox-compact-dark@mozilla.org"));
        pref("browser.startup.page", i(1));
        pref("browser.startup.homepage", st("about:home"));
        pref("browser.toolbars.bookmarks.visibility", st("never"));
        pref("browser.bookmarks.restore_default_bookmarks", b(false));
    }
    out
}

/// Chrome styling: native dark Proton with a restrained MeSaved accent.
pub const USER_CHROME_CSS: &str = r#"/* MeSaved — subtle polish on top of Firefox's native dark Proton theme.
   Generated on every launch; put personal tweaks in userChrome-custom.css. */
@import url("userChrome-custom.css");

:root {
  --mesaved-accent: #2dd4bf;
  --mesaved-accent-dim: color-mix(in srgb, #2dd4bf 55%, transparent);
  --focus-outline-color: var(--mesaved-accent) !important;
  --toolbar-field-focus-border-color: var(--mesaved-accent) !important;
  --tab-loading-fill: var(--mesaved-accent) !important;
  --lwt-tab-line-color: var(--mesaved-accent) !important;
  --tab-selected-outline-color: var(--mesaved-accent-dim) !important;
  --toolbarbutton-icon-fill-attention: var(--mesaved-accent) !important;
  --urlbar-box-focus-bgcolor: color-mix(in srgb, var(--mesaved-accent) 12%, transparent) !important;
}

/* Accent line on the active tab. */
.tabbrowser-tab[selected] .tab-background,
.tabbrowser-tab[visuallyselected] .tab-background {
  box-shadow: inset 0 2px 0 0 var(--mesaved-accent), 0 0 4px rgba(0, 0, 0, 0.4) !important;
}

/* MeSaved's location button: room for the country badge, accent on hover. */
#mesaved-ui_mesaved_local-browser-action .toolbarbutton-badge-stack {
  padding-inline: 7px !important;
}
#mesaved-ui_mesaved_local-browser-action .toolbarbutton-badge {
  font-weight: 700 !important;
  letter-spacing: 0.02em;
  min-width: 16px !important;
  border-radius: 6px !important;
  box-shadow: none !important;
  margin-inline-end: -5px !important;
}
#mesaved-ui_mesaved_local-browser-action:hover .toolbarbutton-badge-stack {
  outline: 1px solid var(--mesaved-accent-dim);
  outline-offset: -1px;
}

/* No account, sync or import clutter (the features are off by policy). */
#fxa-toolbar-menu-button,
#import-button,
#appMenu-fxa-status2,
#appMenu-fxa-separator,
#appMenu-passwords-button + toolbarseparator[hidden],
#firefox-view-button,
#tabs-newtab-button ~ #firefox-view-button,
#PanelUI-fxa,
#sidebar-switcher-fxa,
#appMenu-more-from-mozilla-button2,
menuitem[data-l10n-id="menu-help-share-ideas"],
#urlbar-searchmode-switcher[hidden] {
  display: none !important;
}
"#;

/// Content styling for the built-in start pages.
pub fn user_content_css() -> String {
    let logo = mesaved::config::b64(mesaved::icon::PNG_128);
    format!(
        r#"/* MeSaved — start page branding. Generated on every launch. */
@-moz-document url("about:home"), url("about:newtab"), url("about:welcome") {{
  :root {{
    --newtab-primary-action-background: #2dd4bf !important;
    --color-accent-primary: #2dd4bf !important;
  }}
  .logo-and-wordmark .logo {{
    background-image: url("data:image/png;base64,{logo}") !important;
    background-size: contain !important;
    background-repeat: no-repeat !important;
  }}
  .logo-and-wordmark .wordmark {{
    background-image: none !important;
    fill: transparent !important;
    width: auto !important;
    display: flex !important;
    align-items: center;
  }}
  .logo-and-wordmark .wordmark::after {{
    content: "MeSaved";
    font: 600 2.4em/1 "Segoe UI Variable Display", "Segoe UI", system-ui, sans-serif;
    letter-spacing: -0.01em;
    color: #fbfbfe;
  }}
}}
@-moz-document url("about:privatebrowsing") {{
  .wordmark {{
    visibility: hidden;
  }}
}}
"#
    )
}

/// The preferences that keep every byte inside the relay, with the value
/// each must have. `{relay}` / `{control}` stand for the two session ports.
pub const STRICT_EGRESS_PREFS: [(&str, &str); 31] = [
    ("network.proxy.type", "1"),
    ("network.proxy.http", "\"127.0.0.1\""),
    ("network.proxy.http_port", "{relay}"),
    ("network.proxy.ssl", "\"127.0.0.1\""),
    ("network.proxy.ssl_port", "{relay}"),
    ("network.proxy.socks", "\"127.0.0.1\""),
    ("network.proxy.socks_port", "{relay}"),
    ("network.proxy.socks_version", "5"),
    ("network.proxy.share_proxy_settings", "true"),
    ("network.proxy.failover_direct", "false"),
    ("network.proxy.allow_bypass", "false"),
    ("network.proxy.allow_hijacking_localhost", "true"),
    ("network.proxy.no_proxies_on", "\"127.0.0.1:{control}\""),
    ("network.proxy.socks_remote_dns", "true"),
    ("network.trr.mode", "5"),
    ("network.dns.disableIPv6", "true"),
    ("network.dns.disablePrefetch", "true"),
    ("network.prefetch-next", "false"),
    ("network.predictor.enabled", "false"),
    ("network.http.speculative-parallel-limit", "0"),
    ("network.http.http3.enable", "false"),
    ("network.captive-portal-service.enabled", "false"),
    ("network.connectivity-service.enabled", "false"),
    ("network.file.disable_unc_paths", "true"),
    ("dom.push.enabled", "false"),
    ("app.update.auto", "false"),
    ("media.peerconnection.ice.proxy_only_if_behind_proxy", "true"),
    ("media.peerconnection.ice.default_address_only", "true"),
    ("media.peerconnection.ice.no_host", "true"),
    ("dom.webdriver.enabled", "false"),
    ("devtools.debugger.remote-enabled", "false"),
];

/// Check a generated `user.js` against [`STRICT_EGRESS_PREFS`].
pub fn verify_strict_egress(user_js: &str, relay_port: u16, control_port: u16) -> Result<String, String> {
    for (name, value) in STRICT_EGRESS_PREFS {
        let value = value.replace("{relay}", &relay_port.to_string()).replace("{control}", &control_port.to_string());
        let line = format!("user_pref(\"{name}\", {value});");
        if !user_js.lines().any(|l| l == line) {
            return Err(format!("user.js is missing {line}"));
        }
        let key = format!("user_pref(\"{name}\", ");
        if user_js.lines().filter(|l| l.starts_with(&key)).count() != 1 {
            return Err(format!("{name} is set more than once"));
        }
    }
    Ok(format!(
        "{} prefs: manual proxy only (failover_direct=false), loopback through the relay except 127.0.0.1:{control_port}, remote DNS, TRR off (mode 5), IPv6 off, HTTP/3 off, no prefetch / speculative connections, captive-portal + connectivity + push services off, WebRTC proxy-only",
        STRICT_EGRESS_PREFS.len()
    ))
}

/// Policies that back the same settings up at the browser level.
pub fn verify_strict_policies(policies_json: &str) -> Result<String, String> {
    let v: serde_json::Value = serde_json::from_str(policies_json).map_err(|e| format!("policies.json is not valid JSON: {e}"))?;
    let p = &v["policies"];
    let expect = [
        ("DisableAppUpdate", json!(true)),
        ("CaptivePortal", json!(false)),
        ("NetworkPrediction", json!(false)),
        ("DisableTelemetry", json!(true)),
        ("DisableFirefoxStudies", json!(true)),
    ];
    for (key, want) in &expect {
        if &p[*key] != want {
            return Err(format!("policy {key} is {} (expected {want})", p[*key]));
        }
    }
    if p["DNSOverHTTPS"]["Enabled"] != false || p["DNSOverHTTPS"]["Locked"] != true {
        return Err("policy DNSOverHTTPS is not locked off".into());
    }
    Ok("app updates, captive-portal checks, network prediction, telemetry and studies off; DNS over HTTPS locked off".into())
}

/// `distribution/policies.json`: no telemetry, Pocket, accounts, studies or
/// update prompts; the bundled extension may run in private windows.
pub fn policies_json() -> String {
    let v = json!({
        "policies": {
            "DisableTelemetry": true,
            "DisableFirefoxStudies": true,
            "DisablePocket": true,
            "DisableFirefoxAccounts": true,
            "DisableAppUpdate": true,
            "CaptivePortal": false,
            "NetworkPrediction": false,
            "DNSOverHTTPS": { "Enabled": false, "Locked": true },
            "DisableDefaultBrowserAgent": true,
            "DontCheckDefaultBrowser": true,
            "DisableProfileImport": true,
            "DisableFeedbackCommands": true,
            "NoDefaultBookmarks": true,
            "SkipTermsOfUse": true,
            "OverrideFirstRunPage": "",
            "OverridePostUpdatePage": "",
            "UserMessaging": {
                "ExtensionRecommendations": false,
                "FeatureRecommendations": false,
                "UrlbarInterventions": false,
                "SkipOnboarding": true,
                "MoreFromMozilla": false,
                "FirefoxLabs": false,
                "Locked": false
            },
            "FirefoxHome": {
                "Search": true,
                "TopSites": false,
                "SponsoredTopSites": false,
                "Highlights": false,
                "Pocket": false,
                "SponsoredPocket": false,
                "Stories": false,
                "SponsoredStories": false,
                "Snippets": false,
                "Locked": false
            },
            "FirefoxSuggest": {
                "WebSuggestions": false,
                "SponsoredSuggestions": false,
                "ImproveSuggest": false,
                "Locked": false
            },
            "ExtensionSettings": {
                EXTENSION_ID: {
                    "installation_mode": "allowed",
                    "private_browsing": true,
                    "default_area": "navbar"
                }
            }
        }
    });
    serde_json::to_string_pretty(&v).expect("static JSON")
}

fn write_if_changed(path: &Path, content: &[u8]) -> io::Result<bool> {
    if fs::read(path).map(|old| old == content).unwrap_or(false) {
        return Ok(false);
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, content)?;
    Ok(true)
}

/// Put `policies.json` into the runtime (`<runtime>/distribution/`).
pub fn install_policies(runtime_dir: &Path) -> io::Result<bool> {
    write_if_changed(&runtime_dir.join("distribution").join("policies.json"), policies_json().as_bytes())
}

/// Write everything a launch needs into the profile folder. Returns true
/// when the profile is new.
pub fn write_profile(dir: &Path, settings: &LaunchSettings, xpi: &[u8]) -> io::Result<bool> {
    fs::create_dir_all(dir)?;
    let first_run = !dir.join("prefs.js").exists();
    fs::write(dir.join("user.js"), user_js(settings, first_run))?;
    let chrome = dir.join("chrome");
    fs::create_dir_all(&chrome)?;
    fs::write(chrome.join("userChrome.css"), USER_CHROME_CSS)?;
    fs::write(chrome.join("userContent.css"), user_content_css())?;
    let custom = chrome.join("userChrome-custom.css");
    if !custom.exists() {
        fs::write(&custom, "/* Your own userChrome rules. MeSaved never overwrites this file. */\n")?;
    }
    let ext_dir = dir.join("extensions");
    fs::create_dir_all(&ext_dir)?;
    // Replace atomically so Firefox never sees a half-written package.
    let target = ext_dir.join(format!("{EXTENSION_ID}.xpi"));
    let tmp = ext_dir.join(format!("{EXTENSION_ID}.xpi.tmp"));
    fs::write(&tmp, xpi)?;
    fs::rename(&tmp, &target)?;
    Ok(first_run)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tr() -> GeoInfo {
        GeoInfo { ip: "203.0.113.7".into(), country: "Türkiye".into(), country_code: "TR".into(), city: "Istanbul".into(), latitude: 41.01384, longitude: 28.949661, timezone: "Europe/Istanbul".into(), locale: "tr-TR".into(), ..Default::default() }
    }

    fn settings() -> LaunchSettings {
        LaunchSettings { relay_port: 49152, control_port: 49153, env: Env::for_geo(&tr(), true), webrtc_disabled: false }
    }

    fn pref_value<'a>(js: &'a str, name: &str) -> Option<&'a str> {
        let key = format!("user_pref(\"{name}\", ");
        let start = js.find(&key)? + key.len();
        let end = js[start..].find(");\n")? + start;
        Some(&js[start..end])
    }

    #[test]
    fn user_js_routes_everything_through_the_relay() {
        let js = user_js(&settings(), true);
        assert_eq!(pref_value(&js, "network.proxy.type"), Some("1"));
        for p in ["http", "ssl", "socks"] {
            assert_eq!(pref_value(&js, &format!("network.proxy.{p}")), Some("\"127.0.0.1\""), "{p}");
            assert_eq!(pref_value(&js, &format!("network.proxy.{p}_port")), Some("49152"), "{p}");
        }
        assert_eq!(pref_value(&js, "network.proxy.socks_version"), Some("5"));
        assert_eq!(pref_value(&js, "network.proxy.failover_direct"), Some("false"));
        // Loopback goes to the relay too; only the control API is exempt.
        assert_eq!(pref_value(&js, "network.proxy.allow_hijacking_localhost"), Some("true"));
        assert_eq!(pref_value(&js, "network.proxy.no_proxies_on"), Some("\"127.0.0.1:49153\""));
    }

    #[test]
    fn user_js_has_every_strict_egress_pref() {
        let js = user_js(&settings(), true);
        let report = verify_strict_egress(&js, 49152, 49153).unwrap();
        assert!(report.contains("failover_direct=false"), "{report}");
        for (name, value) in [
            ("network.proxy.failover_direct", "false"),
            ("network.proxy.share_proxy_settings", "true"),
            ("network.http.http3.enable", "false"),
            ("network.trr.mode", "5"),
            ("network.dns.disableIPv6", "true"),
            ("network.prefetch-next", "false"),
            ("network.predictor.enabled", "false"),
            ("network.http.speculative-parallel-limit", "0"),
            ("network.captive-portal-service.enabled", "false"),
            ("network.connectivity-service.enabled", "false"),
            ("dom.push.enabled", "false"),
            ("app.update.auto", "false"),
        ] {
            assert_eq!(pref_value(&js, name), Some(value), "{name}");
        }
        // A wrong port or a relaxed pref is caught.
        assert!(verify_strict_egress(&js, 49152, 1).is_err());
        assert!(verify_strict_egress(&js.replace("\"network.proxy.failover_direct\", false", "\"network.proxy.failover_direct\", true"), 49152, 49153).is_err());
        assert!(verify_strict_egress(&js.replace("\"network.http.http3.enable\", false", "\"network.http.http3.enable\", true"), 49152, 49153).is_err());
        // The same holds for a direct-mode launch: the route can change live.
        let direct = LaunchSettings { relay_port: 7, control_port: 8, env: Env::direct(true), webrtc_disabled: true };
        verify_strict_egress(&user_js(&direct, false), 7, 8).unwrap();
    }

    #[test]
    fn policies_back_the_strict_settings_up() {
        verify_strict_policies(&policies_json()).unwrap();
        assert!(verify_strict_policies(&policies_json().replace("\"CaptivePortal\": false", "\"CaptivePortal\": true")).is_err());
    }

    #[test]
    fn user_js_has_dns_webrtc_and_clean_session_prefs() {
        let js = user_js(&settings(), false);
        for (name, value) in [
            ("network.proxy.socks_remote_dns", "true"),
            ("network.dns.disablePrefetch", "true"),
            ("network.trr.mode", "5"),
            ("media.peerconnection.ice.proxy_only_if_behind_proxy", "true"),
            ("media.peerconnection.ice.default_address_only", "true"),
            ("media.peerconnection.ice.no_host", "true"),
            ("media.peerconnection.enabled", "true"),
            ("dom.webdriver.enabled", "false"),
            ("xpinstall.signatures.required", "false"),
            ("extensions.autoDisableScopes", "0"),
            ("toolkit.legacyUserProfileCustomizations.stylesheets", "true"),
            ("privacy.resistFingerprinting", "false"),
            ("toolkit.telemetry.enabled", "false"),
            ("browser.startup.preXulSkeletonUI", "false"),
        ] {
            assert_eq!(pref_value(&js, name), Some(value), "{name}");
        }
        // Seed-only prefs are absent after the first run.
        assert!(pref_value(&js, "browser.uiCustomization.state").is_none());
        let mut s = settings();
        s.webrtc_disabled = true;
        assert_eq!(pref_value(&user_js(&s, false), "media.peerconnection.enabled"), Some("false"));
    }

    #[test]
    fn user_js_syncs_region() {
        let js = user_js(&settings(), true);
        assert_eq!(pref_value(&js, "intl.accept_languages"), Some("\"tr-TR,tr,en-US,en\""));
        let geo = pref_value(&js, "geo.provider.network.url").unwrap();
        assert_eq!(geo, r#""data:application/json,{\"location\":{\"lat\":41.01384,\"lng\":28.94966},\"accuracy\":50}""#);
        assert_eq!(pref_value(&js, "permissions.default.geo"), Some("1"));
        assert_eq!(pref_value(&js, "geo.provider.ms-windows-location"), Some("false"));

        // Direct connection: nothing spoofed, and the real position is never auto-shared.
        let direct = LaunchSettings { relay_port: 1, control_port: 2, env: Env::direct(true), webrtc_disabled: false };
        let js = user_js(&direct, true);
        assert_eq!(pref_value(&js, "intl.accept_languages"), Some("\"en-US,en\""));
        assert_eq!(pref_value(&js, "permissions.default.geo"), Some("0"));
        assert!(pref_value(&js, "geo.provider.network.url").unwrap().contains("googleapis.com"));
    }

    #[test]
    fn first_run_pins_the_button_next_to_the_address_bar() {
        let js = user_js(&settings(), true);
        let raw = pref_value(&js, "browser.uiCustomization.state").unwrap();
        let state: String = serde_json::from_str(raw).unwrap();
        let v: serde_json::Value = serde_json::from_str(&state).unwrap();
        let nav: Vec<&str> = v["placements"]["nav-bar"].as_array().unwrap().iter().map(|x| x.as_str().unwrap()).collect();
        let url = nav.iter().position(|w| *w == "urlbar-container").unwrap();
        assert_eq!(nav[url + 1], WIDGET_ID);
        assert_eq!(pref_value(&js, "extensions.activeThemeID"), Some("\"firefox-compact-dark@mozilla.org\""));
    }

    #[test]
    fn every_pref_line_is_well_formed() {
        let js = user_js(&settings(), true);
        let mut n = 0;
        for line in js.lines().filter(|l| !l.is_empty() && !l.starts_with("//")) {
            assert!(line.starts_with("user_pref(\"") && line.ends_with(");"), "{line}");
            let inner = &line["user_pref(".len()..line.len() - 2];
            let v: serde_json::Value = serde_json::from_str(&format!("[{inner}]")).unwrap_or_else(|e| panic!("{line}: {e}"));
            assert_eq!(v.as_array().unwrap().len(), 2, "{line}");
            n += 1;
        }
        assert!(n > 100, "{n} prefs");
        for forbidden in ["marionette.enabled\", true", "remote-debugging", "devtools.debugger.remote-enabled\", true"] {
            assert!(!js.contains(forbidden), "{forbidden}");
        }
    }

    #[test]
    fn accept_language_matches_firefox_formatting() {
        let l = |s: &str| s.split(',').map(str::to_string).collect::<Vec<_>>();
        assert_eq!(firefox_accept_language(&l("en-US,en")), "en-US,en;q=0.9");
        assert_eq!(firefox_accept_language(&l("tr-TR,tr,en-US,en")), "tr-TR,tr;q=0.9,en-US;q=0.8,en;q=0.7");
        assert_eq!(firefox_accept_language(&l("en-US")), "en-US");
        let many: Vec<String> = (0..12).map(|i| format!("l{i}")).collect();
        assert!(firefox_accept_language(&many).ends_with("l9;q=0.1,l10;q=0.1,l11;q=0.1"));
    }

    #[test]
    fn env_follows_the_exit_region() {
        let e = Env::for_geo(&tr(), false);
        assert_eq!(e.timezone, "Europe/Istanbul");
        assert_eq!(e.locale, "tr-TR");
        assert_eq!(e.languages, ["tr-TR", "tr", "en-US", "en"]);
        assert_eq!(e.accept_language, "tr-TR,tr;q=0.9,en-US;q=0.8,en;q=0.7");
        assert_eq!(e.geolocation.as_ref().unwrap().latitude, 41.01384);
        assert!(!e.workers && e.live);
        let d = Env::direct(true);
        assert!(d.timezone.is_empty() && d.geolocation.is_none());
        assert_eq!(d.accept_language, "en-US,en;q=0.9");
        // The shim receives exactly these field names.
        let v = serde_json::to_value(&e).unwrap();
        for k in ["timezone", "locale", "languages", "geolocation", "workers", "live"] {
            assert!(v.get(k).is_some(), "{k}");
        }
    }

    #[test]
    fn policies_are_valid_and_quiet() {
        let v: serde_json::Value = serde_json::from_str(&policies_json()).unwrap();
        let p = &v["policies"];
        for k in ["DisableTelemetry", "DisablePocket", "DisableFirefoxAccounts", "DisableFirefoxStudies", "DisableAppUpdate", "DontCheckDefaultBrowser"] {
            assert_eq!(p[k], true, "{k}");
        }
        assert_eq!(p["FirefoxHome"]["SponsoredTopSites"], false);
        assert_eq!(p["ExtensionSettings"][EXTENSION_ID]["installation_mode"], "allowed");
        assert_eq!(p["ExtensionSettings"][EXTENSION_ID]["private_browsing"], true);
        // Nothing that would block normal add-on installs.
        assert!(p.get("InstallAddonsPermission").is_none());
        assert!(p["ExtensionSettings"].get("*").is_none());
    }

    #[test]
    fn profile_files_are_written_and_names_validated() {
        let dir = std::env::temp_dir().join(format!("mesaved-prof-{}", mesaved::config::new_id()));
        assert!(write_profile(&dir, &settings(), b"PK-xpi").unwrap());
        for f in ["user.js", "chrome/userChrome.css", "chrome/userContent.css", "chrome/userChrome-custom.css", "extensions/mesaved-ui@mesaved.local.xpi"] {
            assert!(dir.join(f).is_file(), "{f}");
        }
        assert!(fs::read_to_string(dir.join("chrome/userContent.css")).unwrap().contains("data:image/png;base64,"));
        fs::write(dir.join("chrome/userChrome-custom.css"), "/* mine */").unwrap();
        fs::write(dir.join("prefs.js"), "").unwrap();
        assert!(!write_profile(&dir, &settings(), b"PK-xpi2").unwrap());
        assert_eq!(fs::read_to_string(dir.join("chrome/userChrome-custom.css")).unwrap(), "/* mine */");
        assert!(!fs::read_to_string(dir.join("user.js")).unwrap().contains("uiCustomization"));
        let rt = dir.join("rt");
        assert!(install_policies(&rt).unwrap());
        assert!(!install_policies(&rt).unwrap());
        fs::remove_dir_all(&dir).unwrap();

        for ok in ["default", "Shop TR", "qa_2-b.1"] {
            assert!(valid_profile_name(ok), "{ok}");
        }
        for bad in ["", " x", "x ", "..", "a/b", "a\\b", ".hidden", "trailing.", "CON", "ünï", &"x".repeat(41)] {
            assert!(!valid_profile_name(bad), "{bad:?}");
        }
    }
}
