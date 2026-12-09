//! Browser session orchestration: relay → GeoIP → helper/prefs → launch →
//! monitor → cleanup. One session per profile.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::browser::{self, BrowserInstall, LaunchSpec};
use crate::config::{GeoInfo, Profile, RegionSettings};
use crate::geoip::{self, Route};
use crate::helper_ext::{self, HelperConfig};
use crate::proxy::{Bridge, BridgeStats};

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

        let proxy = p.proxy().map_err(|e| format!("Invalid proxy: {e}"))?;
        let bridge = match &proxy {
            Some(up) => {
                stage("Starting local proxy relay…");
                let b = Bridge::start(Some(up.clone())).await.map_err(|e| format!("Cannot start proxy relay: {e}"))?;
                Some(b)
            }
            None => None,
        };
        let upstream = bridge.as_ref().map(|b| b.upstream_label().to_string()).unwrap_or_else(|| "direct (no proxy)".into());
        self.update(&id, |s| {
            s.relay = bridge.as_ref().map(Bridge::addr);
            s.upstream = upstream.clone();
            s.stats = bridge.as_ref().map(|b| b.stats.clone());
        });

        let mut warnings = Vec::new();
        let route = bridge.as_ref().map(|b| Route::Relay(b.addr())).unwrap_or(Route::Direct);
        let geo = if proxy.is_some() || p.auto_region {
            stage("Detecting exit region via GeoIP (through the proxy)…");
            match geoip::lookup(&route).await {
                Ok(g) => Some(g),
                Err(e) if proxy.is_some() => {
                    return Err(format!(
                        "Proxy check failed, browser not started (prevents leaking your real network). {e}"
                    ))
                }
                Err(e) => {
                    warnings.push(format!("GeoIP lookup failed, using manual region: {e}"));
                    None
                }
            }
        } else {
            None
        };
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
        let hcfg = HelperConfig::from_region(&region);
        helper_ext::write(&helper_dir, &hcfg).map_err(|e| format!("Cannot write helper extension: {e}"))?;
        browser::prepare_profile(&udd, &p.name, &region, hcfg.geolocation.is_some()).map_err(|e| format!("Cannot prepare profile: {e}"))?;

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
        log::info!("profile '{}' running (pid {pid}, {}, tz {}, locale {})", p.name, upstream, region.timezone, region.locale);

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
