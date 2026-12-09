//! End-to-end verification of the helper extension in a real Chromium.
//!
//! A local test site spawns classic, module, blob:, nested and Shared workers
//! and POSTs what each of them sees (timezone, offsets, languages, relative
//! URL handling) back to the test — no DevTools / automation channel is used,
//! so the browser runs exactly as MeSaved launches it.
//!
//! Ignored by default (needs a browser):
//!
//! ```text
//! MESAVED_TEST_CHROME=/path/to/chrome cargo test -- --ignored e2e_ --nocapture
//! ```
//!
//! The browser process is started with a *different* `TZ` than the profile's
//! region, which reproduces Windows (where Chromium ignores `TZ` and workers
//! would otherwise report the host zone).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use crate::browser::{self, BrowserKind, LaunchSpec};
use mesaved::config::RegionSettings;
use crate::helper_ext::{self, HelperConfig};

/// Result key counting page loads (`/index.html`, which moves on to `/csp.html`).
const HITS: &str = "__index_hits";
const HOST_TZ: &str = "America/New_York";
const TARGET_TZ: &str = "Europe/Istanbul";

const ENV_JS: &str = r#"
self.envOf = () => ({
  tz: Intl.DateTimeFormat().resolvedOptions().timeZone,
  offset: new Date(2024, 0, 15, 12).getTimezoneOffset(),
  hours: new Date(Date.UTC(2024, 0, 15, 12)).getHours(),
  str: new Date(Date.UTC(2024, 0, 15, 12)).toString(),
  lang: navigator.language,
  langs: Array.from(navigator.languages || []).join(","),
  href: String(self.location.href),
});
"#;

const CLASSIC_JS: &str = r#"
importScripts("env.js", "lib.js");
onmessage = async () => {
  const r = envOf();
  r.lib = self.LIB_OK === true;
  r.fetched = await fetch("data.txt").then((x) => x.text()).catch((e) => "ERR " + e);
  r.nested = await new Promise((res) => {
    try {
      const n = new Worker("nested.js");
      const t = setTimeout(() => res({ error: "timeout" }), 5000);
      n.onmessage = (m) => { clearTimeout(t); res(m.data); };
      n.onerror = (x) => { clearTimeout(t); res({ error: String(x.message) }); };
      n.postMessage("env");
    } catch (x) {
      res({ error: String(x) });
    }
  });
  postMessage(r);
};
"#;

const NESTED_JS: &str = r#"importScripts("env.js"); onmessage = () => postMessage(envOf());"#;

const MODULE_JS: &str = r#"
import { tag } from "./mod-lib.js";
import "./env.js";
onmessage = () => { const r = envOf(); r.tag = tag; r.meta = import.meta.url; postMessage(r); };
"#;

const SHARED_JS: &str = r#"
importScripts("env.js");
onconnect = (e) => { const p = e.ports[0]; p.onmessage = () => p.postMessage(envOf()); p.start(); };
"#;

const PAGE_HTML: &str = r#"<!doctype html><meta charset="utf-8"><title>MeSaved e2e</title>
<script src="env.js"></script>
<script>
const ask = (w, shared) => new Promise((res) => {
  const port = shared ? w.port : w;
  const t = setTimeout(() => res({ error: "timeout" }), 8000);
  port.onmessage = (e) => { clearTimeout(t); res(e.data); };
  w.onerror = (e) => { clearTimeout(t); res({ error: "error: " + (e.message || "") }); };
  if (shared) port.start();
  port.postMessage("env");   // posted immediately: must not be lost by the bootstrap
});
const make = (f) => { try { return f(); } catch (e) { return { failed: String(e) }; } };
const run = async (f, shared) => { const w = make(f); return w.failed ? { error: w.failed } : ask(w, shared); };
(async () => {
  const csp = location.pathname === "/csp.html";
  const out = { main: envOf(), applied: globalThis.__mesavedEnvApplied === true };
  out.classic = await run(() => new Worker("w.js"));
  out.module = await run(() => new Worker("mw.js", { type: "module" }));
  out.shared = await run(() => new SharedWorker("sw.js"), true);
  if (!csp) {
    const src = "importScripts(" + JSON.stringify(location.origin + "/env.js") + "); onmessage = () => postMessage(envOf());";
    out.blob = await run(() => new Worker(URL.createObjectURL(new Blob([src], { type: "text/javascript" }))));
  }
  const probe = make(() => new Worker("nested.js"));
  out.shape = {
    instance: probe instanceof Worker,
    ctor: Worker.prototype.constructor === Worker,
    name: Worker.name,
    proto: Object.getPrototypeOf(probe) === Worker.prototype,
  };
  await fetch("/result?page=" + (csp ? "csp" : "index"), { method: "POST", body: JSON.stringify(out) });
  if (!csp) location.href = "/csp.html";
})();
</script>"#;

type Results = Arc<Mutex<HashMap<String, Value>>>;

async fn serve(listener: TcpListener, results: Results) {
    loop {
        let Ok((mut sock, _)) = listener.accept().await else { return };
        let results = results.clone();
        tokio::spawn(async move {
            let mut buf = Vec::new();
            let mut tmp = [0u8; 8192];
            let (head_end, content_len) = loop {
                let n = match sock.read(&mut tmp).await {
                    Ok(0) | Err(_) => return,
                    Ok(n) => n,
                };
                buf.extend_from_slice(&tmp[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&buf[..pos]).to_ascii_lowercase();
                    let len = head
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length:").and_then(|v| v.trim().parse::<usize>().ok()))
                        .unwrap_or(0);
                    break (pos + 4, len);
                }
            };
            while buf.len() < head_end + content_len {
                match sock.read(&mut tmp).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => buf.extend_from_slice(&tmp[..n]),
                }
            }
            let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
            let mut first = head.lines().next().unwrap_or("").split_whitespace();
            let method = first.next().unwrap_or("");
            let target = first.next().unwrap_or("/");
            let (path, query) = target.split_once('?').unwrap_or((target, ""));
            let js = "text/javascript; charset=utf-8";
            let (status, ctype, extra, body): (&str, &str, &str, String) = match (method, path) {
                ("POST", "/result") => {
                    let name = query.strip_prefix("page=").unwrap_or("?").to_string();
                    let v = serde_json::from_slice(&buf[head_end..]).unwrap_or(Value::Null);
                    results.lock().unwrap().insert(name, v);
                    ("200 OK", "text/plain", "", "ok".into())
                }
                (_, "/" | "/index.html") => {
                    count_page_load(&results);
                    ("200 OK", "text/html; charset=utf-8", "", PAGE_HTML.into())
                }
                // Strict policy: only same-origin workers, so blob: bootstraps are refused.
                (_, "/csp.html") if count_page_load(&results) => (
                    "200 OK",
                    "text/html; charset=utf-8",
                    "Content-Security-Policy: default-src 'self'; script-src 'self' 'unsafe-inline'; worker-src 'self'\r\n",
                    PAGE_HTML.into(),
                ),
                (_, "/probe.html") => ("200 OK", "text/html; charset=utf-8", "", PROBE_HTML.into()),
                (_, "/env.js") => ("200 OK", js, "", ENV_JS.into()),
                (_, "/lib.js") => ("200 OK", js, "", "self.LIB_OK = true;".into()),
                (_, "/mod-lib.js") => ("200 OK", js, "", "export const tag = 'module-ok';".into()),
                (_, "/w.js") => ("200 OK", js, "", CLASSIC_JS.into()),
                (_, "/nested.js") => ("200 OK", js, "", NESTED_JS.into()),
                (_, "/mw.js") => ("200 OK", js, "", MODULE_JS.into()),
                (_, "/sw.js") => ("200 OK", js, "", SHARED_JS.into()),
                (_, "/data.txt") => ("200 OK", "text/plain", "", "relative-fetch-ok".into()),
                _ => ("404 Not Found", "text/plain", "", "not found".into()),
            };
            let resp = format!(
                "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nCache-Control: no-store\r\n{extra}Connection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
            let _ = sock.shutdown().await;
        });
    }
}

/// A page (served through the proxy) that tries every ordinary way a site
/// has to reach this machine or the local network. Ports come in the hash:
/// `#<probe port>,<relay port>`.
const PROBE_HTML: &str = r#"<!doctype html><meta charset="utf-8"><title>MeSaved probe</title><script>
(async () => {
  const [P, RELAY] = location.hash.slice(1).split(",");
  const out = {};
  const attempt = (name, p) => Promise.race([p, new Promise((_, no) => setTimeout(() => no("timeout"), 4000))]).then(() => { out[name] = "answered"; }, (e) => { out[name] = "failed"; });
  const img = (url) => new Promise((ok, no) => { const i = new Image(); i.onload = ok; i.onerror = no; i.src = url; });
  const ws = (url) => new Promise((ok, no) => { const w = new WebSocket(url); w.onopen = ok; w.onerror = no; });
  await Promise.all([
    attempt("fetch 127.0.0.1", fetch(`http://127.0.0.1:${P}/a`, { mode: "no-cors" })),
    attempt("fetch localhost", fetch(`http://localhost:${P}/b`, { mode: "no-cors" })),
    attempt("fetch 192.168.1.1", fetch(`http://192.168.1.1:${P}/c`, { mode: "no-cors" })),
    attempt("fetch [::1]", fetch(`http://[::1]:${P}/d`, { mode: "no-cors" })),
    attempt("fetch 10.0.0.1", fetch(`http://10.0.0.1:${P}/e`, { mode: "no-cors" })),
    attempt("image 127.0.0.1", img(`http://127.0.0.1:${P}/f.png`)),
    attempt("websocket 127.0.0.1", ws(`ws://127.0.0.1:${P}/g`)),
    attempt("fetch relay port", fetch(`http://127.0.0.1:${RELAY}/`, { mode: "no-cors" })),
  ]);
  await fetch("/result?page=probe", { method: "POST", body: JSON.stringify(out) });
})();
</script>"#;

fn count_page_load(results: &Results) -> bool {
    let mut r = results.lock().unwrap();
    let hits = r.get(HITS).and_then(Value::as_u64).unwrap_or(0) + 1;
    r.insert(HITS.into(), hits.into());
    true
}

/// Launch Chromium with the helper (as MeSaved does, plus the flags a
/// headless CI container needs) and collect the two pages' reports.
async fn run_browser(chrome: &PathBuf, workers: bool) -> HashMap<String, Value> {
    run_browser_with(chrome, workers, false).await
}

/// `missed_shim` reproduces Chromium's start-up race (a page committed before
/// the command-line extension was ready) in its worst form: the content
/// script never reaches the page, so only the worker's check can notice.
async fn run_browser_with(chrome: &PathBuf, workers: bool, missed_shim: bool) -> HashMap<String, Value> {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let results: Results = Arc::new(Mutex::new(HashMap::new()));
    let server = tokio::spawn(serve(listener, results.clone()));

    let udd = std::env::temp_dir().join(format!("mesaved-e2e-{}", mesaved::config::new_id()));
    std::fs::create_dir_all(&udd).unwrap();
    let region = RegionSettings { timezone: TARGET_TZ.into(), locale: "tr-TR".into(), latitude: 41.0082, longitude: 28.9784, accuracy: 50.0 };
    let hcfg = HelperConfig::from_region(&region).with_workers(workers);
    let helper = helper_ext::write(&udd.join("MeSavedHelper"), &hcfg).unwrap();
    if missed_shim {
        let path = helper.join("manifest.json");
        let mut m: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        m.as_object_mut().unwrap().remove("content_scripts");
        std::fs::write(&path, serde_json::to_vec(&m).unwrap()).unwrap();
    }
    browser::prepare_profile(&udd, "e2e", &region, true, false).unwrap();
    let spec = LaunchSpec {
        exe: chrome.clone(),
        kind: BrowserKind::Chromium,
        user_data_dir: udd.clone(),
        relay: None,
        region,
        extension_dirs: vec![helper],
        start_url: Some(format!("http://127.0.0.1:{port}/index.html")),
    };
    let mut args = browser::build_args(&spec);
    let url = args.pop().unwrap();
    // Test-only switches (never produced by `build_args`): no display, root user, no system proxy.
    args.extend(["--headless=new", "--no-sandbox", "--disable-gpu", "--no-proxy-server"].map(String::from));
    args.push(url);
    let mut cmd = std::process::Command::new(chrome);
    cmd.args(&args).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    for (k, v) in browser::build_env(&spec) {
        cmd.env(k, v);
    }
    cmd.env("TZ", HOST_TZ); // the "host OS" zone the workers must NOT report
    let mut child = cmd.spawn().expect("start chromium");

    let deadline = std::time::Instant::now() + Duration::from_secs(90);
    loop {
        tokio::time::sleep(Duration::from_millis(250)).await;
        let done = {
            let r = results.lock().unwrap();
            if missed_shim {
                r.get(HITS).and_then(Value::as_u64).unwrap_or(0) >= 3
            } else {
                r.contains_key("index") && r.contains_key("csp")
            }
        };
        if done || std::time::Instant::now() > deadline {
            break;
        }
    }
    // Let the helper's start-up check finish (second pass after 1.5 s): a page
    // that lost the race is reloaded and reports again.
    tokio::time::sleep(Duration::from_millis(if missed_shim { 4000 } else { 2500 })).await;
    browser::terminate_tree(child.id());
    let _ = child.kill();
    let _ = child.wait();
    server.abort();
    let _ = std::fs::remove_dir_all(&udd);
    let out = results.lock().unwrap().clone();
    out
}

fn chrome_from_env() -> Option<PathBuf> {
    std::env::var_os("MESAVED_TEST_CHROME").map(PathBuf::from).filter(|p| p.is_file())
}

fn tz(v: &Value) -> &str {
    v["tz"].as_str().unwrap_or("<none>")
}

/// A worker context that got the shim: Istanbul zone, UTC+3 offsets, Turkish languages.
fn assert_synced(name: &str, v: &Value) {
    assert_eq!(v.get("error"), None, "{name} worker failed: {v}");
    assert_eq!(tz(v), TARGET_TZ, "{name}: {v}");
    assert_eq!(v["offset"], -180, "{name}: {v}");
    assert_eq!(v["hours"], 15, "{name}: {v}");
    assert!(v["str"].as_str().unwrap().contains("GMT+0300"), "{name}: {v}");
    assert_eq!(v["lang"], "tr-TR", "{name}: {v}");
    assert_eq!(v["langs"], "tr-TR,tr,en-US,en", "{name}: {v}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a Chromium binary: set MESAVED_TEST_CHROME"]
async fn e2e_workers_report_target_timezone() {
    let Some(chrome) = chrome_from_env() else {
        eprintln!("MESAVED_TEST_CHROME not set — skipping");
        return;
    };
    let r = run_browser(&chrome, true).await;
    let page = r.get("index").unwrap_or_else(|| panic!("no report from the test page (got {:?})", r.keys().collect::<Vec<_>>()));
    println!("index: {}", serde_json::to_string_pretty(page).unwrap());
    assert_eq!(page["applied"], true, "helper did not load");
    assert_synced("main", &page["main"]);
    for kind in ["classic", "module", "shared", "blob"] {
        assert_synced(kind, &page[kind]);
    }
    assert_synced("nested", &page["classic"]["nested"]);
    // Relative URLs inside the bootstrapped worker still resolve against the real script.
    assert_eq!(page["classic"]["lib"], true);
    assert_eq!(page["classic"]["fetched"], "relative-fetch-ok");
    assert!(page["classic"]["href"].as_str().unwrap().ends_with("/w.js"), "{}", page["classic"]["href"]);
    assert_eq!(page["module"]["tag"], "module-ok");
    assert!(page["module"]["meta"].as_str().unwrap().ends_with("/mw.js"));
    // The wrapped constructor still looks like Worker.
    assert_eq!(page["shape"], serde_json::json!({"instance": true, "ctor": true, "name": "Worker", "proto": true}));

    // Strict worker-src CSP: blob bootstraps are refused, workers must still
    // start through the native constructor (reporting the host zone).
    let csp = r.get("csp").expect("no report from the CSP page");
    println!("csp: {}", serde_json::to_string_pretty(csp).unwrap());
    assert_synced("csp main", &csp["main"]);
    for kind in ["classic", "module", "shared"] {
        assert_eq!(csp[kind].get("error"), None, "CSP fallback broke the {kind} worker: {}", csp[kind]);
        assert_eq!(tz(&csp[kind]), HOST_TZ, "{kind}: {}", csp[kind]);
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a Chromium binary: set MESAVED_TEST_CHROME"]
async fn e2e_worker_sync_can_be_switched_off() {
    let Some(chrome) = chrome_from_env() else {
        eprintln!("MESAVED_TEST_CHROME not set — skipping");
        return;
    };
    let r = run_browser(&chrome, false).await;
    let page = r.get("index").expect("no report from the test page");
    println!("index: {}", serde_json::to_string_pretty(page).unwrap());
    assert_synced("main", &page["main"]);
    // Toggle off: workers are untouched and keep the host zone.
    for kind in ["classic", "module", "shared", "blob"] {
        assert_eq!(page[kind].get("error"), None, "{kind}: {}", page[kind]);
        assert_eq!(tz(&page[kind]), HOST_TZ, "{kind}: {}", page[kind]);
    }
    assert!(page["classic"]["href"].as_str().unwrap().ends_with("/w.js"));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a Chromium binary: set MESAVED_TEST_CHROME"]
async fn e2e_page_that_missed_the_shim_is_reloaded_once() {
    let Some(chrome) = chrome_from_env() else {
        eprintln!("MESAVED_TEST_CHROME not set — skipping");
        return;
    };
    let r = run_browser_with(&chrome, true, true).await;
    let hits = r.get(HITS).and_then(Value::as_u64).unwrap_or(0);
    println!("test pages loaded {hits} time(s)");
    // index.html, then csp.html, plus exactly one reload by the helper's
    // worker: no reload loop even though this (crippled) helper can never
    // fix the page.
    assert_eq!(hits, 3, "expected exactly one reload");
}

/// Launch a proxied profile (relay → authenticated SOCKS5 test upstream) on
/// the probe page and return what the page reported plus how many
/// connections reached the local "victim" server.
async fn run_probe(chrome: &PathBuf, guard: bool) -> (Value, u64, u64) {
    use mesaved::config::{ProxyConfig, ProxyKind};
    use mesaved::proxy::{fixtures, Bridge, RelayOptions};
    use std::sync::atomic::Ordering;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let site = listener.local_addr().unwrap().port();
    let results: Results = Arc::new(Mutex::new(HashMap::new()));
    let server = tokio::spawn(serve(listener, results.clone()));
    let (victim, hits) = fixtures::counting_origin("local-service").await.unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let upstream = fixtures::socks5_server("qa", "secret", seen.clone()).await.unwrap();
    let up = ProxyConfig::parse(&format!("socks5://qa:secret@{upstream}"), ProxyKind::Socks5).unwrap();
    let relay = Bridge::start_with(Some(up), RelayOptions { block_private_destinations: guard, ..Default::default() }).await.unwrap();

    let udd = std::env::temp_dir().join(format!("mesaved-e2e-{}", mesaved::config::new_id()));
    std::fs::create_dir_all(&udd).unwrap();
    let region = RegionSettings { timezone: TARGET_TZ.into(), locale: "tr-TR".into(), latitude: 41.0082, longitude: 28.9784, accuracy: 50.0 };
    let helper = helper_ext::write(&udd.join("MeSavedHelper"), &HelperConfig::from_region(&region)).unwrap();
    browser::prepare_profile(&udd, "e2e", &region, true, true).unwrap();
    browser::verify_strict_egress_prefs(&udd).unwrap();
    let spec = LaunchSpec {
        exe: chrome.clone(),
        kind: BrowserKind::Chromium,
        user_data_dir: udd.clone(),
        relay: Some(relay.addr()),
        region,
        extension_dirs: vec![helper],
        // The name exists only behind the upstream: loading it proves remote DNS.
        start_url: Some(format!("http://shop.mesaved.test:{site}/probe.html#{},{}", victim.port(), relay.port())),
    };
    let mut args = browser::build_args(&spec);
    browser::verify_strict_egress_args(&args, relay.addr()).unwrap();
    let url = args.pop().unwrap();
    // Test-only switches: no display, root user. The proxy switches stay exactly as MeSaved sets them.
    args.extend(["--headless=new", "--no-sandbox", "--disable-gpu"].map(String::from));
    args.push(url);
    let mut cmd = std::process::Command::new(chrome);
    cmd.args(&args).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    for (k, v) in browser::build_env(&spec) {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().expect("start chromium");
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while !results.lock().unwrap().contains_key("probe") && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    browser::terminate_tree(child.id());
    let _ = child.kill();
    let _ = child.wait();
    server.abort();
    let _ = std::fs::remove_dir_all(&udd);
    let report = results.lock().unwrap().get("probe").cloned().unwrap_or(Value::Null);
    assert!(seen.lock().unwrap().iter().any(|h| h == "shop.mesaved.test"), "the page was not loaded through the upstream: {:?}", seen.lock().unwrap());
    (report, hits.load(Ordering::SeqCst), relay.stats.blocked.load(Ordering::Relaxed))
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a Chromium binary: set MESAVED_TEST_CHROME"]
async fn e2e_proxied_page_cannot_reach_this_machine_or_the_lan() {
    let Some(chrome) = chrome_from_env() else {
        eprintln!("MESAVED_TEST_CHROME not set — skipping");
        return;
    };
    let (report, hits, refused) = run_probe(&chrome, true).await;
    println!("probe page: {report}\nconnections to the local service: {hits}, refused by the relay: {refused}");
    assert!(report.is_object(), "the probe page did not report");
    assert_eq!(hits, 0, "a web page reached a service on this machine");
    // `<-loopback>` sent the loopback attempts to the relay, which refused them.
    assert!(refused >= 5, "only {refused} probes arrived at the relay: did some bypass the proxy?");

    // The same page with only the relay's guard switched off: the (test)
    // upstream forwards everything to this machine, so the probes land. This
    // shows the first run was stopped by the guard, not by luck.
    let (report, hits, refused) = run_probe(&chrome, false).await;
    println!("control run without the guard: {report}\nconnections to the local service: {hits}");
    // One refusal remains on every route: the relay never connects to itself.
    assert_eq!(refused, 1, "with the guard off only the probe of the relay's own port is refused");
    assert!(hits >= 1, "control run: the probes should reach the local service when the guard is off");
}
