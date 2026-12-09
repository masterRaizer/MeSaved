//! GeoIP detection of the proxy's exit node.
//!
//! All lookups are made with `reqwest` routed strictly through the proxy:
//! either directly via the upstream (`socks5h://` so DNS is remote, or
//! `http(s)://` with Basic auth) or via the local relay — the exact path the
//! browser will use. Providers are tried in order: `ipwho.is`, then
//! `ip-api.com`, then `ipapi.co`.

use std::net::SocketAddr;
use std::time::Duration;

use serde_json::Value;

use crate::config::{now_unix, GeoInfo, ProxyConfig};
use crate::locale::locale_for_country;

/// How GeoIP requests reach the internet.
#[derive(Debug, Clone)]
pub enum Route {
    /// Straight through the configured upstream proxy.
    Upstream(ProxyConfig),
    /// Through the local relay (which forwards to the upstream).
    Relay(SocketAddr),
    /// No proxy configured: system network settings.
    Direct,
}

impl Route {
    pub fn describe(&self) -> String {
        match self {
            Route::Upstream(p) => format!("upstream {}", p.display_redacted()),
            Route::Relay(a) => format!("relay http://{a}"),
            Route::Direct => "direct connection".into(),
        }
    }
}

/// Browser-like UA so GeoIP providers answer the same way they would to Chromium.
const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

struct Provider {
    name: &'static str,
    url: &'static str,
    parse: fn(&Value) -> Result<GeoInfo, String>,
}

const PROVIDERS: [Provider; 3] = [
    Provider { name: "ipwho.is", url: "https://ipwho.is/", parse: parse_ipwhois },
    Provider {
        name: "ip-api.com",
        url: "http://ip-api.com/json/?fields=status,message,country,countryCode,regionName,city,lat,lon,timezone,query",
        parse: parse_ipapi_com,
    },
    Provider { name: "ipapi.co", url: "https://ipapi.co/json/", parse: parse_ipapi_co },
];

pub fn build_client(route: &Route) -> Result<reqwest::Client, String> {
    crate::install_crypto_provider();
    let mut b = reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .timeout(Duration::from_secs(15))
        .connect_timeout(Duration::from_secs(10))
        .pool_max_idle_per_host(0);
    b = match route {
        Route::Upstream(p) => {
            let mut proxy = reqwest::Proxy::all(p.to_remote_dns_url()).map_err(|e| format!("invalid proxy: {e}"))?;
            if let Some(u) = &p.username {
                proxy = proxy.basic_auth(u, p.password.as_deref().unwrap_or(""));
            }
            b.proxy(proxy)
        }
        Route::Relay(addr) => b.proxy(reqwest::Proxy::all(format!("http://{addr}")).map_err(|e| e.to_string())?),
        Route::Direct => b,
    };
    b.build().map_err(|e| format!("cannot build HTTP client: {e}"))
}

/// Detect the exit IP's location, trying each provider in turn.
pub async fn lookup(route: &Route) -> Result<GeoInfo, String> {
    let client = build_client(route)?;
    let mut errors = Vec::new();
    for p in &PROVIDERS {
        match fetch(&client, p).await {
            Ok(mut info) => {
                info.provider = p.name.to_string();
                info.checked_at = now_unix();
                log::info!("GeoIP via {} ({}): {}", p.name, route.describe(), info.summary());
                return Ok(info);
            }
            Err(e) => {
                log::warn!("GeoIP provider {} failed via {}: {e}", p.name, route.describe());
                errors.push(format!("{}: {e}", p.name));
            }
        }
    }
    Err(format!("all GeoIP providers failed — {}", errors.join("; ")))
}

async fn fetch(client: &reqwest::Client, p: &Provider) -> Result<GeoInfo, String> {
    let resp = client.get(p.url).header("Accept", "application/json").send().await.map_err(describe_reqwest)?;
    let status = resp.status();
    let v: Value = resp.json().await.map_err(|e| format!("HTTP {status}: invalid JSON ({e})"))?;
    if !status.is_success() {
        return Err(format!("HTTP {status}"));
    }
    let info = (p.parse)(&v)?;
    validate(info)
}

fn describe_reqwest(e: reqwest::Error) -> String {
    use std::error::Error as _;
    let mut s = e.to_string();
    let mut src = e.source();
    while let Some(inner) = src {
        s.push_str(": ");
        s.push_str(&inner.to_string());
        src = inner.source();
    }
    s
}

fn validate(mut info: GeoInfo) -> Result<GeoInfo, String> {
    if info.timezone.is_empty() || !info.timezone.contains('/') && info.timezone != "UTC" {
        return Err(format!("provider returned no usable timezone ({:?})", info.timezone));
    }
    if !(-90.0..=90.0).contains(&info.latitude) || !(-180.0..=180.0).contains(&info.longitude) {
        return Err("provider returned invalid coordinates".into());
    }
    info.country_code = info.country_code.to_ascii_uppercase();
    if info.locale.is_empty() {
        info.locale = locale_for_country(&info.country_code);
    }
    Ok(info)
}

fn s(v: &Value, k: &str) -> String {
    v.get(k).and_then(Value::as_str).unwrap_or("").to_string()
}
fn f(v: &Value, k: &str) -> f64 {
    v.get(k).and_then(|x| x.as_f64().or_else(|| x.as_str().and_then(|t| t.parse().ok()))).unwrap_or(f64::NAN)
}

pub fn parse_ipwhois(v: &Value) -> Result<GeoInfo, String> {
    if v.get("success").and_then(Value::as_bool) == Some(false) {
        return Err(format!("ipwho.is error: {}", s(v, "message")));
    }
    let tz = v.get("timezone").map(|t| if t.is_string() { t.as_str().unwrap_or("").to_string() } else { s(t, "id") }).unwrap_or_default();
    Ok(GeoInfo {
        ip: s(v, "ip"),
        country: s(v, "country"),
        country_code: s(v, "country_code"),
        region: s(v, "region"),
        city: s(v, "city"),
        latitude: f(v, "latitude"),
        longitude: f(v, "longitude"),
        timezone: tz,
        ..Default::default()
    })
}

pub fn parse_ipapi_com(v: &Value) -> Result<GeoInfo, String> {
    if s(v, "status") != "success" {
        return Err(format!("ip-api.com error: {}", s(v, "message")));
    }
    Ok(GeoInfo {
        ip: s(v, "query"),
        country: s(v, "country"),
        country_code: s(v, "countryCode"),
        region: s(v, "regionName"),
        city: s(v, "city"),
        latitude: f(v, "lat"),
        longitude: f(v, "lon"),
        timezone: s(v, "timezone"),
        ..Default::default()
    })
}

pub fn parse_ipapi_co(v: &Value) -> Result<GeoInfo, String> {
    if v.get("error").and_then(Value::as_bool) == Some(true) {
        return Err(format!("ipapi.co error: {}", s(v, "reason")));
    }
    // `languages` is e.g. "tr-TR,ku,diq,az,av" – the first entry is the primary locale.
    let locale = s(v, "languages")
        .split(',')
        .next()
        .and_then(crate::locale::normalize_locale)
        .filter(|l| l.contains('-'))
        .unwrap_or_default();
    Ok(GeoInfo {
        ip: s(v, "ip"),
        country: s(v, "country_name"),
        country_code: s(v, "country_code"),
        region: s(v, "region"),
        city: s(v, "city"),
        latitude: f(v, "latitude"),
        longitude: f(v, "longitude"),
        timezone: s(v, "timezone"),
        locale,
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_ipwhois() {
        let v = json!({"ip":"85.1.2.3","success":true,"country":"Türkiye","country_code":"TR","region":"Istanbul","city":"Istanbul",
            "latitude":41.0082,"longitude":28.9784,"timezone":{"id":"Europe/Istanbul","utc":"+03:00"}});
        let g = validate(parse_ipwhois(&v).unwrap()).unwrap();
        assert_eq!(g.timezone, "Europe/Istanbul");
        assert_eq!(g.locale, "tr-TR");
        assert!((g.latitude - 41.0082).abs() < 1e-9);
    }

    #[test]
    fn parses_ipapi_com() {
        let v = json!({"status":"success","country":"Germany","countryCode":"DE","regionName":"Hesse","city":"Frankfurt am Main",
            "lat":50.1109,"lon":8.68213,"timezone":"Europe/Berlin","query":"1.2.3.4"});
        let g = validate(parse_ipapi_com(&v).unwrap()).unwrap();
        assert_eq!(g.locale, "de-DE");
        assert_eq!(g.ip, "1.2.3.4");
        assert!(parse_ipapi_com(&json!({"status":"fail","message":"reserved range"})).is_err());
    }

    #[test]
    fn parses_ipapi_co() {
        let v = json!({"ip":"5.6.7.8","city":"São Paulo","region":"São Paulo","country_code":"BR","country_name":"Brazil",
            "latitude":-23.5475,"longitude":-46.6361,"timezone":"America/Sao_Paulo","languages":"pt-BR,es,en,fr"});
        let g = validate(parse_ipapi_co(&v).unwrap()).unwrap();
        assert_eq!(g.locale, "pt-BR");
        assert_eq!(g.timezone, "America/Sao_Paulo");
    }

    #[test]
    fn rejects_unusable_results() {
        assert!(parse_ipwhois(&json!({"success":false,"message":"Reserved range"})).is_err());
        let g = GeoInfo { timezone: String::new(), ..Default::default() };
        assert!(validate(g).is_err());
        let g = GeoInfo { timezone: "Europe/Paris".into(), latitude: f64::NAN, ..Default::default() };
        assert!(validate(g).is_err());
    }

    /// Live check through a real proxy (network required):
    /// `MESAVED_TEST_PROXY=socks5://user:pass@host:port cargo test -- --ignored live_lookup`
    #[tokio::test]
    #[ignore]
    async fn live_lookup_through_upstream_and_relay() {
        let Ok(raw) = std::env::var("MESAVED_TEST_PROXY") else {
            eprintln!("MESAVED_TEST_PROXY not set; skipping");
            return;
        };
        let p = ProxyConfig::parse(&raw, crate::config::ProxyKind::Http).unwrap();
        let direct = lookup(&Route::Upstream(p.clone())).await.unwrap();
        let relay = crate::proxy::Bridge::start(Some(p)).await.unwrap();
        let via_relay = lookup(&Route::Relay(relay.addr())).await.unwrap();
        println!("upstream: {}\nrelay:    {}", direct.summary(), via_relay.summary());
        assert_eq!(direct.country_code, via_relay.country_code);
        assert!(!via_relay.timezone.is_empty() && !via_relay.locale.is_empty());
    }

    #[tokio::test]
    async fn reqwest_uses_socks5h_with_auth_and_remote_dns() {
        use crate::proxy::fixtures;
        let origin = fixtures::origin_server("{\"status\":\"success\"}").await.unwrap();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let socks = fixtures::socks5_server("geo", "p:w@d", seen.clone()).await.unwrap();
        let p = ProxyConfig::parse(&format!("127.0.0.1:{}:geo:p:w@d", socks.port()), crate::config::ProxyKind::Socks5).unwrap();
        let client = build_client(&Route::Upstream(p)).unwrap();
        let url = format!("http://storefront.example.test:{}/", origin.port());
        let body = client.get(&url).send().await.unwrap().text().await.unwrap();
        assert_eq!(body, "{\"status\":\"success\"}");
        // The hostname reached the proxy unresolved (no local DNS lookup).
        assert_eq!(seen.lock().unwrap().as_slice(), ["storefront.example.test"]);
    }

    #[test]
    fn upstream_client_builds_for_all_kinds() {
        for s in ["socks5://u:p@127.0.0.1:1080", "http://u:p@127.0.0.1:8080", "https://127.0.0.1:8443", "127.0.0.1:3128"] {
            let p = ProxyConfig::parse(s, crate::config::ProxyKind::Http).unwrap();
            build_client(&Route::Upstream(p)).unwrap();
        }
    }
}
