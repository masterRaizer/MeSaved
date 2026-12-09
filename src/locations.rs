//! Location pool — the Firefox-VPN-style "pick a country" layer.
//!
//! The user keeps a shared pool of proxies. Each one is checked (tunnel
//! latency + GeoIP of its exit, through the proxy itself), which groups the
//! pool by exit country. A profile then chooses either its own proxy
//! ([`Location::Custom`]), the fastest working exit ([`Location::Recommended`])
//! or a country ([`Location::Country`]); at launch the candidates are tried
//! in order, so a dead proxy fails over to the next one.

use std::time::{Duration, Instant};

use crate::config::{now_unix, GeoInfo, Location, PoolProxy, ProxyConfig};
use crate::geoip::{self, Route};

/// Host used to time a tunnel through a proxy (any always-on HTTPS endpoint).
const PROBE_HOST: &str = "www.gstatic.com";
const PROBE_PORT: u16 = 443;
const PROBE_TIMEOUT: Duration = Duration::from_secs(12);

/// One country offered by the picker.
#[derive(Debug, Clone, PartialEq)]
pub struct CountryGroup {
    pub code: String,
    pub name: String,
    /// Healthy proxies exiting in this country.
    pub count: usize,
    /// Lowest measured latency among them.
    pub best_latency_ms: Option<u32>,
    /// True when at least one of them is not datacenter / flagged.
    pub has_clean: bool,
}

/// Countries reachable through the pool's healthy proxies, sorted by name.
pub fn countries(pool: &[PoolProxy]) -> Vec<CountryGroup> {
    let mut out: Vec<CountryGroup> = Vec::new();
    for p in pool.iter().filter(|p| p.is_healthy()) {
        let g = p.last_geo.as_ref().expect("healthy implies geo");
        if g.country_code.is_empty() {
            continue;
        }
        let clean = !g.exit_class().0.is_risky();
        match out.iter_mut().find(|c| c.code == g.country_code) {
            Some(c) => {
                c.count += 1;
                c.best_latency_ms = min_opt(c.best_latency_ms, p.latency_ms);
                c.has_clean |= clean;
            }
            None => out.push(CountryGroup {
                code: g.country_code.clone(),
                name: if g.country.is_empty() { g.country_code.clone() } else { g.country.clone() },
                count: 1,
                best_latency_ms: p.latency_ms,
                has_clean: clean,
            }),
        }
    }
    out.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    out
}

fn min_opt(a: Option<u32>, b: Option<u32>) -> Option<u32> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (x, None) => x,
        (None, y) => y,
    }
}

/// A proxy to try for a launch.
#[derive(Debug, Clone)]
pub struct Candidate {
    /// Shown in the session card / CLI (never contains the password).
    pub label: String,
    /// `None` = direct connection.
    pub proxy: Option<ProxyConfig>,
    /// Country the exit is expected in (pool picks only).
    pub expected_country: Option<String>,
}

/// Ordering key: clean exits first, then fastest, unknown latency last.
fn rank(p: &PoolProxy) -> (bool, u32) {
    let risky = p.last_geo.as_ref().is_some_and(|g| g.exit_class().0.is_risky());
    (risky, p.latency_ms.unwrap_or(u32::MAX))
}

/// Proxies to try, best first, for a location choice. `custom` is the
/// profile's own proxy, used for [`Location::Custom`] (`None` = direct).
pub fn candidates(pool: &[PoolProxy], location: &Location, custom: Option<ProxyConfig>) -> Result<Vec<Candidate>, String> {
    match location {
        Location::Custom => {
            let label = custom.as_ref().map(|p| p.display_redacted()).unwrap_or_else(|| "direct (no proxy)".into());
            Ok(vec![Candidate { label, proxy: custom, expected_country: None }])
        }
        Location::Proxy(id) => {
            let p = pool.iter().find(|p| &p.id == id).ok_or("The selected proxy is no longer in the location pool.")?;
            Ok(vec![to_candidate(p).ok_or("The selected proxy is invalid.")?])
        }
        Location::Recommended => {
            let mut healthy: Vec<&PoolProxy> = pool.iter().filter(|p| p.is_healthy()).collect();
            healthy.sort_by_key(|p| rank(p));
            // Never-checked proxies are still worth a try after the known-good ones.
            let unchecked = pool.iter().filter(|p| p.enabled && p.last_checked.is_none());
            let list: Vec<Candidate> = healthy.into_iter().chain(unchecked).filter_map(to_candidate).collect();
            if list.is_empty() {
                return Err("No working proxy in the location pool. Add proxies on the Locations page and run “Check all”.".into());
            }
            Ok(list)
        }
        Location::Country(code) => {
            let mut matching: Vec<&PoolProxy> = pool
                .iter()
                .filter(|p| p.is_healthy() && p.last_geo.as_ref().is_some_and(|g| g.country_code.eq_ignore_ascii_case(code)))
                .collect();
            matching.sort_by_key(|p| rank(p));
            let list: Vec<Candidate> = matching.into_iter().filter_map(to_candidate).collect();
            if list.is_empty() {
                return Err(format!(
                    "No working proxy for location {code}. Re-check the pool on the Locations page or pick another location."
                ));
            }
            Ok(list)
        }
    }
}

fn to_candidate(p: &PoolProxy) -> Option<Candidate> {
    let proxy = p.proxy().ok()?;
    let place = p.last_geo.as_ref().map(|g| format!(" · {}", g.country_code)).unwrap_or_default();
    Some(Candidate {
        label: format!("{}{place}", p.display()),
        proxy: Some(proxy),
        expected_country: p.last_geo.as_ref().map(|g| g.country_code.clone()).filter(|c| !c.is_empty()),
    })
}

/// Short text for the profile list / header: "Recommended", "Türkiye", "Custom proxy".
pub fn describe(pool: &[PoolProxy], loc: &Location) -> String {
    match loc {
        Location::Custom => "Custom proxy".into(),
        Location::Recommended => "Recommended".into(),
        Location::Proxy(id) => pool.iter().find(|p| &p.id == id).map(PoolProxy::display).unwrap_or_else(|| "Removed proxy".into()),
        Location::Country(code) => countries(pool)
            .into_iter()
            .find(|c| c.code.eq_ignore_ascii_case(code))
            .map(|c| c.name)
            .unwrap_or_else(|| code.clone()),
    }
}

/// Result of checking one pool proxy.
#[derive(Debug, Clone)]
pub struct CheckResult {
    pub id: String,
    pub outcome: Result<(GeoInfo, u32), String>,
}

/// Measure tunnel latency and detect the exit region through `proxy`.
pub async fn check(id: String, proxy: ProxyConfig) -> CheckResult {
    let outcome = async {
        let mut best: Option<u32> = None;
        let mut last_err = String::new();
        for _ in 0..2 {
            let t = Instant::now();
            match tokio::time::timeout(PROBE_TIMEOUT, crate::proxy::open_tunnel(Some(&proxy), PROBE_HOST, PROBE_PORT)).await {
                Ok(Ok(_stream)) => best = min_opt(best, Some(t.elapsed().as_millis().min(u32::MAX as u128) as u32)),
                Ok(Err(e)) => last_err = e.to_string(),
                Err(_) => last_err = "timed out".into(),
            }
        }
        let latency = best.ok_or_else(|| format!("proxy unreachable: {last_err}"))?;
        let geo = geoip::lookup(&Route::Upstream(proxy)).await?;
        Ok((geo, latency))
    }
    .await;
    CheckResult { id, outcome }
}

/// Store a check result in the pool.
pub fn apply(pool: &mut [PoolProxy], r: CheckResult) {
    if let Some(p) = pool.iter_mut().find(|p| p.id == r.id) {
        p.last_checked = Some(now_unix());
        match r.outcome {
            Ok((geo, ms)) => {
                p.last_geo = Some(geo);
                p.latency_ms = Some(ms);
                p.last_error = None;
            }
            Err(e) => {
                p.last_error = Some(e);
                p.latency_ms = None;
            }
        }
    }
}

/// Parse a pasted block (one proxy per line; `#` comments and blanks ignored).
/// Returns the new entries and the per-line errors.
pub fn parse_bulk(text: &str, default_kind: crate::config::ProxyKind) -> (Vec<PoolProxy>, Vec<String>) {
    let mut ok = Vec::new();
    let mut errors = Vec::new();
    for (n, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        match PoolProxy::new(line, default_kind) {
            Ok(p) => ok.push(p),
            Err(e) => errors.push(format!("line {}: {e}", n + 1)),
        }
    }
    (ok, errors)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ProxyKind;

    fn geo(cc: &str, name: &str, hosting: Option<bool>) -> GeoInfo {
        GeoInfo { country_code: cc.into(), country: name.into(), timezone: "UTC".into(), hosting, ..Default::default() }
    }

    fn pooled(raw: &str, g: Option<GeoInfo>, ms: Option<u32>) -> PoolProxy {
        let mut p = PoolProxy::new(raw, ProxyKind::Http).unwrap();
        p.last_checked = g.as_ref().map(|_| 1);
        p.last_geo = g;
        p.latency_ms = ms;
        p
    }

    #[test]
    fn groups_healthy_proxies_by_country() {
        let mut dead = pooled("10.0.0.9:1", Some(geo("JP", "Japan", None)), Some(5));
        dead.last_error = Some("down".into());
        let pool = vec![
            pooled("10.0.0.1:1", Some(geo("TR", "Türkiye", Some(false))), Some(120)),
            pooled("10.0.0.2:1", Some(geo("TR", "Türkiye", Some(true))), Some(40)),
            pooled("10.0.0.3:1", Some(geo("DE", "Germany", Some(false))), None),
            pooled("10.0.0.4:1", None, None),
            dead,
        ];
        let c = countries(&pool);
        assert_eq!(c.iter().map(|c| c.code.as_str()).collect::<Vec<_>>(), ["DE", "TR"]);
        let tr = &c[1];
        assert_eq!((tr.count, tr.best_latency_ms, tr.has_clean), (2, Some(40), true));
    }

    #[test]
    fn country_choice_prefers_clean_then_fast() {
        let pool = vec![
            pooled("10.0.0.1:1", Some(geo("TR", "Türkiye", Some(true))), Some(20)),
            pooled("10.0.0.2:2", Some(geo("TR", "Türkiye", Some(false))), Some(300)),
            pooled("10.0.0.3:3", Some(geo("TR", "Türkiye", Some(false))), Some(90)),
            pooled("10.0.0.4:4", Some(geo("DE", "Germany", Some(false))), Some(10)),
        ];
        let c = candidates(&pool, &Location::Country("tr".into()), None).unwrap();
        let ports: Vec<u16> = c.iter().map(|c| c.proxy.as_ref().unwrap().port).collect();
        assert_eq!(ports, [3, 2, 1]);
        assert!(c.iter().all(|c| c.expected_country.as_deref() == Some("TR")));
        assert!(!c[0].label.contains("pass"));
    }

    #[test]
    fn recommended_uses_fastest_clean_and_falls_back_to_unchecked() {
        let pool = vec![
            pooled("10.0.0.1:1", Some(geo("US", "United States", Some(false))), Some(200)),
            pooled("10.0.0.2:2", Some(geo("DE", "Germany", Some(false))), Some(50)),
            pooled("10.0.0.3:3", None, None),
        ];
        let ports: Vec<u16> = candidates(&pool, &Location::Recommended, None).unwrap().iter().map(|c| c.proxy.as_ref().unwrap().port).collect();
        assert_eq!(ports, [2, 1, 3]);
        // A specific pool proxy can be pinned too.
        let pinned = candidates(&pool, &Location::Proxy(pool[0].id.clone()), None).unwrap();
        assert_eq!(pinned.len(), 1);
        assert_eq!(pinned[0].proxy.as_ref().unwrap().port, 1);
        assert!(candidates(&pool, &Location::Proxy("gone".into()), None).is_err());
    }

    #[test]
    fn empty_pool_and_unknown_country_are_errors() {
        assert!(candidates(&[], &Location::Recommended, None).is_err());
        assert!(candidates(&[], &Location::Country("AR".into()), None).is_err());
        // Custom with no proxy = one direct candidate.
        let c = candidates(&[], &Location::Custom, None).unwrap();
        assert!(c.len() == 1 && c[0].proxy.is_none());
    }

    #[test]
    fn bulk_paste_parses_both_user_formats() {
        let text = "# my proxies\nuser:pw@203.0.113.10:50100\n\nsocks5://u:p@203.0.113.10:50101\nbad::\n";
        let (ok, errs) = parse_bulk(text, ProxyKind::Http);
        assert_eq!(ok.len(), 2);
        assert_eq!(errs.len(), 1);
        assert_eq!(ok[0].proxy().unwrap().kind, ProxyKind::Http);
        assert_eq!(ok[1].proxy().unwrap().kind, ProxyKind::Socks5);
        assert_eq!(ok[1].proxy().unwrap().port, 50101);
    }

    #[test]
    fn apply_records_success_and_failure() {
        let mut pool = vec![pooled("10.0.0.1:1", None, None)];
        let id = pool[0].id.clone();
        apply(&mut pool, CheckResult { id: id.clone(), outcome: Ok((geo("TR", "Türkiye", Some(false)), 77)) });
        assert!(pool[0].is_healthy());
        assert_eq!(pool[0].latency_ms, Some(77));
        apply(&mut pool, CheckResult { id, outcome: Err("refused".into()) });
        assert!(!pool[0].is_healthy());
        assert_eq!(pool[0].last_error.as_deref(), Some("refused"));
    }

    #[tokio::test]
    async fn check_measures_latency_and_reports_unreachable() {
        // Unreachable proxy → error, no hang.
        let dead = ProxyConfig::parse("127.0.0.1:1", ProxyKind::Http).unwrap();
        let r = check("x".into(), dead).await;
        assert!(r.outcome.unwrap_err().contains("unreachable"));
    }
}
