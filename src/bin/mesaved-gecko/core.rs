//! Supervisor state: the Gecko edition's configuration, the loopback relay
//! and everything the toolbar panel can ask for (connect / disconnect / live
//! switching, the proxy pool, profiles, sync options).
//!
//! The relay always carries the browser's traffic:
//!
//! * **direct** — toggle off, traffic leaves from the machine's own IP;
//! * **proxy** — through the selected upstream (credentials added here);
//! * **blocked** — the kill switch: while connecting, and whenever the
//!   selected location has no working proxy. Nothing falls back to direct.

use std::collections::HashSet;
use std::fs;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::{watch, Notify};

use crate::profile::{valid_profile_name, Env};
use mesaved::config::{data_dir, now_unix, ExitClass, GeoInfo, Location, PoolProxy, ProxyConfig, ProxyKind};
use mesaved::locations::{self, CheckResult};
use mesaved::proxy::{Bridge, Upstream};

pub const DEFAULT_PROFILE: &str = "default";
/// Proxies tried for one connect before giving up.
const MAX_ATTEMPTS: usize = 6;

pub fn config_path() -> PathBuf {
    data_dir().join("gecko-config.json")
}

/// One isolated browser profile (`./profiles-gecko/<name>/`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct GeckoProfile {
    pub name: String,
    /// Proxy toggle: reconnect to `location` on the next start.
    pub connected: bool,
    pub location: Location,
    pub sync_workers: bool,
    pub webrtc_disabled: bool,
    /// Strict proxy-only mode: when this profile's saved proxy does not
    /// answer at start-up, do not open the browser without asking. (Traffic
    /// is confined to the proxy in either case.)
    pub strict_proxy_only: bool,
    /// Region of the last successful connection.
    pub last_geo: Option<GeoInfo>,
}

impl Default for GeckoProfile {
    fn default() -> Self {
        GeckoProfile { name: DEFAULT_PROFILE.into(), connected: false, location: Location::Recommended, sync_workers: true, webrtc_disabled: false, strict_proxy_only: true, last_geo: None }
    }
}

impl GeckoProfile {
    pub fn named(name: &str) -> Self {
        GeckoProfile { name: name.to_string(), ..Default::default() }
    }
}

/// `data/gecko-config.json`. Proxy strings are DPAPI-protected at rest.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct GeckoConfig {
    pub version: u32,
    pub active_profile: String,
    pub profiles: Vec<GeckoProfile>,
    pub proxies: Vec<PoolProxy>,
    pub default_scheme: ProxyKind,
}

impl Default for GeckoConfig {
    fn default() -> Self {
        GeckoConfig { version: 1, active_profile: DEFAULT_PROFILE.into(), profiles: vec![GeckoProfile::default()], proxies: Vec::new(), default_scheme: ProxyKind::Http }
    }
}

impl GeckoConfig {
    pub fn load_from(path: &Path) -> GeckoConfig {
        let mut cfg = match fs::read_to_string(path) {
            Ok(text) => match serde_json::from_str::<GeckoConfig>(&text) {
                Ok(cfg) => cfg,
                Err(e) => {
                    log::error!("gecko-config.json is corrupt ({e}); keeping a backup and starting fresh");
                    let _ = fs::copy(path, path.with_extension("json.corrupt"));
                    GeckoConfig::default()
                }
            },
            Err(_) => GeckoConfig::default(),
        };
        cfg.normalize();
        cfg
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

    /// Drop unusable profile names and make sure the active one exists.
    pub fn normalize(&mut self) {
        let mut seen = HashSet::new();
        self.profiles.retain(|p| valid_profile_name(&p.name) && seen.insert(p.name.to_lowercase()));
        if self.profiles.is_empty() {
            self.profiles.push(GeckoProfile::default());
        }
        if !self.profiles.iter().any(|p| p.name == self.active_profile) {
            self.active_profile = self.profiles[0].name.clone();
        }
    }

    pub fn profile(&self) -> &GeckoProfile {
        self.profiles.iter().find(|p| p.name == self.active_profile).unwrap_or(&self.profiles[0])
    }

    fn profile_mut(&mut self) -> &mut GeckoProfile {
        let i = self.profiles.iter().position(|p| p.name == self.active_profile).unwrap_or(0);
        &mut self.profiles[i]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Direct,
    Connecting,
    Connected,
    Blocked,
}

impl Status {
    pub fn key(self) -> &'static str {
        match self {
            Status::Direct => "direct",
            Status::Connecting => "connecting",
            Status::Connected => "connected",
            Status::Blocked => "blocked",
        }
    }
}

/// Key + panel label for an exit classification.
pub fn class_info(geo: &GeoInfo) -> (&'static str, &'static str, bool) {
    let (class, heuristic) = geo.exit_class();
    let (key, label) = match class {
        ExitClass::Residential => ("residential", "Residential / Clean"),
        ExitClass::Mobile => ("mobile", "Mobile"),
        ExitClass::Datacenter => ("datacenter", "Datacenter"),
        ExitClass::FlaggedProxy => ("flagged", "Flagged proxy"),
        ExitClass::Unknown => ("unknown", "Unclassified"),
    };
    (key, label, heuristic)
}

/// Probe a proxy: tunnel latency + exit region.
pub type Lookup = Arc<dyn Fn(ProxyConfig) -> Pin<Box<dyn Future<Output = Result<(GeoInfo, u32), String>> + Send>> + Send + Sync>;

/// The real probe (latency through the proxy, then GeoIP through the proxy).
pub fn network_lookup() -> Lookup {
    Arc::new(|proxy: ProxyConfig| Box::pin(async move { locations::check(String::new(), proxy).await.outcome }))
}

struct Inner {
    cfg: GeckoConfig,
    status: Status,
    message: String,
    exit: Option<GeoInfo>,
    active_proxy: Option<String>,
    checking: HashSet<String>,
    /// Bumped by every connect / disconnect; stale attempts drop out.
    seq: u64,
    launch_env: Env,
    pending_profile: Option<String>,
    window_requests: u64,
}

pub struct Core {
    inner: Mutex<Inner>,
    rev: watch::Sender<u64>,
    pub bridge: Bridge,
    cfg_path: PathBuf,
    lookup: Lookup,
    runtime_label: Mutex<String>,
    /// Signalled when a profile switch needs the browser restarted.
    pub restart: Notify,
    extension_seen: AtomicBool,
}

impl Core {
    /// Start the relay (blocked until the first route is decided) and load
    /// the configuration. Must run inside a Tokio runtime.
    pub async fn start(cfg_path: PathBuf, lookup: Lookup) -> io::Result<Arc<Core>> {
        let cfg = GeckoConfig::load_from(&cfg_path);
        let bridge = Bridge::start(None).await?;
        bridge.set_upstream(Upstream::Blocked);
        let workers = cfg.profile().sync_workers;
        let (rev, _) = watch::channel(1u64);
        Ok(Arc::new(Core {
            inner: Mutex::new(Inner {
                cfg,
                status: Status::Direct,
                message: String::new(),
                exit: None,
                active_proxy: None,
                checking: HashSet::new(),
                seq: 0,
                launch_env: Env::direct(workers),
                pending_profile: None,
                window_requests: 0,
            }),
            rev,
            bridge,
            cfg_path,
            lookup,
            runtime_label: Mutex::new("Firefox ESR".into()),
            restart: Notify::new(),
            extension_seen: AtomicBool::new(false),
        }))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn bump(&self) {
        self.rev.send_modify(|r| *r += 1);
    }

    pub fn rev(&self) -> u64 {
        *self.rev.borrow()
    }

    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.rev.subscribe()
    }

    fn save(&self, inner: &Inner) {
        if let Err(e) = inner.cfg.save_to(&self.cfg_path) {
            log::error!("cannot save {}: {e}", self.cfg_path.display());
        }
    }

    pub fn set_runtime_label(&self, label: &str) {
        *self.runtime_label.lock().unwrap_or_else(|e| e.into_inner()) = label.to_string();
    }

    pub fn mark_extension_seen(&self) {
        if !self.extension_seen.swap(true, Ordering::Relaxed) {
            log::info!("toolbar extension connected to the control API");
        }
    }

    pub fn extension_seen(&self) -> bool {
        self.extension_seen.load(Ordering::Relaxed)
    }

    pub fn reset_extension_seen(&self) {
        self.extension_seen.store(false, Ordering::Relaxed);
    }

    pub fn status(&self) -> Status {
        self.lock().status
    }

    pub fn active_profile(&self) -> GeckoProfile {
        self.lock().cfg.profile().clone()
    }

    // ---------------------------------------------------------------- region

    fn env_locked(inner: &Inner) -> Env {
        let p = inner.cfg.profile();
        match inner.status {
            Status::Direct => Env::direct(p.sync_workers),
            Status::Connected => Env::from_geo_option(inner.exit.as_ref(), p.sync_workers),
            // While connecting or blocked the last region is kept, so pages
            // never flip back to the host's own zone.
            Status::Connecting | Status::Blocked => Env::from_geo_option(inner.exit.as_ref().or(p.last_geo.as_ref()), p.sync_workers),
        }
    }

    /// Region the browser should present right now.
    pub fn env(&self) -> Env {
        Self::env_locked(&self.lock())
    }

    /// Remember what the profile is launched with (baked into `user.js`).
    pub fn set_launch_env(&self, env: Env) {
        self.lock().launch_env = env;
        self.bump();
    }

    // ------------------------------------------------------------ connecting

    /// Parse the panel's `{kind, value}` into a location.
    pub fn parse_target(kind: &str, value: Option<&str>) -> Result<Location, String> {
        match kind {
            "recommended" => Ok(Location::Recommended),
            "country" => {
                let code = value.unwrap_or("").trim().to_ascii_uppercase();
                if code.len() == 2 && code.bytes().all(|b| b.is_ascii_alphabetic()) {
                    Ok(Location::Country(code))
                } else {
                    Err("country must be a two-letter code".into())
                }
            }
            "proxy" => match value.map(str::trim).filter(|v| !v.is_empty()) {
                Some(id) => Ok(Location::Proxy(id.to_string())),
                None => Err("proxy id is missing".into()),
            },
            other => Err(format!("unknown location kind “{other}”")),
        }
    }

    /// Start connecting to `target`. Traffic is blocked until an exit is
    /// confirmed; the outcome arrives through the state revision.
    pub fn connect(self: &Arc<Self>, target: Location) {
        let seq = {
            let mut inner = self.lock();
            inner.seq += 1;
            inner.status = Status::Connecting;
            inner.message.clear();
            inner.active_proxy = None;
            let p = inner.cfg.profile_mut();
            p.connected = true;
            p.location = target.clone();
            self.save(&inner);
            inner.seq
        };
        self.bridge.set_upstream(Upstream::Blocked);
        self.bump();
        let me = self.clone();
        tokio::spawn(async move { me.run_connect(seq, target).await });
    }

    fn fail(&self, seq: u64, message: String) {
        let mut inner = self.lock();
        if inner.seq != seq {
            return;
        }
        log::warn!("connect failed: {message}");
        inner.status = Status::Blocked;
        inner.message = message;
        inner.active_proxy = None;
        drop(inner);
        self.bridge.set_upstream(Upstream::Blocked);
        self.bump();
    }

    async fn run_connect(self: Arc<Self>, seq: u64, target: Location) {
        let (candidates, label) = {
            let inner = self.lock();
            let pool = &inner.cfg.proxies;
            let label = locations::describe(pool, &target);
            // Pair every candidate with its pool id (candidates carry none).
            let list = locations::candidates(pool, &target, None).map(|list| {
                list.into_iter()
                    .filter_map(|c| {
                        let proxy = c.proxy?;
                        let id = pool.iter().find(|p| p.proxy().ok().as_ref() == Some(&proxy))?.id.clone();
                        Some((id, proxy))
                    })
                    .collect::<Vec<_>>()
            });
            (list, label)
        };
        let candidates = match candidates {
            Ok(list) if !list.is_empty() => list,
            Ok(_) => return self.fail(seq, format!("No usable proxy for {label}.")),
            Err(_) if matches!(target, Location::Recommended) => return self.fail(seq, "No working proxy yet. Add one, or run “Check all”.".into()),
            Err(_) if matches!(target, Location::Country(_)) => return self.fail(seq, format!("No working proxy for {label}. Pick another location or re-check the proxies.")),
            Err(e) => return self.fail(seq, e),
        };

        let mut last_error = String::new();
        for (id, proxy) in candidates.into_iter().take(MAX_ATTEMPTS) {
            let outcome = (self.lookup)(proxy.clone()).await;
            let mut inner = self.lock();
            if inner.seq != seq {
                return;
            }
            let wrong_country = match (&target, &outcome) {
                (Location::Country(code), Ok((geo, _))) if !geo.country_code.eq_ignore_ascii_case(code) => Some(geo.country_code.clone()),
                _ => None,
            };
            locations::apply(&mut inner.cfg.proxies, CheckResult { id: id.clone(), outcome: outcome.clone() });
            match outcome {
                Ok((geo, _)) if wrong_country.is_none() => {
                    log::info!("connected via {} — {}", proxy.display_redacted(), geo.summary());
                    inner.status = Status::Connected;
                    inner.message.clear();
                    inner.active_proxy = Some(id);
                    inner.cfg.profile_mut().last_geo = Some(geo.clone());
                    inner.exit = Some(geo);
                    self.save(&inner);
                    drop(inner);
                    self.bridge.set_upstream(Upstream::Proxy(proxy));
                    self.bump();
                    return;
                }
                Ok(_) => last_error = format!("{} now exits in {}", proxy.display_redacted(), wrong_country.unwrap_or_default()),
                Err(e) => last_error = format!("{}: {e}", proxy.display_redacted()),
            }
            self.save(&inner);
            drop(inner);
            self.bump();
        }
        self.fail(seq, format!("No working proxy for {label}. Last error: {last_error}"));
    }

    /// Toggle off: traffic leaves directly from this machine.
    pub fn disconnect(&self) {
        {
            let mut inner = self.lock();
            inner.seq += 1;
            inner.status = Status::Direct;
            inner.message.clear();
            inner.exit = None;
            inner.active_proxy = None;
            inner.cfg.profile_mut().connected = false;
            self.save(&inner);
        }
        self.bridge.set_upstream(Upstream::Direct);
        self.bump();
    }

    /// Decide the route for the active profile before the browser starts:
    /// reconnect when its toggle was on, otherwise go direct. Returns once
    /// the connection settled or `timeout` passed (the kill switch stays on
    /// while a slow connect finishes in the background). The returned status
    /// is `Direct`, `Connected`, or — when the proxy did not come up —
    /// `Blocked` / `Connecting`; the relay passes nothing in the last two.
    pub async fn initial_route(self: &Arc<Self>, timeout: Duration) -> Status {
        let profile = self.active_profile();
        {
            let mut inner = self.lock();
            inner.exit = None;
            inner.active_proxy = None;
            inner.message.clear();
        }
        if !profile.connected {
            self.disconnect();
            return Status::Direct;
        }
        let mut rx = self.subscribe();
        self.connect(profile.location.clone());
        let settled = async {
            loop {
                if self.status() != Status::Connecting {
                    break;
                }
                if rx.changed().await.is_err() {
                    break;
                }
            }
        };
        if tokio::time::timeout(timeout, settled).await.is_err() {
            log::warn!("still connecting after {timeout:?}; traffic stays blocked until the proxy answers");
        }
        self.status()
    }

    /// Why the last connect did not succeed (empty while connecting or connected).
    pub fn connection_message(&self) -> String {
        self.lock().message.clone()
    }

    // ------------------------------------------------------------------ pool

    /// Add pasted proxies. Returns (added, duplicates, per-line errors).
    pub fn add_proxies(self: &Arc<Self>, text: &str, scheme: ProxyKind) -> (usize, usize, Vec<String>) {
        let (parsed, errors) = locations::parse_bulk(text, scheme);
        let mut added = Vec::new();
        let mut duplicates = 0;
        {
            let mut inner = self.lock();
            inner.cfg.default_scheme = scheme;
            for p in parsed {
                let Ok(cfg) = p.proxy() else { continue };
                if inner.cfg.proxies.iter().any(|q| q.proxy().ok().as_ref() == Some(&cfg)) {
                    duplicates += 1;
                    continue;
                }
                added.push(p.id.clone());
                inner.cfg.proxies.push(p);
            }
            self.save(&inner);
        }
        self.bump();
        let n = added.len();
        self.check(added);
        (n, duplicates, errors)
    }

    pub fn remove_proxy(self: &Arc<Self>, id: &str) -> bool {
        let reconnect = {
            let mut inner = self.lock();
            let before = inner.cfg.proxies.len();
            inner.cfg.proxies.retain(|p| p.id != id);
            if inner.cfg.proxies.len() == before {
                return false;
            }
            inner.checking.remove(id);
            self.save(&inner);
            let in_use = inner.active_proxy.as_deref() == Some(id) || inner.cfg.profile().location == Location::Proxy(id.to_string());
            (inner.status != Status::Direct && in_use).then(|| inner.cfg.profile().location.clone())
        };
        self.bump();
        if let Some(target) = reconnect {
            // The exit in use is gone: fail over (or block), never go direct.
            self.connect(target);
        }
        true
    }

    /// Re-check proxies (latency, region, exit classification).
    pub fn check(self: &Arc<Self>, ids: Vec<String>) {
        let jobs: Vec<(String, ProxyConfig)> = {
            let mut inner = self.lock();
            let mut jobs = Vec::new();
            for id in ids {
                if inner.checking.contains(&id) {
                    continue;
                }
                let Some(p) = inner.cfg.proxies.iter().find(|p| p.id == id) else { continue };
                match p.proxy() {
                    Ok(cfg) => {
                        inner.checking.insert(id.clone());
                        jobs.push((id, cfg));
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        locations::apply(&mut inner.cfg.proxies, CheckResult { id, outcome: Err(msg) });
                    }
                }
            }
            jobs
        };
        if jobs.is_empty() {
            return;
        }
        self.bump();
        for (id, cfg) in jobs {
            let me = self.clone();
            tokio::spawn(async move {
                let outcome = (me.lookup)(cfg).await;
                {
                    let mut inner = me.lock();
                    inner.checking.remove(&id);
                    locations::apply(&mut inner.cfg.proxies, CheckResult { id, outcome });
                    me.save(&inner);
                }
                me.bump();
            });
        }
    }

    pub fn check_all(self: &Arc<Self>) {
        let ids = self.lock().cfg.proxies.iter().filter(|p| p.enabled).map(|p| p.id.clone()).collect();
        self.check(ids);
    }

    pub fn has_proxy(&self, id: &str) -> bool {
        self.lock().cfg.proxies.iter().any(|p| p.id == id)
    }

    // -------------------------------------------------------------- settings

    pub fn set_settings(&self, sync_workers: Option<bool>, webrtc_disabled: Option<bool>, strict_proxy_only: Option<bool>) {
        {
            let mut inner = self.lock();
            let p = inner.cfg.profile_mut();
            if let Some(v) = strict_proxy_only {
                p.strict_proxy_only = v;
            }
            if let Some(v) = sync_workers {
                p.sync_workers = v;
            }
            if let Some(v) = webrtc_disabled {
                p.webrtc_disabled = v;
            }
            self.save(&inner);
        }
        self.bump();
    }

    pub fn create_profile(&self, name: &str) -> Result<(), String> {
        if !valid_profile_name(name) {
            return Err("Use 1–40 letters, digits, spaces, “-”, “_” or “.” for a profile name.".into());
        }
        {
            let mut inner = self.lock();
            if inner.cfg.profiles.iter().any(|p| p.name.eq_ignore_ascii_case(name)) {
                return Err(format!("A profile named “{name}” already exists."));
            }
            inner.cfg.profiles.push(GeckoProfile::named(name));
            self.save(&inner);
        }
        self.bump();
        Ok(())
    }

    /// Ask the supervisor to restart the browser with another profile.
    pub fn request_profile_switch(&self, name: &str) -> Result<(), String> {
        {
            let mut inner = self.lock();
            if !inner.cfg.profiles.iter().any(|p| p.name == name) {
                return Err(format!("There is no profile named “{name}”."));
            }
            if inner.cfg.active_profile == name {
                return Ok(());
            }
            inner.pending_profile = Some(name.to_string());
        }
        self.restart.notify_one();
        Ok(())
    }

    pub fn take_pending_profile(&self) -> Option<String> {
        self.lock().pending_profile.take()
    }

    /// Make `name` the active profile (used at start-up and for switches).
    /// Traffic is blocked until [`Core::initial_route`] runs for it.
    pub fn activate_profile(&self, name: &str) -> Result<(), String> {
        {
            let mut inner = self.lock();
            if !inner.cfg.profiles.iter().any(|p| p.name == name) {
                if !valid_profile_name(name) {
                    return Err(format!("“{name}” is not a usable profile name."));
                }
                inner.cfg.profiles.push(GeckoProfile::named(name));
            }
            inner.cfg.active_profile = name.to_string();
            inner.seq += 1;
            inner.status = Status::Direct;
            inner.exit = None;
            inner.active_proxy = None;
            inner.message.clear();
            self.save(&inner);
        }
        self.bridge.set_upstream(Upstream::Blocked);
        self.bump();
        Ok(())
    }

    /// A second start of MeSaved for a running profile asks for a new window.
    pub fn request_window(&self) {
        self.lock().window_requests += 1;
        self.bump();
    }

    // ----------------------------------------------------------------- state

    fn target_json(inner: &Inner) -> Value {
        let loc = &inner.cfg.profile().location;
        let (kind, value) = match loc {
            Location::Recommended | Location::Custom => ("recommended", Value::Null),
            Location::Country(c) => ("country", json!(c)),
            Location::Proxy(id) => ("proxy", json!(id)),
        };
        let label = match loc {
            Location::Custom => "Recommended".to_string(),
            other => locations::describe(&inner.cfg.proxies, other),
        };
        json!({ "kind": kind, "value": value, "label": label })
    }

    /// Everything the panel shows. Never contains a proxy password.
    pub fn state_json(&self) -> Value {
        let inner = self.lock();
        let cfg = &inner.cfg;
        let profile = cfg.profile();
        let exit = inner.exit.as_ref().filter(|_| inner.status == Status::Connected).map(|g| {
            let (class, class_label, heuristic) = class_info(g);
            json!({
                "ip": g.ip, "country": g.country, "country_code": g.country_code, "region": g.region, "city": g.city,
                "timezone": g.timezone, "locale": g.locale, "isp": g.isp, "org": g.org, "asn": g.asn,
                "class": class, "class_label": class_label, "heuristic": heuristic,
            })
        });
        let proxies: Vec<Value> = cfg
            .proxies
            .iter()
            .map(|p| {
                let parsed = p.proxy().ok();
                let geo = p.last_geo.as_ref();
                let (class, class_label, _) = geo.map(class_info).unwrap_or(("unknown", "", false));
                json!({
                    "id": p.id,
                    "label": p.display(),
                    "scheme": parsed.as_ref().map(|c| c.kind.scheme()).unwrap_or(""),
                    "country": geo.map(|g| g.country.as_str()).unwrap_or(""),
                    "country_code": geo.map(|g| g.country_code.as_str()).unwrap_or(""),
                    "city": geo.map(|g| g.city.as_str()).unwrap_or(""),
                    "timezone": geo.map(|g| g.timezone.as_str()).unwrap_or(""),
                    "ip": geo.map(|g| g.ip.as_str()).unwrap_or(""),
                    "isp": geo.map(|g| if g.isp.is_empty() { g.org.as_str() } else { g.isp.as_str() }).unwrap_or(""),
                    "asn": geo.map(|g| g.asn.as_str()).unwrap_or(""),
                    "latency_ms": p.latency_ms,
                    "class": class,
                    "class_label": class_label,
                    "healthy": p.is_healthy(),
                    "error": p.last_error,
                    "checked": p.last_checked,
                    "checking": inner.checking.contains(&p.id),
                    "active": inner.active_proxy.as_deref() == Some(p.id.as_str()),
                })
            })
            .collect();
        let countries: Vec<Value> = locations::countries(&cfg.proxies)
            .into_iter()
            .map(|c| json!({ "code": c.code, "name": c.name, "count": c.count, "best_latency_ms": c.best_latency_ms, "has_clean": c.has_clean }))
            .collect();
        let active_label = inner.active_proxy.as_ref().and_then(|id| cfg.proxies.iter().find(|p| &p.id == id)).map(PoolProxy::display);
        json!({
            "rev": *self.rev.borrow(),
            "time": now_unix(),
            "window_requests": inner.window_requests,
            "app": {
                "name": "MeSaved",
                "version": env!("CARGO_PKG_VERSION"),
                "runtime": *self.runtime_label.lock().unwrap_or_else(|e| e.into_inner()),
            },
            "profile": profile.name,
            "profiles": cfg.profiles.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
            "connection": {
                "status": inner.status.key(),
                "message": inner.message,
                "target": Self::target_json(&inner),
                "proxy_id": inner.active_proxy,
                "proxy_label": active_label,
            },
            "exit": exit,
            "env": Self::env_locked(&inner),
            "launch_env": inner.launch_env,
            "settings": {
                "sync_workers": profile.sync_workers,
                "webrtc_disabled": profile.webrtc_disabled,
                "strict_proxy_only": profile.strict_proxy_only,
                "default_scheme": cfg.default_scheme.scheme(),
            },
            "proxies": proxies,
            "countries": countries,
            "extension": self.extension_seen(),
        })
    }

    /// Stop the relay (the browser is gone).
    pub fn shutdown(&self) {
        self.bridge.stop();
    }
}

#[cfg(test)]
pub mod testing {
    //! A canned probe for tests: the proxy's user name selects the region.
    use super::*;

    pub fn geo(country_code: &str) -> GeoInfo {
        let (country, city, tz, locale, lat, lon, ip, isp, asn, hosting) = match country_code {
            "TR" => ("Türkiye", "Istanbul", "Europe/Istanbul", "tr-TR", 41.0138, 28.9497, "203.0.113.7", "Turk Telekom", "AS9121", Some(false)),
            "DE" => ("Germany", "Frankfurt am Main", "Europe/Berlin", "de-DE", 50.1109, 8.6821, "198.51.100.23", "Hetzner Online GmbH", "AS24940", Some(true)),
            "JP" => ("Japan", "Tokyo", "Asia/Tokyo", "ja-JP", 35.6895, 139.6917, "192.0.2.44", "NTT Docomo", "AS9605", Some(false)),
            _ => ("United States", "New York", "America/New_York", "en-US", 40.7128, -74.006, "192.0.2.1", "Example ISP", "AS64500", Some(false)),
        };
        GeoInfo {
            ip: ip.into(),
            country: country.into(),
            country_code: country_code.into(),
            city: city.into(),
            latitude: lat,
            longitude: lon,
            timezone: tz.into(),
            locale: locale.into(),
            provider: "test".into(),
            isp: isp.into(),
            asn: asn.into(),
            hosting,
            proxy: Some(false),
            mobile: Some(country_code == "JP"),
            ..Default::default()
        }
    }

    /// Proxies whose user name is `tr` / `de` / `jp` exit there; `down` fails.
    pub fn lookup() -> Lookup {
        Arc::new(|proxy: ProxyConfig| {
            Box::pin(async move {
                tokio::time::sleep(Duration::from_millis(15)).await;
                match proxy.username.as_deref().unwrap_or("") {
                    "down" => Err("proxy unreachable: connection refused".to_string()),
                    u => Ok((geo(&u.to_ascii_uppercase()), 40 + u.len() as u32)),
                }
            })
        })
    }

    pub fn temp_config() -> PathBuf {
        std::env::temp_dir().join(format!("mesaved-gecko-cfg-{}", mesaved::config::new_id())).join("gecko-config.json")
    }

    pub async fn wait_until(core: &Arc<Core>, what: &str, pred: impl Fn(&Core) -> bool) {
        let mut rx = core.subscribe();
        let wait = async {
            while !pred(core) {
                if rx.changed().await.is_err() {
                    break;
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(10), wait).await.unwrap_or_else(|_| panic!("timed out waiting for {what}"));
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;
    use mesaved::proxy::fixtures;

    async fn core_with(lines: &str) -> Arc<Core> {
        let core = Core::start(temp_config(), lookup()).await.unwrap();
        let (added, _, errors) = core.add_proxies(lines, ProxyKind::Http);
        assert!(errors.is_empty(), "{errors:?}");
        assert!(added > 0);
        wait_until(&core, "checks", |c| c.state_json()["proxies"].as_array().unwrap().iter().all(|p| p["checking"] == false)).await;
        core
    }

    #[tokio::test]
    async fn config_round_trips_and_repairs_itself() {
        let path = temp_config();
        let mut cfg = GeckoConfig::default();
        cfg.profiles.push(GeckoProfile::named("Shop TR"));
        cfg.profiles.push(GeckoProfile::named("../evil"));
        cfg.active_profile = "missing".into();
        cfg.proxies.push(PoolProxy::new("socks5://u:secret-pass@10.0.0.1:1080", ProxyKind::Http).unwrap());
        cfg.save_to(&path).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.contains("secret-pass") || cfg!(not(windows)), "passwords are DPAPI-protected on Windows");
        let loaded = GeckoConfig::load_from(&path);
        assert_eq!(loaded.profiles.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), ["default", "Shop TR"]);
        assert_eq!(loaded.active_profile, "default");
        assert_eq!(loaded.proxies[0].proxy().unwrap().password.as_deref(), Some("secret-pass"));
        fs::write(&path, "{ not json").unwrap();
        assert_eq!(GeckoConfig::load_from(&path).profiles.len(), 1);
        assert!(path.with_extension("json.corrupt").exists());
    }

    #[tokio::test]
    async fn starts_blocked_then_goes_direct_when_the_toggle_is_off() {
        let core = Core::start(temp_config(), lookup()).await.unwrap();
        assert_eq!(core.bridge.upstream(), Upstream::Blocked, "nothing may leave before the route is decided");
        core.initial_route(Duration::from_secs(5)).await;
        assert_eq!(core.status(), Status::Direct);
        assert_eq!(core.bridge.upstream(), Upstream::Direct);
        let env = core.env();
        assert!(env.timezone.is_empty() && env.geolocation.is_none());
    }

    #[tokio::test]
    async fn connect_picks_by_country_and_hot_swaps_the_relay() {
        let core = core_with("tr:p@10.0.0.1:8080\nsocks5://de:p@10.0.0.2:1080\njp:p@10.0.0.3:8080").await;
        let st = core.state_json();
        assert_eq!(st["countries"].as_array().unwrap().len(), 3);
        assert_eq!(st["connection"]["status"], "direct");

        core.connect(Location::Country("TR".into()));
        assert_eq!(core.bridge.upstream(), Upstream::Blocked, "kill switch while connecting");
        wait_until(&core, "TR", |c| c.status() == Status::Connected).await;
        let st = core.state_json();
        assert_eq!(st["exit"]["country_code"], "TR");
        assert_eq!(st["exit"]["class"], "residential");
        assert_eq!(st["exit"]["class_label"], "Residential / Clean");
        assert_eq!(st["env"]["timezone"], "Europe/Istanbul");
        assert_eq!(st["env"]["accept_language"], "tr-TR,tr;q=0.9,en-US;q=0.8,en;q=0.7");
        assert!(matches!(core.bridge.upstream(), Upstream::Proxy(p) if p.host == "10.0.0.1"));

        // Live switch: same relay, new upstream, new region.
        let port = core.bridge.port();
        core.connect(Location::Country("DE".into()));
        wait_until(&core, "DE", |c| c.status() == Status::Connected).await;
        let st = core.state_json();
        assert_eq!(core.bridge.port(), port);
        assert!(matches!(core.bridge.upstream(), Upstream::Proxy(p) if p.host == "10.0.0.2" && p.kind == ProxyKind::Socks5));
        assert_eq!(st["exit"]["class"], "datacenter");
        assert_eq!(st["env"]["timezone"], "Europe/Berlin");
        assert_eq!(st["connection"]["target"]["kind"], "country");
        assert_eq!(st["connection"]["target"]["label"], "Germany");

        // The choice is remembered for the next start.
        let saved = GeckoConfig::load_from(&core.cfg_path);
        assert!(saved.profile().connected);
        assert_eq!(saved.profile().location, Location::Country("DE".into()));
        assert_eq!(saved.profile().last_geo.as_ref().unwrap().country_code, "DE");

        core.disconnect();
        assert_eq!(core.bridge.upstream(), Upstream::Direct);
        assert_eq!(core.state_json()["exit"], Value::Null);
        assert!(!GeckoConfig::load_from(&core.cfg_path).profile().connected);
    }

    #[tokio::test]
    async fn failures_fall_over_and_then_block_instead_of_leaking() {
        let core = core_with("down:p@10.0.0.9:8080\ntr:p@10.0.0.1:8080").await;
        let st = core.state_json();
        let down = st["proxies"].as_array().unwrap().iter().find(|p| p["healthy"] == false).unwrap();
        assert!(down["error"].as_str().unwrap().contains("unreachable"));
        let down_id = down["id"].as_str().unwrap().to_string();

        core.connect(Location::Recommended);
        wait_until(&core, "recommended", |c| c.status() != Status::Connecting).await;
        assert_eq!(core.state_json()["exit"]["country_code"], "TR");

        // A dead proxy picked explicitly: blocked, never direct.
        core.connect(Location::Proxy(down_id));
        wait_until(&core, "blocked", |c| c.status() != Status::Connecting).await;
        assert_eq!(core.status(), Status::Blocked);
        assert_eq!(core.bridge.upstream(), Upstream::Blocked);
        let st = core.state_json();
        assert!(st["connection"]["message"].as_str().unwrap().contains("No working proxy"));
        // The last region is kept while blocked.
        assert_eq!(st["env"]["timezone"], "Europe/Istanbul");

        // No proxy for a country: blocked with a clear message.
        core.connect(Location::Country("BR".into()));
        wait_until(&core, "BR", |c| c.status() != Status::Connecting).await;
        assert_eq!(core.status(), Status::Blocked);
        assert_eq!(core.bridge.upstream(), Upstream::Blocked);
    }

    /// What the supervisor's launch gate sees: a saved proxy that is dead at
    /// start-up settles as `Blocked` (never `Direct`), with the reason.
    #[tokio::test]
    async fn a_dead_saved_proxy_is_reported_at_start_up_and_stays_blocked() {
        let core = core_with("down:p@10.0.0.9:8080").await;
        let id = core.state_json()["proxies"][0]["id"].as_str().unwrap().to_string();
        core.connect(Location::Proxy(id));
        wait_until(&core, "blocked", |c| c.status() == Status::Blocked).await;
        assert!(core.active_profile().connected, "the toggle stays on: the next start must not go direct");

        // Next start of the same profile.
        let status = core.initial_route(Duration::from_secs(5)).await;
        assert_eq!(status, Status::Blocked);
        assert_eq!(core.bridge.upstream(), Upstream::Blocked);
        assert!(core.connection_message().contains("No working proxy"), "{}", core.connection_message());
        assert!(core.active_profile().strict_proxy_only);

        // A working proxy settles as Connected; no proxy at all as Direct.
        let ok = core_with("tr:p@10.0.0.1:8080").await;
        ok.connect(Location::Recommended);
        wait_until(&ok, "connect", |c| c.status() == Status::Connected).await;
        assert_eq!(ok.initial_route(Duration::from_secs(5)).await, Status::Connected);
        ok.disconnect();
        assert_eq!(ok.initial_route(Duration::from_secs(5)).await, Status::Direct);
    }

    #[tokio::test]
    async fn removing_the_exit_in_use_never_falls_back_to_direct() {
        let core = core_with("tr:p@10.0.0.1:8080").await;
        core.connect(Location::Recommended);
        wait_until(&core, "connect", |c| c.status() == Status::Connected).await;
        let id = core.state_json()["connection"]["proxy_id"].as_str().unwrap().to_string();
        assert!(core.remove_proxy(&id));
        assert!(!core.remove_proxy(&id));
        wait_until(&core, "blocked", |c| c.status() == Status::Blocked).await;
        assert_eq!(core.bridge.upstream(), Upstream::Blocked);
    }

    #[tokio::test]
    async fn pool_dedupes_reports_errors_and_never_exposes_passwords() {
        let core = Core::start(temp_config(), lookup()).await.unwrap();
        let (added, dup, errors) = core.add_proxies("tr:hunter2@10.0.0.1:8080\n10.0.0.1:8080:tr:hunter2\nnot a proxy\n# comment\n", ProxyKind::Http);
        assert_eq!((added, dup), (1, 1));
        assert_eq!(errors.len(), 1);
        assert!(errors[0].starts_with("line 3"), "{errors:?}");
        let (added, _, _) = core.add_proxies("10.0.0.5:1080:de:s3cret", ProxyKind::Socks5);
        assert_eq!(added, 1);
        wait_until(&core, "checks", |c| c.state_json()["proxies"].as_array().unwrap().iter().all(|p| p["checking"] == false)).await;
        let st = core.state_json();
        let text = st.to_string();
        assert!(!text.contains("hunter2") && !text.contains("s3cret"), "state must not carry passwords");
        assert_eq!(st["proxies"][1]["scheme"], "socks5");
        assert_eq!(st["settings"]["default_scheme"], "socks5");
    }

    #[tokio::test]
    async fn profiles_settings_and_window_requests() {
        let core = Core::start(temp_config(), lookup()).await.unwrap();
        assert!(core.create_profile("Shop TR").is_ok());
        assert!(core.create_profile("shop tr").is_err());
        assert!(core.create_profile("../x").is_err());
        assert!(core.request_profile_switch("nope").is_err());
        core.request_profile_switch("Shop TR").unwrap();
        assert_eq!(core.take_pending_profile().as_deref(), Some("Shop TR"));
        assert_eq!(core.take_pending_profile(), None);
        core.activate_profile("Shop TR").unwrap();
        assert_eq!(core.bridge.upstream(), Upstream::Blocked);
        assert_eq!(core.state_json()["settings"]["strict_proxy_only"], true, "strict mode is on by default");
        core.set_settings(Some(false), Some(true), Some(false));
        assert_eq!(core.state_json()["settings"]["strict_proxy_only"], false);
        core.set_settings(None, None, Some(true));
        let st = core.state_json();
        assert_eq!(st["settings"]["strict_proxy_only"], true);
        assert_eq!(st["profile"], "Shop TR");
        assert_eq!(st["settings"]["sync_workers"], false);
        assert_eq!(st["settings"]["webrtc_disabled"], true);
        assert_eq!(st["env"]["workers"], false);
        // Settings are per profile.
        core.activate_profile("default").unwrap();
        assert_eq!(core.state_json()["settings"]["sync_workers"], true);
        let before = core.rev();
        core.request_window();
        assert_eq!(core.state_json()["window_requests"], 1);
        assert!(core.rev() > before);
        assert_eq!(Core::parse_target("country", Some("tr")).unwrap(), Location::Country("TR".into()));
        assert!(Core::parse_target("country", Some("Turkey")).is_err());
        assert!(Core::parse_target("custom", None).is_err());
    }

    #[tokio::test]
    async fn real_traffic_follows_the_selected_exit() {
        // Two real in-process upstreams with different credentials; the
        // relay must carry the browser's traffic through whichever is active.
        let origin = fixtures::origin_server("mesaved-origin").await.unwrap();
        let seen_a = Arc::new(Mutex::new(Vec::new()));
        let seen_b = Arc::new(Mutex::new(Vec::new()));
        let a = fixtures::socks5_server("tr", "pa", seen_a.clone()).await.unwrap();
        let b = fixtures::http_proxy_server("de", "pb", seen_b.clone()).await.unwrap();
        let core = core_with(&format!("socks5://tr:pa@{a}\nhttp://de:pb@{b}")).await;
        let relay = core.bridge.addr();

        core.connect(Location::Country("TR".into()));
        wait_until(&core, "TR", |c| c.status() == Status::Connected).await;
        let body = fixtures::get_via_relay(relay, "shop.mesaved.test", origin.port()).await.unwrap();
        assert!(body.contains("mesaved-origin"));
        assert!(seen_a.lock().unwrap().iter().any(|h| h.contains("shop.mesaved.test")), "resolved at proxy A");
        assert!(seen_b.lock().unwrap().is_empty());

        core.connect(Location::Country("DE".into()));
        wait_until(&core, "DE", |c| c.status() == Status::Connected).await;
        let body = fixtures::socks5_via_relay(relay, "shop.mesaved.test", origin.port()).await.unwrap();
        assert!(body.contains("mesaved-origin"));
        assert!(seen_b.lock().unwrap().iter().any(|h| h.contains("shop.mesaved.test")), "resolved at proxy B after the switch");

        core.connect(Location::Country("BR".into()));
        wait_until(&core, "blocked", |c| c.status() == Status::Blocked).await;
        assert!(fixtures::get_via_relay(relay, "shop.mesaved.test", origin.port()).await.map(|b| !b.contains("mesaved-origin")).unwrap_or(true));
    }
}
