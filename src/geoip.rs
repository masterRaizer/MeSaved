//! GeoIP detection of the proxy's exit node.
//!
//! All lookups are made with `reqwest` routed strictly through the proxy:
//! either directly via the upstream (`socks5h://` so DNS is remote, or
//! `http(s)://` with Basic auth) or via the local relay — the exact path the
//! browser will use. Providers are tried in order: `ipwho.is`, then
//! `ip-api.com`, then `ipapi.co`.
//!
//! Besides the location, the exit node's network is captured (ISP, org, ASN
//! and hosting / proxy / mobile flags) so testers can see how storefronts are
//! likely to classify the IP. When the answering provider has no such flags,
//! `ip-api.com` is asked for them in a second request (same route).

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

const IP_API_URL: &str =
    "http://ip-api.com/json/?fields=status,message,query,country,countryCode,regionName,city,lat,lon,timezone,isp,org,as,asname,mobile,proxy,hosting";

struct Provider {
    name: &'static str,
    url: &'static str,
    parse: fn(&Value) -> Result<GeoInfo, String>,
}

const PROVIDERS: [Provider; 3] = [
    Provider { name: "ipwho.is", url: "https://ipwho.is/", parse: parse_ipwhois },
    Provider {
        name: "ip-api.com",
        url: IP_API_URL,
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
                if p.name != "ip-api.com" && !has_flags(&info) {
                    enrich(&client, &mut info).await;
                }
                log::info!("GeoIP via {} ({}): {} · {}", info.provider, route.describe(), info.summary(), info.network_summary());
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

fn has_flags(g: &GeoInfo) -> bool {
    g.hosting.is_some() || g.proxy.is_some() || g.mobile.is_some()
}

/// Fill missing network metadata from ip-api.com (best effort; never fails
/// the lookup). Ignored when the exit IP changed between the two requests,
/// as happens with rotating proxies.
async fn enrich(client: &reqwest::Client, info: &mut GeoInfo) {
    let extra = async {
        let resp = client.get(IP_API_URL).header("Accept", "application/json").send().await.map_err(describe_reqwest)?;
        let v: Value = resp.json().await.map_err(|e| e.to_string())?;
        parse_ipapi_com(&v)
    }
    .await;
    match extra {
        Ok(x) if x.ip == info.ip => {
            merge_network(info, &x);
            info.provider = format!("{} + ip-api.com", info.provider);
        }
        Ok(x) => log::info!("network flags skipped: exit IP changed between lookups ({} → {})", info.ip, x.ip),
        Err(e) => log::info!("network flags unavailable from ip-api.com: {e}"),
    }
}

/// Copy network fields from `src` where `dst` has none.
pub fn merge_network(dst: &mut GeoInfo, src: &GeoInfo) {
    for (d, s) in [(&mut dst.isp, &src.isp), (&mut dst.org, &src.org), (&mut dst.asn, &src.asn), (&mut dst.as_name, &src.as_name)] {
        if d.is_empty() && !s.is_empty() {
            d.clone_from(s);
        }
    }
    dst.hosting = dst.hosting.or(src.hosting);
    dst.proxy = dst.proxy.or(src.proxy);
    dst.mobile = dst.mobile.or(src.mobile);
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
    v.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string()
}
fn b(v: &Value, k: &str) -> Option<bool> {
    v.get(k).and_then(Value::as_bool)
}

/// `15169`, `"15169"`, `"AS15169"` or `"AS15169 Google LLC"` → (`AS15169`, name).
pub fn normalize_asn(v: Option<&Value>) -> (String, String) {
    let raw = match v {
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::String(t)) => t.trim().to_string(),
        _ => return (String::new(), String::new()),
    };
    let (num, name) = match raw.split_once(char::is_whitespace) {
        Some((a, rest)) => (a.to_string(), rest.trim().to_string()),
        None => (raw, String::new()),
    };
    let digits = num.trim_start_matches(|c| c == 'A' || c == 'S' || c == 'a' || c == 's');
    if digits.is_empty() || !digits.bytes().all(|c| c.is_ascii_digit()) || digits == "0" {
        return (String::new(), name);
    }
    (format!("AS{digits}"), name)
}
fn f(v: &Value, k: &str) -> f64 {
    v.get(k).and_then(|x| x.as_f64().or_else(|| x.as_str().and_then(|t| t.parse().ok()))).unwrap_or(f64::NAN)
}

pub fn parse_ipwhois(v: &Value) -> Result<GeoInfo, String> {
    if v.get("success").and_then(Value::as_bool) == Some(false) {
        return Err(format!("ipwho.is error: {}", s(v, "message")));
    }
    let tz = v.get("timezone").map(|t| if t.is_string() { t.as_str().unwrap_or("").to_string() } else { s(t, "id") }).unwrap_or_default();
    let conn = v.get("connection").filter(|c| c.is_object());
    let sec = v.get("security").filter(|c| c.is_object());
    let (asn, _) = normalize_asn(conn.and_then(|c| c.get("asn")));
    Ok(GeoInfo {
        ip: s(v, "ip"),
        country: s(v, "country"),
        country_code: s(v, "country_code"),
        region: s(v, "region"),
        city: s(v, "city"),
        latitude: f(v, "latitude"),
        longitude: f(v, "longitude"),
        timezone: tz,
        isp: conn.map(|c| s(c, "isp")).unwrap_or_default(),
        org: conn.map(|c| s(c, "org")).unwrap_or_default(),
        asn,
        // `security` is only present on paid ipwho.is plans.
        hosting: sec.and_then(|x| b(x, "hosting")),
        proxy: sec.map(|x| ["proxy", "vpn", "tor", "anonymous"].iter().filter_map(|k| b(x, k)).collect::<Vec<_>>()).and_then(|f| {
            (!f.is_empty()).then(|| f.into_iter().any(|x| x))
        }),
        mobile: None,
        ..Default::default()
    })
}

pub fn parse_ipapi_com(v: &Value) -> Result<GeoInfo, String> {
    if s(v, "status") != "success" {
        return Err(format!("ip-api.com error: {}", s(v, "message")));
    }
    let (asn, as_name) = normalize_asn(v.get("as"));
    Ok(GeoInfo {
        ip: s(v, "query"),
        country: s(v, "country"),
        country_code: s(v, "countryCode"),
        region: s(v, "regionName"),
        city: s(v, "city"),
        latitude: f(v, "lat"),
        longitude: f(v, "lon"),
        timezone: s(v, "timezone"),
        isp: s(v, "isp"),
        org: s(v, "org"),
        as_name: if s(v, "asname").is_empty() { as_name } else { s(v, "asname") },
        asn,
        hosting: b(v, "hosting"),
        proxy: b(v, "proxy"),
        mobile: b(v, "mobile"),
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
        // ipapi.co puts the AS owner in `org` (e.g. "GOOGLE").
        as_name: s(v, "org"),
        asn: normalize_asn(v.get("asn")).0,
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ExitClass;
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
    fn ip_api_network_fields_and_flags() {
        let v = json!({"status":"success","query":"46.4.1.9","country":"Germany","countryCode":"DE","regionName":"Saxony","city":"Falkenstein",
            "lat":50.47,"lon":12.37,"timezone":"Europe/Berlin","isp":"Hetzner Online GmbH","org":"Hetzner","as":"AS24940 Hetzner Online GmbH",
            "asname":"HETZNER-AS","mobile":false,"proxy":false,"hosting":true});
        let g = validate(parse_ipapi_com(&v).unwrap()).unwrap();
        assert_eq!((g.isp.as_str(), g.org.as_str(), g.asn.as_str(), g.as_name.as_str()), ("Hetzner Online GmbH", "Hetzner", "AS24940", "HETZNER-AS"));
        assert_eq!((g.hosting, g.proxy, g.mobile), (Some(true), Some(false), Some(false)));
        assert_eq!(g.exit_class(), (ExitClass::Datacenter, false));
        assert!(g.network_summary().contains("AS24940") && g.network_summary().contains("Datacenter"));
    }

    #[test]
    fn ipwhois_connection_and_security_blocks() {
        let v = json!({"ip":"85.1.2.3","success":true,"country":"Türkiye","country_code":"TR","city":"Istanbul","latitude":41.0,"longitude":28.9,
            "timezone":{"id":"Europe/Istanbul"},"connection":{"asn":9121,"org":"Turk Telekomunikasyon A.S","isp":"Turk Telekom","domain":"turktelekom.com.tr"}});
        let g = validate(parse_ipwhois(&v).unwrap()).unwrap();
        assert_eq!((g.isp.as_str(), g.asn.as_str()), ("Turk Telekom", "AS9121"));
        // Free ipwho.is answers carry no flags: unknown until enriched.
        assert_eq!((g.hosting, g.proxy, g.mobile), (None, None, None));
        assert_eq!(g.exit_class(), (ExitClass::Unknown, false));
        // Paid plans add a `security` block.
        let mut paid = v.clone();
        paid["security"] = json!({"anonymous":false,"proxy":false,"vpn":true,"tor":false,"hosting":false});
        let g = validate(parse_ipwhois(&paid).unwrap()).unwrap();
        assert_eq!((g.hosting, g.proxy), (Some(false), Some(true)));
        assert_eq!(g.exit_class().0, ExitClass::FlaggedProxy);
    }

    #[test]
    fn classification_covers_all_badges() {
        let base = GeoInfo { isp: "Turk Telekom".into(), ..Default::default() };
        let with = |hosting, proxy, mobile| GeoInfo { hosting, proxy, mobile, ..base.clone() };
        assert_eq!(with(Some(false), Some(false), Some(false)).exit_class(), (ExitClass::Residential, false));
        assert_eq!(with(Some(false), Some(false), Some(true)).exit_class(), (ExitClass::Mobile, false));
        assert_eq!(with(Some(true), Some(false), Some(false)).exit_class(), (ExitClass::Datacenter, false));
        // A proxy flag outranks everything else.
        assert_eq!(with(Some(true), Some(true), Some(true)).exit_class(), (ExitClass::FlaggedProxy, false));
        assert_eq!(base.exit_class(), (ExitClass::Unknown, false));
        // No flags, but a well-known hosting network: heuristic.
        let dc = GeoInfo { isp: "DigitalOcean, LLC".into(), ..Default::default() };
        assert_eq!(dc.exit_class(), (ExitClass::Datacenter, true));
        assert!(dc.network_summary().contains("by ISP name"));
        assert!(ExitClass::Datacenter.is_risky() && ExitClass::FlaggedProxy.is_risky());
        assert!(!ExitClass::Residential.is_risky() && !ExitClass::Mobile.is_risky());
    }

    #[test]
    fn asn_normalisation_and_merge() {
        assert_eq!(normalize_asn(Some(&json!(15169))), ("AS15169".into(), String::new()));
        assert_eq!(normalize_asn(Some(&json!("AS15169 Google LLC"))), ("AS15169".into(), "Google LLC".into()));
        assert_eq!(normalize_asn(Some(&json!("as9121"))).0, "AS9121");
        assert_eq!(normalize_asn(Some(&json!(""))).0, "");
        assert_eq!(normalize_asn(None).0, "");
        let mut a = GeoInfo { ip: "1.1.1.1".into(), isp: "Keep Me".into(), ..Default::default() };
        let b = GeoInfo { isp: "Other".into(), org: "Org".into(), asn: "AS1".into(), hosting: Some(false), mobile: Some(true), ..Default::default() };
        merge_network(&mut a, &b);
        assert_eq!((a.isp.as_str(), a.org.as_str(), a.asn.as_str()), ("Keep Me", "Org", "AS1"));
        assert_eq!((a.hosting, a.proxy, a.mobile), (Some(false), None, Some(true)));
        // Old config files (no network fields) still load.
        let old: GeoInfo = serde_json::from_value(json!({"ip":"1.2.3.4","country":"X","country_code":"XX","region":"","city":"","latitude":0.0,
            "longitude":0.0,"timezone":"UTC","locale":"en-US","provider":"p","checked_at":1})).unwrap();
        assert!(old.isp.is_empty() && old.hosting.is_none());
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
