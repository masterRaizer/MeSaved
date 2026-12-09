//! Persistent configuration, data model and proxy-string parsing.
//!
//! Everything MeSaved stores lives under a single *home* directory:
//!
//! ```text
//! <home>/
//!   data/config.json      profiles, extension library, settings
//!   data/mesaved.log      rolling application log
//!   profiles/<id>/        isolated Chromium --user-data-dir per profile
//!   extensions/<id>/      unpacked extensions (Web Store installs + helper)
//!   runtime/              portable Chromium downloads
//! ```
//!
//! The home directory is the folder containing `MeSaved.exe` (portable mode)
//! when it is writable, otherwise `%LOCALAPPDATA%\MeSaved`. It can be
//! overridden with the `MESAVED_HOME` environment variable.

use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------------------
// Paths
// ---------------------------------------------------------------------------

static HOME: OnceLock<PathBuf> = OnceLock::new();

/// Root directory for all MeSaved data.
pub fn home_dir() -> &'static Path {
    HOME.get_or_init(resolve_home)
}

fn resolve_home() -> PathBuf {
    if let Some(p) = std::env::var_os("MESAVED_HOME") {
        let p = PathBuf::from(p);
        let _ = fs::create_dir_all(&p);
        return p;
    }
    if let Some(dir) = std::env::current_exe().ok().and_then(|e| e.parent().map(Path::to_path_buf)) {
        if dir_is_writable(&dir) {
            return dir;
        }
    }
    let fallback = std::env::var_os("LOCALAPPDATA")
        .or_else(|| std::env::var_os("XDG_DATA_HOME"))
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local").join("share")))
        .unwrap_or_else(std::env::temp_dir)
        .join("MeSaved");
    let _ = fs::create_dir_all(&fallback);
    fallback
}

fn dir_is_writable(dir: &Path) -> bool {
    let probe = dir.join(format!(".mesaved-write-test-{}", std::process::id()));
    match fs::write(&probe, b"ok") {
        Ok(()) => {
            let _ = fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

pub fn data_dir() -> PathBuf {
    home_dir().join("data")
}
pub fn profiles_dir() -> PathBuf {
    home_dir().join("profiles")
}
pub fn extensions_dir() -> PathBuf {
    home_dir().join("extensions")
}
pub fn runtime_dir() -> PathBuf {
    home_dir().join("runtime")
}
pub fn config_path() -> PathBuf {
    data_dir().join("config.json")
}
pub fn log_path() -> PathBuf {
    data_dir().join("mesaved.log")
}

/// Create every directory MeSaved needs.
pub fn ensure_dirs() -> io::Result<()> {
    for d in [data_dir(), profiles_dir(), extensions_dir(), runtime_dir()] {
        fs::create_dir_all(d)?;
    }
    Ok(())
}

/// Short unique identifier (time + randomness), safe for folder names.
pub fn new_id() -> String {
    use std::sync::atomic::{AtomicU32, Ordering};
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let c = COUNTER.fetch_add(1, Ordering::Relaxed);
    let mixed = (nanos as u64) ^ ((std::process::id() as u64) << 32) ^ (c as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    format!("{:010x}{:04x}", mixed & 0xff_ffff_ffff, c & 0xffff)
}

pub fn now_unix() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Proxy configuration & parsing
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ProxyKind {
    #[default]
    Http,
    Https,
    Socks5,
}

impl ProxyKind {
    pub const ALL: [ProxyKind; 3] = [ProxyKind::Http, ProxyKind::Https, ProxyKind::Socks5];

    pub fn scheme(self) -> &'static str {
        match self {
            ProxyKind::Http => "http",
            ProxyKind::Https => "https",
            ProxyKind::Socks5 => "socks5",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            ProxyKind::Http => "HTTP",
            ProxyKind::Https => "HTTPS",
            ProxyKind::Socks5 => "SOCKS5",
        }
    }

    pub fn default_port(self) -> u16 {
        match self {
            ProxyKind::Http => 8080,
            ProxyKind::Https => 443,
            ProxyKind::Socks5 => 1080,
        }
    }

    fn from_scheme(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "http" => Some(ProxyKind::Http),
            "https" => Some(ProxyKind::Https),
            "socks5" | "socks5h" | "socks" => Some(ProxyKind::Socks5),
            _ => None,
        }
    }
}

impl fmt::Display for ProxyKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// A fully parsed upstream proxy.
#[derive(Clone, PartialEq, Eq)]
pub struct ProxyConfig {
    pub kind: ProxyKind,
    pub host: String,
    pub port: u16,
    pub username: Option<String>,
    pub password: Option<String>,
}

impl fmt::Debug for ProxyConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Never print credentials in debug output / logs.
        f.write_str(&self.display_redacted())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxyParseError(pub String);

impl fmt::Display for ProxyParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for ProxyParseError {}

/// True for `host:port:user...` / `[v6]:port:user...` where host has no '@'
/// and the port is numeric, i.e. the credentials follow the port.
fn looks_like_colon_form(s: &str) -> bool {
    let after_host = if let Some(r) = s.strip_prefix('[') {
        match r.find("]:") {
            Some(i) if !r[..i].contains('@') => &r[i + 2..],
            _ => return false,
        }
    } else {
        match s.find(':') {
            Some(i) if !s[..i].contains('@') && !s[..i].is_empty() => &s[i + 1..],
            _ => return false,
        }
    };
    match after_host.find(':') {
        Some(i) => {
            let port = &after_host[..i];
            !port.is_empty() && port.len() <= 5 && port.bytes().all(|b| b.is_ascii_digit())
        }
        None => false,
    }
}

fn perr<T>(msg: impl Into<String>) -> Result<T, ProxyParseError> {
    Err(ProxyParseError(msg.into()))
}

impl ProxyConfig {
    /// Parse a proxy from any of the accepted notations:
    ///
    /// * `host:port`
    /// * `host:port:user:pass` (password may itself contain `:`)
    /// * `user:pass@host:port`
    /// * `scheme://[user:pass@]host[:port][/]` with scheme `http`, `https`,
    ///   `socks5`, `socks5h` or `socks` (credentials may be percent-encoded)
    /// * IPv6 hosts in brackets, e.g. `[2001:db8::1]:1080`
    ///
    /// `default_kind` is used when the input has no scheme.
    pub fn parse(input: &str, default_kind: ProxyKind) -> Result<Self, ProxyParseError> {
        let s = input.trim();
        if s.is_empty() {
            return perr("proxy is empty");
        }
        if s.chars().any(char::is_whitespace) {
            return perr("proxy must not contain spaces");
        }

        let (kind, rest, is_url) = match s.find("://") {
            Some(i) => {
                let scheme = &s[..i];
                match ProxyKind::from_scheme(scheme) {
                    Some(k) => (k, &s[i + 3..], true),
                    None => return perr(format!("unsupported proxy scheme '{scheme}' (use http, https or socks5)")),
                }
            }
            None => (default_kind, s, false),
        };
        let rest = rest.trim_end_matches('/');
        if rest.contains('/') || rest.contains('?') || rest.contains('#') {
            return perr("proxy must not contain a path, query or fragment");
        }

        // Credentials before '@' (use the last '@' so passwords may contain '@').
        // The provider form host:port:user:pass takes precedence when it is
        // unambiguous, so a password like "p@ss" is not mistaken for a host.
        let (creds, hostport) = match rest.rfind('@') {
            Some(_) if !is_url && looks_like_colon_form(rest) => (None, rest),
            Some(i) => (Some(&rest[..i]), &rest[i + 1..]),
            None => (None, rest),
        };

        let (host, port, trailing) = split_host_port(hostport, kind)?;

        let (username, password) = if let Some(c) = creds {
            if trailing.is_some() {
                return perr("credentials given twice (user:pass@ and :user:pass)");
            }
            let (u, p) = match c.find(':') {
                Some(i) => (&c[..i], Some(&c[i + 1..])),
                None => (c, None),
            };
            let u = if is_url { percent_decode(u)? } else { u.to_string() };
            let p = match p {
                Some(p) if is_url => Some(percent_decode(p)?),
                Some(p) => Some(p.to_string()),
                None => None,
            };
            (Some(u), p)
        } else if let Some(t) = trailing {
            if is_url {
                return perr("unexpected text after port");
            }
            match t.find(':') {
                Some(i) => (Some(t[..i].to_string()), Some(t[i + 1..].to_string())),
                None => return perr("expected host:port:user:pass"),
            }
        } else {
            (None, None)
        };

        let username = username.filter(|u| !u.is_empty());
        if username.is_none() && password.as_deref().is_some_and(|p| !p.is_empty()) {
            return perr("password given without username");
        }
        let password = if username.is_some() { password.or(Some(String::new())) } else { None };

        if let Some(u) = &username {
            if u.len() > 255 || password.as_deref().map(str::len).unwrap_or(0) > 255 {
                return perr("username/password longer than 255 bytes");
            }
        }

        Ok(ProxyConfig { kind, host, port, username, password })
    }

    pub fn has_auth(&self) -> bool {
        self.username.is_some()
    }

    /// `host:port` with IPv6 bracketing.
    pub fn host_port(&self) -> String {
        format_host_port(&self.host, self.port)
    }

    /// Full URL including percent-encoded credentials (for storage / reqwest).
    pub fn to_url(&self) -> String {
        let mut s = format!("{}://", self.kind.scheme());
        if let Some(u) = &self.username {
            s.push_str(&percent_encode(u));
            s.push(':');
            s.push_str(&percent_encode(self.password.as_deref().unwrap_or("")));
            s.push('@');
        }
        s.push_str(&self.host_port());
        s
    }

    /// URL with remote DNS semantics for SOCKS (`socks5h://`), used by reqwest
    /// so hostnames are never resolved locally.
    pub fn to_remote_dns_url(&self) -> String {
        let url = self.to_url();
        if self.kind == ProxyKind::Socks5 {
            url.replacen("socks5://", "socks5h://", 1)
        } else {
            url
        }
    }

    /// Human-readable form without the password.
    pub fn display_redacted(&self) -> String {
        match &self.username {
            Some(u) => format!("{}://{}:•••@{}", self.kind.scheme(), u, self.host_port()),
            None => format!("{}://{}", self.kind.scheme(), self.host_port()),
        }
    }
}

/// Parse `host:port[:rest]`, returning optional trailing text after the port.
fn split_host_port(s: &str, kind: ProxyKind) -> Result<(String, u16, Option<&str>), ProxyParseError> {
    let (host, after) = if let Some(stripped) = s.strip_prefix('[') {
        let end = match stripped.find(']') {
            Some(e) => e,
            None => return perr("unterminated IPv6 address"),
        };
        let h = &stripped[..end];
        if h.parse::<std::net::Ipv6Addr>().is_err() {
            return perr(format!("invalid IPv6 address '{h}'"));
        }
        let after = &stripped[end + 1..];
        let after = match after.strip_prefix(':') {
            Some(a) => Some(a),
            None if after.is_empty() => None,
            None => return perr("unexpected text after IPv6 address"),
        };
        (h.to_string(), after)
    } else {
        match s.find(':') {
            Some(i) => (s[..i].to_string(), Some(&s[i + 1..])),
            None => (s.to_string(), None),
        }
    };

    if host.is_empty() {
        return perr("missing proxy host");
    }
    if !host.contains(':') && !host.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_') {
        return perr(format!("invalid proxy host '{host}'"));
    }

    let (port, trailing) = match after {
        None => (kind.default_port(), None),
        Some(a) => {
            let (p, t) = match a.find(':') {
                Some(i) => (&a[..i], Some(&a[i + 1..])),
                None => (a, None),
            };
            let port: u16 = match p.parse() {
                Ok(v) if v != 0 => v,
                _ => return perr(format!("invalid proxy port '{p}'")),
            };
            (port, t)
        }
    };
    Ok((host, port, trailing))
}

pub fn format_host_port(host: &str, port: u16) -> String {
    if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

fn percent_decode(s: &str) -> Result<String, ProxyParseError> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            if i + 2 >= b.len() {
                return perr("bad percent-encoding in credentials");
            }
            let hex = std::str::from_utf8(&b[i + 1..i + 3]).map_err(|_| ProxyParseError("bad percent-encoding".into()))?;
            let v = u8::from_str_radix(hex, 16).map_err(|_| ProxyParseError("bad percent-encoding in credentials".into()))?;
            out.push(v);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| ProxyParseError("credentials are not valid UTF-8".into()))
}

fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for &c in s.as_bytes() {
        if c.is_ascii_alphanumeric() || matches!(c, b'-' | b'.' | b'_' | b'~') {
            out.push(c as char);
        } else {
            out.push_str(&format!("%{c:02X}"));
        }
    }
    out
}

// ---------------------------------------------------------------------------
// GeoIP result model (shared between geoip / browser / ui)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct GeoInfo {
    pub ip: String,
    pub country: String,
    pub country_code: String,
    pub region: String,
    pub city: String,
    pub latitude: f64,
    pub longitude: f64,
    pub timezone: String,
    /// BCP-47 primary locale, e.g. `tr-TR`.
    pub locale: String,
    pub provider: String,
    pub checked_at: u64,
    /// Internet service provider of the exit IP (e.g. "Turk Telekom").
    pub isp: String,
    /// Organisation the IP block is registered to.
    pub org: String,
    /// Autonomous system, normalised to `AS<number>` (e.g. "AS9121").
    pub asn: String,
    /// Name of the autonomous system, when the provider reports it.
    pub as_name: String,
    /// Provider flags (`None` = provider did not say).
    pub hosting: Option<bool>,
    pub proxy: Option<bool>,
    pub mobile: Option<bool>,
}

/// How regional storefronts are likely to classify a proxy's exit IP.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitClass {
    /// Provider flags say: not hosting, not proxy, not mobile.
    Residential,
    /// Cellular carrier IP.
    Mobile,
    /// Hosting / datacenter range (flagged by the provider or by ISP name).
    Datacenter,
    /// Known proxy / VPN / Tor exit.
    FlaggedProxy,
    /// No flags available.
    Unknown,
}

impl ExitClass {
    pub fn label(self) -> &'static str {
        match self {
            ExitClass::Residential => "Clean · Residential",
            ExitClass::Mobile => "Mobile",
            ExitClass::Datacenter => "Datacenter",
            ExitClass::FlaggedProxy => "Flagged proxy / VPN",
            ExitClass::Unknown => "Unclassified",
        }
    }

    /// Whether storefronts commonly treat this class with extra suspicion.
    pub fn is_risky(self) -> bool {
        matches!(self, ExitClass::Datacenter | ExitClass::FlaggedProxy)
    }
}

/// Well-known hosting / cloud networks, used only when the provider returned
/// no `hosting` flag.
const DATACENTER_HINTS: &[&str] = &[
    "hosting", "datacenter", "data center", "data-center", "colocation", "cloud", "server", "vps", "dedicated",
    "amazon", "aws", "google llc", "microsoft", "azure", "digitalocean", "ovh", "hetzner", "linode", "akamai", "vultr",
    "choopa", "leaseweb", "m247", "contabo", "scaleway", "online s.a.s", "oracle", "alibaba", "tencent", "cloudflare",
    "fastly", "datacamp", "cdn77", "hostinger", "ionos", "kamatera", "upcloud", "psychz", "quadranet", "zenlayer",
];

impl GeoInfo {
    /// Exit-node classification from provider flags, falling back to an
    /// ISP-name heuristic. The second value is true when it is a heuristic.
    pub fn exit_class(&self) -> (ExitClass, bool) {
        if self.proxy == Some(true) {
            return (ExitClass::FlaggedProxy, false);
        }
        if self.hosting == Some(true) {
            return (ExitClass::Datacenter, false);
        }
        if self.mobile == Some(true) {
            return (ExitClass::Mobile, false);
        }
        if self.hosting == Some(false) {
            return (ExitClass::Residential, false);
        }
        let names = format!("{} {} {}", self.isp, self.org, self.as_name).to_ascii_lowercase();
        if DATACENTER_HINTS.iter().any(|h| names.contains(h)) {
            return (ExitClass::Datacenter, true);
        }
        (ExitClass::Unknown, false)
    }

    /// "Turk Telekom · AS9121 · Clean · Residential" style one-liner.
    pub fn network_summary(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        let who = if !self.isp.is_empty() { &self.isp } else { &self.org };
        if !who.is_empty() {
            parts.push(who.clone());
        }
        if !self.org.is_empty() && self.org != *who {
            parts.push(format!("org {}", self.org));
        }
        if !self.asn.is_empty() {
            parts.push(self.asn.clone());
        }
        let (class, heuristic) = self.exit_class();
        parts.push(if heuristic { format!("{} (by ISP name)", class.label()) } else { class.label().to_string() });
        parts.join(" · ")
    }
}

impl GeoInfo {
    pub fn summary(&self) -> String {
        let place = [self.city.as_str(), self.country.as_str()]
            .iter()
            .filter(|s| !s.is_empty())
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        format!("{} · {} · {} · {}", self.ip, place, self.timezone, self.locale)
    }
}

/// Region/environment values actually applied to a browser session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RegionSettings {
    pub timezone: String,
    pub locale: String,
    pub latitude: f64,
    pub longitude: f64,
    /// Geolocation accuracy in metres reported to pages.
    pub accuracy: f64,
}

impl Default for RegionSettings {
    fn default() -> Self {
        RegionSettings { timezone: "UTC".into(), locale: "en-US".into(), latitude: 0.0, longitude: 0.0, accuracy: 50.0 }
    }
}

// ---------------------------------------------------------------------------
// Profiles, extensions, settings
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Profile {
    pub id: String,
    pub name: String,
    /// Proxy string as typed by the user, protected at rest (DPAPI on Windows).
    pub proxy_protected: String,
    /// Scheme used for proxy strings without `scheme://`.
    pub proxy_default_kind: ProxyKind,
    /// When true, timezone / locale / geolocation follow the proxy's GeoIP.
    pub auto_region: bool,
    /// Manual region values (used when `auto_region` is false, or as fallback).
    pub manual_region: RegionSettings,
    /// Extension library ids enabled for this profile.
    pub extensions: Vec<String>,
    pub start_url: String,
    pub notes: String,
    pub last_geo: Option<GeoInfo>,
    pub created_at: u64,
    pub last_launched_at: Option<u64>,
    /// Where the profile's traffic exits: its own proxy, or one picked from
    /// the location pool.
    pub location: Location,
    /// Apply the timezone / language shim inside Web Workers and
    /// SharedWorkers too (turn off for sites with a strict `worker-src` CSP).
    pub sync_workers: bool,
    /// Do not open the browser unless the profile's proxy answered the
    /// pre-launch check. Off only skips that check: traffic still has no way
    /// out except through the proxy.
    pub strict_proxy_only: bool,
}

/// Firefox-VPN-style location choice for a profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Location {
    /// Use the proxy typed into the profile (or a direct connection).
    #[default]
    Custom,
    /// Fastest working proxy in the pool (clean exits preferred).
    Recommended,
    /// Fastest working pool proxy whose exit is in this ISO country code.
    Country(String),
    /// One specific pool proxy (by id).
    Proxy(String),
}

/// One proxy in the shared location pool.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PoolProxy {
    pub id: String,
    /// Optional user label (e.g. provider name).
    pub label: String,
    /// Proxy string, protected at rest like profile proxies.
    pub proxy_protected: String,
    pub default_kind: ProxyKind,
    pub enabled: bool,
    pub last_geo: Option<GeoInfo>,
    /// Time to open a tunnel through the proxy at the last check.
    pub latency_ms: Option<u32>,
    pub last_error: Option<String>,
    pub last_checked: Option<u64>,
}

impl Default for PoolProxy {
    fn default() -> Self {
        PoolProxy {
            id: new_id(),
            label: String::new(),
            proxy_protected: String::new(),
            default_kind: ProxyKind::Http,
            enabled: true,
            last_geo: None,
            latency_ms: None,
            last_error: None,
            last_checked: None,
        }
    }
}

impl PoolProxy {
    pub fn new(raw: &str, default_kind: ProxyKind) -> Result<Self, ProxyParseError> {
        ProxyConfig::parse(raw, default_kind)?;
        Ok(PoolProxy { proxy_protected: crate::secret::protect(raw.trim()), default_kind, ..Default::default() })
    }

    pub fn proxy_string(&self) -> String {
        crate::secret::unprotect(&self.proxy_protected).unwrap_or_default()
    }

    pub fn proxy(&self) -> Result<ProxyConfig, ProxyParseError> {
        ProxyConfig::parse(&self.proxy_string(), self.default_kind)
    }

    /// Checked successfully and not failing since.
    pub fn is_healthy(&self) -> bool {
        self.enabled && self.last_geo.is_some() && self.last_error.is_none()
    }

    pub fn display(&self) -> String {
        let px = self.proxy().map(|p| p.display_redacted()).unwrap_or_else(|_| "invalid proxy".into());
        if self.label.is_empty() {
            px
        } else {
            format!("{} ({px})", self.label)
        }
    }
}

impl Default for Profile {
    fn default() -> Self {
        Profile {
            id: new_id(),
            name: "New profile".into(),
            proxy_protected: String::new(),
            proxy_default_kind: ProxyKind::Http,
            auto_region: true,
            manual_region: RegionSettings::default(),
            extensions: Vec::new(),
            start_url: String::new(),
            notes: String::new(),
            last_geo: None,
            created_at: now_unix(),
            last_launched_at: None,
            location: Location::Custom,
            sync_workers: true,
            strict_proxy_only: true,
        }
    }
}

impl Profile {
    pub fn new(name: &str) -> Self {
        Profile { name: name.to_string(), ..Default::default() }
    }

    pub fn user_data_dir(&self) -> PathBuf {
        profiles_dir().join(&self.id)
    }

    pub fn proxy_string(&self) -> String {
        crate::secret::unprotect(&self.proxy_protected).unwrap_or_default()
    }

    pub fn set_proxy_string(&mut self, raw: &str) {
        self.proxy_protected = if raw.trim().is_empty() { String::new() } else { crate::secret::protect(raw.trim()) };
    }

    /// Parsed proxy (`Ok(None)` means a direct connection).
    pub fn proxy(&self) -> Result<Option<ProxyConfig>, ProxyParseError> {
        let raw = self.proxy_string();
        if raw.trim().is_empty() {
            Ok(None)
        } else {
            ProxyConfig::parse(&raw, self.proxy_default_kind).map(Some)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExtensionSource {
    Unpacked,
    WebStore,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtensionEntry {
    pub id: String,
    pub name: String,
    pub version: String,
    pub path: PathBuf,
    pub source: ExtensionSource,
    /// Chrome Web Store id (32 chars a-p) when installed from the store.
    pub store_id: Option<String>,
    pub added_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Settings {
    /// Explicit browser executable chosen by the user (overrides auto-detect).
    pub browser_path: Option<PathBuf>,
    /// Kill browser sessions when MeSaved exits (relay would die anyway).
    pub close_browsers_on_exit: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub version: u32,
    pub profiles: Vec<Profile>,
    pub extensions: Vec<ExtensionEntry>,
    /// Shared proxy pool behind the location picker.
    pub proxy_pool: Vec<PoolProxy>,
    pub settings: Settings,
}

impl Default for AppConfig {
    fn default() -> Self {
        AppConfig {
            version: 1,
            profiles: vec![Profile::new("Default profile")],
            extensions: Vec::new(),
            proxy_pool: Vec::new(),
            settings: Settings { browser_path: None, close_browsers_on_exit: true },
        }
    }
}

impl AppConfig {
    pub fn load() -> AppConfig {
        Self::load_from(&config_path())
    }

    pub fn load_from(path: &Path) -> AppConfig {
        match fs::read_to_string(path) {
            Ok(text) => match serde_json::from_str::<AppConfig>(&text) {
                Ok(cfg) => cfg,
                Err(e) => {
                    log::error!("config.json is corrupt ({e}); keeping a backup and starting fresh");
                    let _ = fs::copy(path, path.with_extension("json.corrupt"));
                    AppConfig::default()
                }
            },
            Err(_) => AppConfig::default(),
        }
    }

    pub fn save(&self) -> io::Result<()> {
        self.save_to(&config_path())
    }

    /// Atomic write: temp file + rename.
    pub fn save_to(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(self).map_err(io::Error::other)?;
        let tmp = path.with_extension("json.tmp");
        fs::write(&tmp, json)?;
        fs::rename(&tmp, path)
    }

    pub fn profile(&self, id: &str) -> Option<&Profile> {
        self.profiles.iter().find(|p| p.id == id)
    }

    pub fn profile_mut(&mut self, id: &str) -> Option<&mut Profile> {
        self.profiles.iter_mut().find(|p| p.id == id)
    }

    pub fn extension(&self, id: &str) -> Option<&ExtensionEntry> {
        self.extensions.iter().find(|e| e.id == id)
    }
}

/// Encode bytes as standard base64.
pub fn b64(data: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> ProxyConfig {
        ProxyConfig::parse(s, ProxyKind::Http).unwrap_or_else(|e| panic!("{s}: {e}"))
    }

    #[test]
    fn parses_host_port() {
        let c = p("1.2.3.4:8080");
        assert_eq!(c.kind, ProxyKind::Http);
        assert_eq!(c.host, "1.2.3.4");
        assert_eq!(c.port, 8080);
        assert!(c.username.is_none() && c.password.is_none());
    }

    #[test]
    fn parses_host_port_user_pass() {
        let c = p("proxy.example.com:3128:alice:s3cr:et");
        assert_eq!(c.host, "proxy.example.com");
        assert_eq!(c.port, 3128);
        assert_eq!(c.username.as_deref(), Some("alice"));
        assert_eq!(c.password.as_deref(), Some("s3cr:et"));
    }

    #[test]
    fn parses_user_pass_at_host() {
        let c = p("bob:pw@10.0.0.1:9000");
        assert_eq!(c.username.as_deref(), Some("bob"));
        assert_eq!(c.password.as_deref(), Some("pw"));
        assert_eq!(c.port, 9000);
    }

    #[test]
    fn colon_form_password_may_contain_at_sign() {
        let c = p("gw.example.com:8000:user-zone-tr:p@ss:w@rd");
        assert_eq!(c.host, "gw.example.com");
        assert_eq!(c.port, 8000);
        assert_eq!(c.username.as_deref(), Some("user-zone-tr"));
        assert_eq!(c.password.as_deref(), Some("p@ss:w@rd"));
        let v6 = p("[2001:db8::1]:1080:u:a@b");
        assert_eq!(v6.host, "2001:db8::1");
        assert_eq!(v6.password.as_deref(), Some("a@b"));
        // user:pass@host:port keeps working, including numeric passwords.
        let at = p("bob:1234@10.0.0.1:9000");
        assert_eq!((at.host.as_str(), at.port), ("10.0.0.1", 9000));
        assert_eq!(at.password.as_deref(), Some("1234"));
    }

    #[test]
    fn parses_full_urls() {
        let c = p("socks5://user:p%40ss%3Aw@gate.example.net:1080");
        assert_eq!(c.kind, ProxyKind::Socks5);
        assert_eq!(c.username.as_deref(), Some("user"));
        assert_eq!(c.password.as_deref(), Some("p@ss:w"));
        assert_eq!(c.host, "gate.example.net");

        let h = p("socks5h://gate:1081/");
        assert_eq!(h.kind, ProxyKind::Socks5);
        assert_eq!(h.port, 1081);

        let s = p("https://secure.example.com");
        assert_eq!(s.kind, ProxyKind::Https);
        assert_eq!(s.port, 443);

        let http = p("HTTP://u:@h:1");
        assert_eq!(http.username.as_deref(), Some("u"));
        assert_eq!(http.password.as_deref(), Some(""));
    }

    #[test]
    fn default_kind_applies_without_scheme() {
        let c = ProxyConfig::parse("h:1080:u:p", ProxyKind::Socks5).unwrap();
        assert_eq!(c.kind, ProxyKind::Socks5);
        assert_eq!(c.to_url(), "socks5://u:p@h:1080");
        assert_eq!(c.to_remote_dns_url(), "socks5h://u:p@h:1080");
    }

    #[test]
    fn parses_ipv6() {
        let c = p("[2001:db8::1]:1080");
        assert_eq!(c.host, "2001:db8::1");
        assert_eq!(c.host_port(), "[2001:db8::1]:1080");
        let d = p("socks5://u:p@[::1]:9050");
        assert_eq!(d.host, "::1");
        assert_eq!(d.port, 9050);
    }

    #[test]
    fn url_roundtrip_encodes_credentials() {
        let c = ProxyConfig {
            kind: ProxyKind::Http,
            host: "h".into(),
            port: 1,
            username: Some("us er".into()),
            password: Some("p@ss/w".into()),
        };
        let url = c.to_url();
        assert_eq!(url, "http://us%20er:p%40ss%2Fw@h:1");
        assert_eq!(ProxyConfig::parse(&url, ProxyKind::Http).unwrap(), c);
    }

    #[test]
    fn redacts_password() {
        let c = p("h:1:alice:topsecret");
        assert!(!c.display_redacted().contains("topsecret"));
        assert!(!format!("{c:?}").contains("topsecret"));
    }

    #[test]
    fn rejects_garbage() {
        for bad in ["", "   ", "ftp://h:1", "h:0", "h:99999", "h:abc", "h:1:useronly", "a b:1", "http://h:1/path", "[::1", "@h:1:u:p", "u:p@h:1:x:y", ":pw@h:1"] {
            assert!(ProxyConfig::parse(bad, ProxyKind::Http).is_err(), "should reject {bad:?}");
        }
    }

    #[test]
    fn config_roundtrip() {
        let dir = std::env::temp_dir().join(format!("mesaved-cfg-{}", new_id()));
        let path = dir.join("config.json");
        let mut cfg = AppConfig::default();
        cfg.profiles[0].name = "Türkiye QA".into();
        cfg.profiles[0].auto_region = false;
        cfg.save_to(&path).unwrap();
        let back = AppConfig::load_from(&path);
        assert_eq!(back.profiles[0].name, "Türkiye QA");
        assert!(!back.profiles[0].auto_region);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn ids_are_unique() {
        let a = new_id();
        let b = new_id();
        assert_ne!(a, b);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
    }
}
