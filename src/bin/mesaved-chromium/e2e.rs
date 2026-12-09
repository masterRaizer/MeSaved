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
    browser::prepare_profile(&udd, "e2e", &region, true).unwrap();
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
