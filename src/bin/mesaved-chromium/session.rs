//! Browser session orchestration: relay → GeoIP → helper/prefs → launch →
//! monitor → cleanup. One session per profile.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::browser::{self, BrowserInstall, LaunchSpec};
use mesaved::config::{GeoInfo, Profile, RegionSettings};
use mesaved::geoip::{self, Route};
use crate::helper_ext::{self, HelperConfig};
use mesaved::locations::Candidate;
use mesaved::proxy::{Bridge, BridgeStats};

#[derive(Debug, Clone, PartialEq)]
pub enum Phase {
    Starting(String),
    Running,
    Stopping,
    Exited(String),
    Failed(String),
}

impl Phase {
    pub fn is_active(&self) -> bool {
        matches!(self, Phase::Starting(_) | Phase::Running | Phase::Stopping)
    }
}

#[derive(Clone)]
pub struct SessionState {
    pub phase: Phase,
    pub pid: Option<u32>,
    pub relay: Option<SocketAddr>,
    pub upstream: String,
    pub geo: Option<GeoInfo>,
    pub region: Option<RegionSettings>,
    pub started_at: Option<Instant>,
    pub stats: Option<Arc<BridgeStats>>,
    pub warnings: Vec<String>,
    /// Set when MeSaved itself asked the browser to close.
    pub stop_requested: bool,
}

impl SessionState {
    fn starting(msg: &str) -> Self {
        SessionState {
            phase: Phase::Starting(msg.into()),
            pid: None,
            relay: None,
            upstream: String::new(),
            geo: None,
            region: None,
            started_at: None,
            stats: None,
            warnings: Vec::new(),
            stop_requested: false,
        }
    }
}

pub struct LaunchRequest {
    pub profile: Profile,
    /// Proxies to try in order (from [`mesaved::locations::candidates`]).
    pub candidates: Vec<Candidate>,
    pub browser: BrowserInstall,
    /// Library extensions enabled for the profile (helper is added automatically).
    pub extension_dirs: Vec<PathBuf>,
}

type Repaint = Arc<dyn Fn() + Send + Sync>;

#[derive(Clone)]
pub struct SessionManager {
    rt: tokio::runtime::Handle,
    states: Arc<Mutex<HashMap<String, SessionState>>>,
    repaint: Arc<Mutex<Option<Repaint>>>,
}

pub fn region_from_geo(g: &GeoInfo) -> RegionSettings {
    RegionSettings { timezone: g.timezone.clone(), locale: g.locale.clone(), latitude: g.latitude, longitude: g.longitude, accuracy: 60.0 }
}

impl SessionManager {
    pub fn new(rt: tokio::runtime::Handle) -> Self {
        SessionManager { rt, states: Arc::new(Mutex::new(HashMap::new())), repaint: Arc::new(Mutex::new(None)) }
    }

    pub fn set_repaint(&self, f: impl Fn() + Send + Sync + 'static) {
        *self.repaint.lock().unwrap() = Some(Arc::new(f));
    }

    fn poke(&self) {
        if let Some(f) = self.repaint.lock().unwrap().clone() {
            f();
        }
    }

    pub fn get(&self, profile_id: &str) -> Option<SessionState> {
        self.states.lock().unwrap().get(profile_id).cloned()
    }

    pub fn active_count(&self) -> usize {
        self.states.lock().unwrap().values().filter(|s| s.phase.is_active()).count()
    }

    fn update(&self, id: &str, f: impl FnOnce(&mut SessionState)) {
        {
            let mut map = self.states.lock().unwrap();
            if let Some(s) = map.get_mut(id) {
                f(s);
            }
        }
        self.poke();
    }

    pub fn dismiss(&self, profile_id: &str) {
        let mut map = self.states.lock().unwrap();
        if map.get(profile_id).is_some_and(|s| !s.phase.is_active()) {
            map.remove(profile_id);
        }
    }

    pub fn launch(&self, req: LaunchRequest) -> Result<(), String> {
        let id = req.profile.id.clone();
        {
            let mut map = self.states.lock().unwrap();
            if map.get(&id).is_some_and(|s| s.phase.is_active()) {
                return Err("this profile is already running".into());
            }
            map.insert(id.clone(), SessionState::starting("Preparing…"));
        }
        self.poke();
        let me = self.clone();
        self.rt.spawn(async move {
            if let Err(e) = me.run(req).await {
                log::error!("session {id} failed: {e}");
                me.update(&id, |s| {
                    s.phase = Phase::Failed(e);
                    s.pid = None;
                });
            }
        });
        Ok(())
    }

    async fn run(&self, req: LaunchRequest) -> Result<(), String> {
        let id = req.profile.id.clone();
        let p = &req.profile;
        let stage = |msg: &str| self.update(&id, |s| s.phase = Phase::Starting(msg.to_string()));

        if req.candidates.is_empty() {
            return Err("No proxy to use for this location.".into());
        }
        let mut warnings = Vec::new();
        let total = req.candidates.len();
        let mut chosen = None;
        let mut failures = Vec::new();
        for (n, cand) in req.candidates.iter().enumerate() {
            let attempt = if total > 1 { format!(" ({}/{total})", n + 1) } else { String::new() };
            let bridge = match &cand.proxy {
                Some(up) => {
                    stage(&format!("Starting local proxy relay{attempt}…"));
                    Some(Bridge::start(Some(up.clone())).await.map_err(|e| format!("Cannot start proxy relay: {e}"))?)
                }
                None => None,
            };
            let upstream = match &bridge {
                Some(b) if total > 1 || cand.expected_country.is_some() => format!("{} [{}]", b.upstream_label(), cand.label),
                Some(b) => b.upstream_label().to_string(),
                None => "direct (no proxy)".into(),
            };
            self.update(&id, |s| {
                s.relay = bridge.as_ref().map(Bridge::addr);
                s.upstream = upstream.clone();
                s.stats = bridge.as_ref().map(|b| b.stats.clone());
            });
            let route = bridge.as_ref().map(|b| Route::Relay(b.addr())).unwrap_or(Route::Direct);
            if cand.proxy.is_none() && !p.auto_region {
                chosen = Some((bridge, None, cand));
                break;
            }
            stage(&format!("Detecting exit region via GeoIP (through the proxy){attempt}…"));
            match geoip::lookup(&route).await {
                Ok(g) => {
                    chosen = Some((bridge, Some(g), cand));
                    break;
                }
                Err(e) if cand.proxy.is_some() => {
                    log::warn!("candidate {} failed: {e}", cand.label);
                    failures.push(format!("{}: {e}", cand.label));
                }
                Err(e) => {
                    warnings.push(format!("GeoIP lookup failed, using manual region: {e}"));
                    chosen = Some((bridge, None, cand));
                    break;
                }
            }
        }
        let (bridge, geo, cand) = match chosen {
            Some(found) => found,
            // Strict proxy-only mode (the default): a dead proxy stops the launch.
            None if p.strict_proxy_only => {
                return Err(format!(
                    "Proxy check failed, browser not started (Strict proxy-only mode). {}",
                    failures.join(" | ")
                ));
            }
            // Strict mode off: open anyway, still wired to the proxy and
            // nothing else. Pages fail until the proxy answers; nothing is
            // ever sent around it.
            None => {
                let cand = req.candidates.iter().find(|c| c.proxy.is_some()).ok_or("No proxy to use for this location.")?;
                stage("Starting local proxy relay (proxy not answering)…");
                let bridge = Bridge::start(cand.proxy.clone()).await.map_err(|e| format!("Cannot start proxy relay: {e}"))?;
                let upstream = format!("{} [{}]", bridge.upstream_label(), cand.label);
                self.update(&id, |s| {
                    s.relay = Some(bridge.addr());
                    s.upstream = upstream.clone();
                    s.stats = Some(bridge.stats.clone());
                });
                warnings.push(format!(
                    "The proxy did not answer the pre-launch check ({}). Opened anyway because Strict proxy-only mode is off: \
                     pages will show proxy errors until it works, and the manual region is used. Traffic still cannot leave any other way.",
                    failures.join(" | ")
                ));
                failures.clear();
                (Some(bridge), None, cand)
            }
        };
        if !failures.is_empty() {
            warnings.push(format!("Skipped {} unreachable proxy(s) before connecting.", failures.len()));
        }
        if let (Some(g), Some(want)) = (&geo, &cand.expected_country) {
            if !g.country_code.eq_ignore_ascii_case(want) {
                warnings.push(format!(
                    "Exit moved to {} ({}) since the last pool check (expected {want}); region follows the actual exit.",
                    g.country, g.country_code
                ));
            }
        }
        if let Some(g) = &geo {
            let (class, heuristic) = g.exit_class();
            if class.is_risky() {
                warnings.push(format!(
                    "Exit node looks like {}{}: {}. Storefronts may show captchas or block checkout.",
                    class.label(),
                    if heuristic { " (by ISP name)" } else { "" },
                    g.network_summary()
                ));
            }
        }
        let region = match (&geo, p.auto_region) {
            (Some(g), true) => region_from_geo(g),
            _ => p.manual_region.clone(),
        };
        self.update(&id, |s| {
            s.geo = geo.clone();
            s.region = Some(region.clone());
        });

        stage("Preparing isolated profile & helper extension…");
        let udd = p.user_data_dir();
        std::fs::create_dir_all(&udd).map_err(|e| format!("Cannot create profile folder: {e}"))?;
        let helper_dir = udd.join("MeSavedHelper");
        let hcfg = HelperConfig::from_region(&region).with_workers(p.sync_workers);
        helper_ext::write(&helper_dir, &hcfg).map_err(|e| format!("Cannot write helper extension: {e}"))?;
        browser::prepare_profile(&udd, &p.name, &region, hcfg.geolocation.is_some(), bridge.is_some()).map_err(|e| format!("Cannot prepare profile: {e}"))?;

        if req.browser.kind.is_branded_chrome() && req.browser.major_version().unwrap_or(999) >= 137 {
            warnings.push(
                "Google Chrome 137+ may ignore --load-extension: the helper (timezone/geolocation/WebRTC) and unpacked extensions can be \
                 missing. Use portable Chromium for full coverage."
                    .into(),
            );
        }
        let mut exts = vec![helper_dir];
        exts.extend(req.extension_dirs.iter().filter(|d| d.join("manifest.json").is_file()).cloned());
        let spec = LaunchSpec {
            exe: req.browser.path.clone(),
            kind: req.browser.kind,
            user_data_dir: udd,
            relay: bridge.as_ref().map(Bridge::addr),
            region: region.clone(),
            extension_dirs: exts,
            start_url: Some(p.start_url.clone()).filter(|u| !u.trim().is_empty()),
        };

        stage("Launching Chromium…");
        let mut child = browser::spawn(&spec).map_err(|e| format!("Cannot start {}: {e}", req.browser.path.display()))?;
        let pid = child.id();
        for w in &warnings {
            log::warn!("{w}");
        }
        self.update(&id, |s| {
            s.phase = Phase::Running;
            s.pid = Some(pid);
            s.started_at = Some(Instant::now());
            s.warnings = warnings.clone();
        });
        log::info!("profile '{}' running (pid {pid}, {}, tz {}, locale {})", p.name, cand.label, region.timezone, region.locale);

        let started = Instant::now();
        let status = tokio::task::spawn_blocking(move || child.wait()).await.map_err(|e| e.to_string())?;
        // Chromium hands a launch for an already-open user-data-dir to the
        // existing instance and exits with code 0 almost immediately.
        let stop_requested = self.get(&id).is_some_and(|s| s.stop_requested);
        let quick = !stop_requested && started.elapsed() < Duration::from_millis(2500);
        drop(bridge);
        let phase = match status {
            Ok(st) if quick && st.success() => Phase::Exited(
                "Browser exited immediately — this profile may already be open in another window. Close it and launch again.".into(),
            ),
            Ok(st) if quick => Phase::Failed(format!("Browser exited immediately ({st}).")),
            Ok(_) => Phase::Exited("Browser closed.".into()),
            Err(e) => Phase::Failed(format!("Lost track of browser process: {e}")),
        };
        log::info!("profile '{}' session ended: {:?}", p.name, phase);
        self.update(&id, |s| {
            s.phase = phase;
            s.pid = None;
            s.stats = None;
        });
        Ok(())
    }

    /// Request a graceful close of the profile's browser (async).
    pub fn stop(&self, profile_id: &str) {
        let pid = self.get(profile_id).and_then(|s| s.pid);
        if let Some(pid) = pid {
            self.update(profile_id, |s| {
                s.phase = Phase::Stopping;
                s.stop_requested = true;
            });
            self.rt.spawn_blocking(move || browser::terminate_tree(pid));
        }
    }

    /// Close every running browser and wait (used on application exit).
    pub fn stop_all_blocking(&self) {
        let pids: Vec<u32> = self.states.lock().unwrap().values().filter_map(|s| s.pid).collect();
        let handles: Vec<_> = pids.into_iter().map(|pid| std::thread::spawn(move || browser::terminate_tree(pid))).collect();
        for h in handles {
            let _ = h.join();
        }
    }
}
