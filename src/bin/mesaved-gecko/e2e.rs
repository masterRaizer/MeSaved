//! End-to-end checks against a real Firefox ESR (ignored by default).
//!
//! ```text
//! MESAVED_TEST_FIREFOX=/path/to/firefox-esr-folder \
//!   cargo test --bin mesaved-gecko -- --ignored e2e_ --nocapture --test-threads=1
//! ```
//!
//! The browser is started exactly like the supervisor starts it (same
//! profile files, extension package, arguments and environment; `-headless`
//! is the only addition) and loads a local test site through the relay and
//! two in-process authenticated upstream proxies. The pages report what a
//! site can observe; the control API is driven like the toolbar panel does.
//!
//! `TZ` is deliberately set to a *different* zone than the region, the way
//! Firefox on Windows behaves (it ignores IANA `TZ` values): every timezone
//! the pages and workers report therefore comes from the shim.

use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use crate::browser::{self, LaunchSpec};
use crate::control::{self, ControlServer};
use crate::core::testing::{lookup, wait_until};
use crate::core::{Core, Status};
use crate::ext::{self, Session};
use crate::gecko::Runtime;
use crate::profile::{self, LaunchSettings};
use mesaved::config::{Location, ProxyKind};
use mesaved::proxy::fixtures;

/// Stand-in for the machine's own zone (see the module comment).
const HOST_TZ: &str = "America/New_York";

const PAGE: &str = r#"<!doctype html><meta charset="utf-8"><title>MeSaved e2e</title><body>e2e<script>
const PAGE_ID = location.hostname === "localhost" ? "local" : "proxied";
const probe = () => ({
  tz: Intl.DateTimeFormat().resolvedOptions().timeZone,
  offset: new Date(2026, 0, 15, 12).getTimezoneOffset(),
  text: new Date(1768478400000).toString(),
  lang: navigator.language,
  langs: Array.from(navigator.languages || []),
});
const ask = (target, post) => new Promise((resolve) => {
  const t = setTimeout(() => resolve({ error: "timeout" }), 4000);
  target.onmessage = (e) => { clearTimeout(t); resolve(e.data); };
  target.onerror = (e) => { clearTimeout(t); resolve({ error: String(e.message || e) }); };
  post();
});
const classic = () => { const w = new Worker("worker.js"); return ask(w, () => w.postMessage(1)).finally(() => w.terminate()); };
const moduleW = () => { const w = new Worker("worker.mjs", { type: "module" }); return ask(w, () => w.postMessage(1)).finally(() => w.terminate()); };
const shared = (n) => { const w = new SharedWorker("shared.js?n=" + n); w.port.start(); return ask(w.port, () => w.port.postMessage(1)); };
const rtc = async () => {
  try {
    const pc = new RTCPeerConnection({ iceServers: [] });
    const found = [];
    pc.onicecandidate = (e) => { if (e.candidate && e.candidate.candidate) found.push(e.candidate.candidate); };
    pc.createDataChannel("x");
    await pc.setLocalDescription(await pc.createOffer());
    await new Promise((r) => { const t = setTimeout(r, 2500); pc.onicegatheringstatechange = () => { if (pc.iceGatheringState === "complete") { clearTimeout(t); r(); } }; });
    const sdp = pc.localDescription ? pc.localDescription.sdp : "";
    pc.close();
    return { candidates: found, sdpCandidates: sdp.split("\n").filter((l) => l.startsWith("a=candidate")).map((l) => l.trim()) };
  } catch (e) { return { error: String(e) }; }
};
const geo = () => new Promise((resolve) => {
  if (!navigator.geolocation) return resolve({ error: "unavailable" });
  const t = setTimeout(() => resolve({ error: "timeout" }), 4000);
  navigator.geolocation.getCurrentPosition(
    (p) => { clearTimeout(t); resolve({ lat: p.coords.latitude, lon: p.coords.longitude }); },
    (e) => { clearTimeout(t); resolve({ error: "code " + e.code + " " + e.message }); },
    { timeout: 3500, maximumAge: 0 });
});
let n = 0;
async function snap() {
  n += 1;
  const r = Object.assign({ page: PAGE_ID, n, webdriver: navigator.webdriver, ua: navigator.userAgent, secure: isSecureContext }, probe());
  try { r.acceptLanguage = (await (await fetch("/headers", { cache: "no-store" })).json()).acceptLanguage; } catch (e) { r.acceptLanguage = "error: " + e; }
  r.worker = await classic();
  r.moduleWorker = await moduleW();
  r.shared = await shared(n);
  if (n === 1 || n % 4 === 0) r.rtc = await rtc();
  if (PAGE_ID === "local") r.geo = await geo();
  try { await fetch("/result", { method: "POST", body: JSON.stringify(r) }); } catch (_) {}
}
(async () => { for (;;) { try { await snap(); } catch (e) { try { await fetch("/result", { method: "POST", body: JSON.stringify({ page: PAGE_ID, fatal: String(e) }) }); } catch (_) {} } await new Promise((r) => setTimeout(r, 400)); } })();
</script>"#;

const WORKER_BODY: &str = "({ tz: Intl.DateTimeFormat().resolvedOptions().timeZone, offset: new Date(2026, 0, 15, 12).getTimezoneOffset(), lang: navigator.language, href: String(self.location.href) })";

type Results = Arc<Mutex<Vec<Value>>>;

/// Local test site; `/result` collects what the pages report.
async fn site(results: Results) -> SocketAddr {
    let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = l.accept().await {
            let results = results.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let (head_end, len) = loop {
                    if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..p]).to_string();
                        let len = head.lines().find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0))).unwrap_or(0);
                        break (p, len);
                    }
                    match s.read(&mut chunk).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    }
                };
                while buf.len() < head_end + 4 + len {
                    match s.read(&mut chunk).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    }
                }
                let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
                let body = &buf[head_end + 4..];
                let target = head.split(' ').nth(1).unwrap_or("/").to_string();
                // Absolute-form requests arrive when an HTTP proxy forwards verbatim.
                let path = target.find("://").and_then(|i| target[i + 3..].find('/').map(|j| target[i + 3 + j..].to_string())).unwrap_or(target);
                let path = path.split('?').next().unwrap_or("/").to_string();
                let header = |name: &str| head.lines().find_map(|l| l.split_once(':').filter(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.trim().to_string())).unwrap_or_default();
                let (ctype, out): (&str, String) = match path.as_str() {
                    "/" | "/index.html" => ("text/html; charset=utf-8", PAGE.to_string()),
                    "/worker.js" => ("text/javascript", format!("onmessage = () => postMessage({WORKER_BODY});")),
                    "/worker.mjs" => ("text/javascript", format!("const answer = () => {WORKER_BODY};\nonmessage = () => postMessage(answer());\nexport {{}};")),
                    "/shared.js" => ("text/javascript", format!("onconnect = (e) => {{ const p = e.ports[0]; p.onmessage = () => p.postMessage({WORKER_BODY}); p.start(); }};")),
                    "/headers" => ("application/json", json!({ "acceptLanguage": header("accept-language"), "host": header("host") }).to_string()),
                    "/result" => {
                        if let Ok(v) = serde_json::from_slice::<Value>(body) {
                            results.lock().unwrap().push(v);
                        }
                        ("application/json", "{}".to_string())
                    }
                    _ => ("text/plain", "not found".to_string()),
                };
                let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{out}", out.len());
                let _ = s.write_all(resp.as_bytes()).await;
                let _ = s.shutdown().await;
            });
        }
    });
    addr
}

/// Wait for a fresh report from `page` that satisfies `pred`.
async fn expect(results: &Results, page: &str, what: &str, pred: impl Fn(&Value) -> bool) -> Value {
    let start = results.lock().unwrap().len();
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let (hit, last) = {
            let all = results.lock().unwrap();
            let mine: Vec<&Value> = all.iter().skip(start.min(all.len())).filter(|v| v["page"] == page).collect();
            (mine.iter().find(|v| pred(v)).map(|v| (*v).clone()), mine.last().map(|v| (*v).clone()))
        };
        if let Some(v) = hit {
            return v;
        }
        if Instant::now() > deadline {
            panic!("timed out waiting for {what} on the {page} page; last report: {}", serde_json::to_string_pretty(&last.unwrap_or(Value::Null)).unwrap());
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

struct Launched {
    child: Option<std::process::Child>,
    pid: u32,
    control: ControlServer,
    token: String,
}

impl Drop for Launched {
    /// A failed assertion must not leave a browser running.
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            mesaved::process::terminate_tree(self.pid);
            let _ = child.wait();
        }
    }
}

/// Prepare the profile and start Firefox the way the supervisor does.
async fn launch(core: &Arc<Core>, runtime: &Runtime, dir: &Path, urls: Vec<String>) -> Launched {
    let token = ext::random_token();
    let control = ControlServer::start(core.clone(), token.clone()).await.unwrap();
    let env = core.env();
    core.set_launch_env(env.clone());
    core.reset_extension_seen();
    let session = Session { port: control.port(), token: token.clone(), event: format!("mesaved:{}", &ext::random_token()[..32]), env: env.clone() };
    let xpi = ext::build_xpi(&session).unwrap();
    let active = core.active_profile();
    let settings = LaunchSettings { relay_port: core.bridge.port(), env, webrtc_disabled: active.webrtc_disabled };
    profile::write_profile(dir, &settings, &xpi).unwrap();
    profile::install_policies(&runtime.dir).unwrap();
    let spec = LaunchSpec { exe: runtime.exe.clone(), profile_dir: dir.to_path_buf(), timezone: HOST_TZ.into(), urls, headless: true };
    let args = browser::build_args(&spec);
    assert!(args.iter().all(|a| !a.to_lowercase().contains("marionette") && !a.contains("remote-debugging")), "{args:?}");
    let child = browser::spawn(&spec).unwrap();
    Launched { pid: child.id(), child: Some(child), control, token }
}

async fn close(mut l: Launched, dir: &Path) {
    let pid = l.pid;
    let mut child = l.child.take().expect("still running");
    tokio::task::spawn_blocking(move || {
        mesaved::process::terminate_tree(pid);
        let _ = child.wait();
    })
    .await
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while browser::profile_in_use(dir) && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    l.control.stop();
}

fn runtime() -> Option<Runtime> {
    let dir = std::env::var_os("MESAVED_TEST_FIREFOX")?;
    Some(Runtime::at(Path::new(&dir)).expect("MESAVED_TEST_FIREFOX must contain a firefox executable"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs a Firefox ESR runtime (MESAVED_TEST_FIREFOX)"]
async fn e2e_gecko_isolation_extension_routing_leaks_and_live_switch() {
    let Some(runtime) = runtime() else { return };
    println!("runtime: {} at {}", runtime.describe(), runtime.dir.display());
    let home: PathBuf = std::env::temp_dir().join(format!("mesaved-gecko-e2e-{}", mesaved::config::new_id()));
    let fake_home = home.join("os-home");
    std::fs::create_dir_all(&fake_home).unwrap();
    // The browser must not need (or touch) a per-user Mozilla folder.
    std::env::set_var("HOME", &fake_home);
    let dir = home.join("profiles-gecko").join("e2e");

    let results: Results = Arc::new(Mutex::new(Vec::new()));
    let web = site(results.clone()).await;
    let seen_a = Arc::new(Mutex::new(Vec::new()));
    let seen_b = Arc::new(Mutex::new(Vec::new()));
    let a = fixtures::socks5_server("tr", "pa", seen_a.clone()).await.unwrap();
    let b = fixtures::http_proxy_server("de", "pb", seen_b.clone()).await.unwrap();

    let core = Core::start(home.join("data").join("gecko-config.json"), lookup()).await.unwrap();
    core.set_runtime_label(&runtime.describe());
    let (added, _, errors) = core.add_proxies(&format!("socks5://tr:pa@{a}\nhttp://de:pb@{b}"), ProxyKind::Http);
    assert_eq!((added, errors.len()), (2, 0));
    wait_until(&core, "checks", |c| c.state_json()["proxies"].as_array().unwrap().iter().all(|p| p["checking"] == false)).await;
    core.connect(Location::Country("TR".into()));
    wait_until(&core, "TR", |c| c.status() == Status::Connected).await;

    // The fake domain exists only behind the upstream proxies: if the page
    // loads, its name was resolved remotely, never on this machine.
    let proxied = format!("http://shop.mesaved.test:{}/index.html", web.port());
    let local = format!("http://localhost:{}/index.html", web.port());
    let l = launch(&core, &runtime, &dir, vec![proxied.clone(), local.clone()]).await;
    let port = l.control.port();
    let token = l.token.clone();
    let t = Some(token.as_str());

    // ---- 1. launch region (TR) --------------------------------------------
    println!("== phase 1: launch region (TR)");
    let tr_lang = "tr-TR,tr;q=0.9,en-US;q=0.8,en;q=0.7";
    let r = expect(&results, "proxied", "the first report with WebRTC data", |v| v["rtc"].is_object()).await;
    println!("launch report (proxied page): {}", serde_json::to_string_pretty(&r).unwrap());
    assert_eq!(r["tz"], "Europe/Istanbul");
    assert_eq!(r["offset"], -180);
    assert!(r["text"].as_str().unwrap().contains("GMT+0300"), "{}", r["text"]);
    assert_eq!(r["lang"], "tr-TR");
    assert_eq!(r["langs"], json!(["tr-TR", "tr", "en-US", "en"]));
    assert_eq!(r["acceptLanguage"], tr_lang);
    assert_eq!(r["webdriver"], false);
    let ua = r["ua"].as_str().unwrap();
    assert!(ua.contains("Firefox/") && ua.contains("Gecko/") && !ua.to_lowercase().contains("headless"), "{ua}");
    for kind in ["worker", "moduleWorker", "shared"] {
        assert_eq!(r[kind]["tz"], "Europe/Istanbul", "{kind}: {}", r[kind]);
        assert_eq!(r[kind]["offset"], -180, "{kind}");
        assert_eq!(r[kind]["lang"], "tr-TR", "{kind}");
        assert!(r[kind]["href"].as_str().unwrap().starts_with("http://shop.mesaved.test"), "{kind} sees its real URL: {}", r[kind]["href"]);
    }
    // WebRTC: no candidate may reveal a local or public address.
    assert!(r["rtc"]["error"].is_null(), "{}", r["rtc"]);
    for list in ["candidates", "sdpCandidates"] {
        for c in r["rtc"][list].as_array().unwrap() {
            let c = c.as_str().unwrap();
            assert!(c.contains(".local") || c.trim().is_empty(), "WebRTC candidate exposes an address: {c}");
        }
    }
    assert!(seen_a.lock().unwrap().iter().any(|h| h.contains("shop.mesaved.test")), "the SOCKS5 upstream resolved the name: {:?}", seen_a.lock().unwrap());
    assert!(seen_b.lock().unwrap().is_empty());

    let g = expect(&results, "local", "a geolocation fix", |v| v["geo"]["lat"].is_number()).await;
    assert!((g["geo"]["lat"].as_f64().unwrap() - 41.0138).abs() < 0.001, "{}", g["geo"]);
    assert!((g["geo"]["lon"].as_f64().unwrap() - 28.9497).abs() < 0.001, "{}", g["geo"]);
    assert_eq!(g["secure"], true);
    assert_eq!(g["tz"], "Europe/Istanbul");

    // The toolbar extension loaded and reached the control API with its token.
    wait_until(&core, "the extension", |c| c.extension_seen()).await;
    let (status, st) = control::request(port, t, "GET", "/api/state", None, &[]).await.unwrap();
    assert_eq!(status, 200);
    assert_eq!(st["extension"], true);
    assert_eq!(st["exit"]["country_code"], "TR");
    assert_eq!(control::request(port, None, "GET", "/api/state", None, &[]).await.unwrap().0, 401);

    // ---- 2. live switch to DE: no restart, no reload ------------------------
    println!("== phase 2: live switch to DE: no restart, no reload");
    let pid = l.pid;
    let (status, _) = control::request(port, t, "POST", "/api/connect", Some(&json!({ "kind": "country", "value": "DE" })), &[]).await.unwrap();
    assert_eq!(status, 200);
    let de_lang = "de-DE,de;q=0.9,en-US;q=0.8,en;q=0.7";
    let r = expect(&results, "proxied", "the DE region in the open page", |v| v["tz"] == "Europe/Berlin" && v["acceptLanguage"] == de_lang && v["worker"]["tz"] == "Europe/Berlin").await;
    println!("after live switch (proxied page): {}", serde_json::to_string_pretty(&r).unwrap());
    assert_eq!(r["offset"], -60);
    assert_eq!(r["lang"], "de-DE");
    assert_eq!(r["langs"], json!(["de-DE", "de", "en-US", "en"]));
    assert_eq!(r["moduleWorker"]["tz"], "Europe/Berlin");
    assert_eq!(r["shared"]["tz"], "Europe/Berlin");
    assert_eq!(r["worker"]["lang"], "de-DE");
    assert!(r["n"].as_u64().unwrap() > 1, "same page instance kept running");
    assert!(seen_b.lock().unwrap().iter().any(|h| h.contains("shop.mesaved.test")), "traffic moved to the HTTP upstream");
    assert!(mesaved::process::process_alive(pid), "the browser was not restarted");
    let g = expect(&results, "local", "DE coordinates", |v| v["geo"]["lat"].as_f64().is_some_and(|x| (x - 50.1109).abs() < 0.001)).await;
    assert!((g["geo"]["lon"].as_f64().unwrap() - 8.6821).abs() < 0.001);

    // ---- 3. worker sync toggle ---------------------------------------------
    println!("== phase 3: worker sync toggle");
    control::request(port, t, "POST", "/api/settings", Some(&json!({ "sync_workers": false })), &[]).await.unwrap();
    let r = expect(&results, "proxied", "workers left alone", |v| v["worker"]["tz"] == HOST_TZ).await;
    assert_eq!(r["tz"], "Europe/Berlin", "the page itself stays in the region");
    assert_eq!(r["moduleWorker"]["tz"], HOST_TZ);
    control::request(port, t, "POST", "/api/settings", Some(&json!({ "sync_workers": true })), &[]).await.unwrap();
    expect(&results, "proxied", "workers synced again", |v| v["worker"]["tz"] == "Europe/Berlin").await;

    // ---- 4. toggle off: back to the machine's own environment ---------------
    println!("== phase 4: toggle off: back to the machine's own environment");
    control::request(port, t, "POST", "/api/disconnect", None, &[]).await.unwrap();
    let r = expect(&results, "local", "the direct environment", |v| v["tz"] == HOST_TZ && v["lang"] == "en-US").await;
    assert_eq!(r["langs"], json!(["en-US", "en"]));
    assert_eq!(r["acceptLanguage"], "en-US,en;q=0.9");
    assert_eq!(r["worker"]["tz"], HOST_TZ);

    // ---- 5. profile contents -------------------------------------------------
    println!("== phase 5: profile contents");
    close(l, &dir).await;
    assert!(!browser::profile_in_use(&dir), "the profile lock is released after closing");
    let prefs = std::fs::read_to_string(dir.join("prefs.js")).unwrap();
    assert!(prefs.contains(profile::WIDGET_ID), "the button is placed in the toolbar state");
    let addons: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("extensions.json")).unwrap()).unwrap();
    let ours = addons["addons"].as_array().unwrap().iter().find(|a| a["id"] == profile::EXTENSION_ID).expect("extension registered in the profile");
    println!("extension record: active={} userDisabled={} location={} signedState={} version={}", ours["active"], ours["userDisabled"], ours["location"], ours["signedState"], ours["version"]);
    assert_eq!(ours["active"], true);
    assert_eq!(ours["userDisabled"], false);
    let first_version = ours["version"].as_str().unwrap().to_string();
    let theme = addons["addons"].as_array().unwrap().iter().find(|a| a["type"] == "theme" && a["active"] == true).map(|a| a["id"].as_str().unwrap_or("").to_string());
    println!("active theme: {theme:?}");
    for f in ["user.js", "chrome/userChrome.css", "cookies.sqlite", "places.sqlite"] {
        assert!(dir.join(f).exists(), "{f} lives inside the MeSaved profile folder");
    }
    let mozilla = fake_home.join(".mozilla");
    let leaked: Vec<String> = walk(&mozilla).into_iter().filter(|p| p.is_file()).map(|p| p.display().to_string()).collect();
    println!("files under the OS home's .mozilla after the session: {leaked:?}");
    assert!(!mozilla.join("firefox").join("profiles.ini").exists(), "no profile was registered outside MeSaved's folder");

    // ---- 6. relaunch: new session token, package refreshed -------------------
    println!("== phase 6: relaunch: new session token, package refreshed");
    tokio::time::sleep(Duration::from_millis(1100)).await;
    results.lock().unwrap().clear();
    core.connect(Location::Country("DE".into()));
    wait_until(&core, "DE", |c| c.status() == Status::Connected).await;
    let l = launch(&core, &runtime, &dir, vec![proxied.clone()]).await;
    assert_ne!(l.token, token, "every launch gets a fresh token");
    let r = expect(&results, "proxied", "the relaunched session", |v| v["tz"].is_string()).await;
    assert_eq!(r["tz"], "Europe/Berlin");
    assert_eq!(r["acceptLanguage"], de_lang, "the launch region is native now (intl.accept_languages)");
    assert_eq!(r["lang"], "de-DE");
    wait_until(&core, "the extension after relaunch", |c| c.extension_seen()).await;
    close(l, &dir).await;
    let addons: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("extensions.json")).unwrap()).unwrap();
    let ours = addons["addons"].as_array().unwrap().iter().find(|a| a["id"] == profile::EXTENSION_ID).unwrap();
    assert_ne!(ours["version"].as_str().unwrap(), first_version, "Firefox picked up the refreshed package");

    core.shutdown();
    let _ = std::fs::remove_dir_all(&home);
}

fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                out.extend(walk(&p));
            } else {
                out.push(p);
            }
        }
    }
    out
}
