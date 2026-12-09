//! Local control API for the toolbar extension.
//!
//! A tiny HTTP/1.1 server on `127.0.0.1:<ephemeral port>`. It replaces
//! Firefox native messaging (which would need registry keys): the extension
//! is handed the port and a per-session random bearer token inside its
//! package, and every request must present that token.
//!
//! Hardening: loopback peers only, exact `Host` check (DNS rebinding), no
//! CORS headers and no preflight support (web pages cannot call it even if
//! they guess the port), constant-time token comparison, bounded request
//! sizes and timeouts.

use std::collections::HashMap;
use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

use crate::core::Core;
use mesaved::config::ProxyKind;

const MAX_HEAD: usize = 16 * 1024;
const MAX_BODY: usize = 256 * 1024;
const READ_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_LONG_POLL: u64 = 30;

pub struct ControlServer {
    addr: SocketAddr,
    shutdown: watch::Sender<bool>,
}

struct Request {
    method: String,
    path: String,
    query: HashMap<String, String>,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

struct Response {
    status: u16,
    body: Value,
}

fn ok(body: Value) -> Response {
    Response { status: 200, body }
}

fn err(status: u16, message: impl Into<String>) -> Response {
    Response { status, body: json!({ "error": message.into() }) }
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        413 => "Payload Too Large",
        _ => "Error",
    }
}

/// Compare without leaking where the first difference is.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

impl ControlServer {
    pub async fn start(core: Arc<Core>, token: String) -> io::Result<ControlServer> {
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).await?;
        let addr = listener.local_addr()?;
        let (tx, rx) = watch::channel(false);
        log::info!("control API listening on {addr}");
        let token = Arc::new(token);
        tokio::spawn(async move {
            let mut stop = rx.clone();
            loop {
                tokio::select! {
                    _ = stop.changed() => break,
                    res = listener.accept() => match res {
                        Ok((sock, peer)) => {
                            if !peer.ip().is_loopback() {
                                continue;
                            }
                            let core = core.clone();
                            let token = token.clone();
                            let mut stop_conn = rx.clone();
                            tokio::spawn(async move {
                                tokio::select! {
                                    _ = stop_conn.changed() => {}
                                    _ = serve(sock, addr.port(), core, token) => {}
                                }
                            });
                        }
                        Err(e) => {
                            log::warn!("control API accept error: {e}");
                            tokio::time::sleep(Duration::from_millis(50)).await;
                        }
                    }
                }
            }
            log::info!("control API {addr} stopped");
        });
        Ok(ControlServer { addr, shutdown: tx })
    }

    pub fn port(&self) -> u16 {
        self.addr.port()
    }

    pub fn stop(&self) {
        let _ = self.shutdown.send(true);
    }
}

impl Drop for ControlServer {
    fn drop(&mut self) {
        self.stop();
    }
}

async fn serve(mut sock: TcpStream, port: u16, core: Arc<Core>, token: Arc<String>) {
    let resp = match tokio::time::timeout(READ_TIMEOUT, read_request(&mut sock)).await {
        Err(_) => err(408, "request timed out"),
        Ok(Err(e)) => err(if e.kind() == io::ErrorKind::InvalidData { 400 } else { 413 }, e.to_string()),
        Ok(Ok(req)) => match authorize(&req, port, &token) {
            Err(resp) => resp,
            Ok(()) => {
                if req.headers.get("x-mesaved-client").map(String::as_str) == Some("background") {
                    core.mark_extension_seen();
                }
                route(req, &core).await
            }
        },
    };
    let body = resp.body.to_string();
    let mut head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n",
        resp.status,
        reason(resp.status),
        body.len()
    );
    if resp.status == 401 {
        head.push_str("WWW-Authenticate: Bearer\r\n");
    }
    head.push_str("\r\n");
    let _ = sock.write_all(head.as_bytes()).await;
    let _ = sock.write_all(body.as_bytes()).await;
    let _ = sock.shutdown().await;
}

fn invalid(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.to_string())
}

async fn read_request(sock: &mut TcpStream) -> io::Result<Request> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 2048];
    let head_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        if buf.len() > MAX_HEAD {
            return Err(io::Error::other("request head too large"));
        }
        let n = sock.read(&mut chunk).await?;
        if n == 0 {
            return Err(invalid("connection closed before the request was complete"));
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = std::str::from_utf8(&buf[..head_end]).map_err(|_| invalid("request head is not UTF-8"))?.to_string();
    let mut lines = head.split("\r\n");
    let mut first = lines.next().unwrap_or("").split(' ');
    let method = first.next().unwrap_or("").to_string();
    let target = first.next().unwrap_or("").to_string();
    let version = first.next().unwrap_or("");
    if method.is_empty() || !target.starts_with('/') || !version.starts_with("HTTP/1.") {
        return Err(invalid("malformed request line"));
    }
    let mut headers = HashMap::new();
    for line in lines {
        let (name, value) = line.split_once(':').ok_or_else(|| invalid("malformed header"))?;
        headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
    }
    if headers.contains_key("transfer-encoding") {
        return Err(invalid("chunked bodies are not accepted"));
    }
    let len: usize = match headers.get("content-length") {
        Some(v) => v.parse().map_err(|_| invalid("bad Content-Length"))?,
        None => 0,
    };
    if len > MAX_BODY {
        return Err(io::Error::other("request body too large"));
    }
    let mut body = buf[head_end + 4..].to_vec();
    if body.len() > len {
        return Err(invalid("unexpected data after the request body"));
    }
    while body.len() < len {
        let n = sock.read(&mut chunk).await?;
        if n == 0 {
            return Err(invalid("connection closed before the body was complete"));
        }
        body.extend_from_slice(&chunk[..n]);
        if body.len() > len {
            return Err(invalid("unexpected data after the request body"));
        }
    }
    let (path, query_text) = target.split_once('?').unwrap_or((target.as_str(), ""));
    let query = query_text.split('&').filter_map(|kv| kv.split_once('=')).map(|(k, v)| (k.to_string(), v.to_string())).collect();
    Ok(Request { method, path: path.to_string(), query, headers, body })
}

fn authorize(req: &Request, port: u16, token: &str) -> Result<(), Response> {
    let host = req.headers.get("host").map(String::as_str).unwrap_or("");
    if host != format!("127.0.0.1:{port}") && host != format!("localhost:{port}") {
        return Err(err(403, "unexpected Host header"));
    }
    if req.method == "OPTIONS" {
        // No CORS: cross-origin pages get no preflight approval.
        return Err(err(403, "cross-origin requests are not allowed"));
    }
    if let Some(origin) = req.headers.get("origin") {
        if !origin.starts_with("moz-extension://") {
            return Err(err(403, "requests from web pages are not allowed"));
        }
    }
    let presented = req.headers.get("authorization").and_then(|v| v.strip_prefix("Bearer ")).unwrap_or("");
    if presented.is_empty() || !constant_time_eq(presented.as_bytes(), token.as_bytes()) {
        return Err(err(401, "missing or wrong bearer token"));
    }
    Ok(())
}

fn body_json(req: &Request) -> Result<Value, Response> {
    if req.body.is_empty() {
        return Ok(json!({}));
    }
    let v: Value = serde_json::from_slice(&req.body).map_err(|e| err(400, format!("invalid JSON body: {e}")))?;
    if v.is_object() {
        Ok(v)
    } else {
        Err(err(400, "the body must be a JSON object"))
    }
}

fn safe_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn parse_scheme(v: Option<&str>) -> Result<ProxyKind, Response> {
    match v.unwrap_or("http").to_ascii_lowercase().as_str() {
        "http" => Ok(ProxyKind::Http),
        "https" => Ok(ProxyKind::Https),
        "socks5" | "socks" | "socks5h" => Ok(ProxyKind::Socks5),
        other => Err(err(400, format!("unknown proxy type “{other}”"))),
    }
}

async fn route(req: Request, core: &Arc<Core>) -> Response {
    match handle(req, core).await {
        Ok(r) | Err(r) => r,
    }
}

async fn handle(req: Request, core: &Arc<Core>) -> Result<Response, Response> {
    let segments: Vec<&str> = req.path.trim_matches('/').split('/').collect();
    let method = req.method.as_str();
    match (method, segments.as_slice()) {
        ("GET", ["api", "ping"]) => Ok(ok(json!({ "ok": true, "app": "MeSaved", "version": env!("CARGO_PKG_VERSION") }))),
        ("GET", ["api", "state"]) => {
            let since: u64 = req.query.get("since").and_then(|v| v.parse().ok()).unwrap_or(0);
            let wait: u64 = req.query.get("wait").and_then(|v| v.parse().ok()).unwrap_or(0).min(MAX_LONG_POLL);
            if wait > 0 && since >= core.rev() {
                let mut rx = core.subscribe();
                let changed = async {
                    while *rx.borrow_and_update() <= since {
                        if rx.changed().await.is_err() {
                            break;
                        }
                    }
                };
                let _ = tokio::time::timeout(Duration::from_secs(wait), changed).await;
            }
            Ok(ok(core.state_json()))
        }
        ("POST", ["api", "connect"]) => {
            let body = body_json(&req)?;
            let kind = body["kind"].as_str().unwrap_or("recommended");
            let target = Core::parse_target(kind, body["value"].as_str()).map_err(|e| err(400, e))?;
            core.connect(target);
            Ok(ok(core.state_json()))
        }
        ("POST", ["api", "disconnect"]) => {
            core.disconnect();
            Ok(ok(core.state_json()))
        }
        ("POST", ["api", "check"]) => {
            core.check_all();
            Ok(ok(core.state_json()))
        }
        ("POST", ["api", "proxies"]) => {
            let body = body_json(&req)?;
            let text = body["text"].as_str().ok_or_else(|| err(400, "“text” is required"))?;
            let scheme = parse_scheme(body["scheme"].as_str())?;
            let (added, duplicates, errors) = core.add_proxies(text, scheme);
            Ok(ok(json!({ "added": added, "duplicates": duplicates, "errors": errors, "state": core.state_json() })))
        }
        ("DELETE", ["api", "proxies", id]) if safe_id(id) => {
            if core.remove_proxy(id) {
                Ok(ok(core.state_json()))
            } else {
                Err(err(404, "no such proxy"))
            }
        }
        ("POST", ["api", "proxies", id, "check"]) if safe_id(id) => {
            if !core.has_proxy(id) {
                return Err(err(404, "no such proxy"));
            }
            core.check(vec![id.to_string()]);
            Ok(ok(core.state_json()))
        }
        ("POST", ["api", "settings"]) => {
            let body = body_json(&req)?;
            core.set_settings(body["sync_workers"].as_bool(), body["webrtc_disabled"].as_bool(), body["strict_proxy_only"].as_bool());
            Ok(ok(core.state_json()))
        }
        ("POST", ["api", "profiles"]) => {
            let body = body_json(&req)?;
            let name = body["name"].as_str().ok_or_else(|| err(400, "“name” is required"))?;
            core.create_profile(name).map_err(|e| err(400, e))?;
            Ok(ok(core.state_json()))
        }
        ("POST", ["api", "profiles", "switch"]) => {
            let body = body_json(&req)?;
            let name = body["name"].as_str().ok_or_else(|| err(400, "“name” is required"))?;
            core.request_profile_switch(name).map_err(|e| err(400, e))?;
            Ok(ok(json!({ "ok": true, "restarting": true })))
        }
        ("POST", ["api", "window"]) => {
            core.request_window();
            Ok(ok(json!({ "ok": true })))
        }
        (_, ["api", ..]) if !matches!(method, "GET" | "POST" | "DELETE") => Err(err(405, "method not allowed")),
        _ => Err(err(404, "not found")),
    }
}

/// Minimal client for the API (second-instance hand-off, self-test, tests).
/// `extra_headers` are sent verbatim; pass `host` to override the Host line.
pub async fn request(port: u16, token: Option<&str>, method: &str, path: &str, body: Option<&Value>, extra_headers: &[(&str, &str)]) -> io::Result<(u16, Value)> {
    let mut s = tokio::time::timeout(Duration::from_secs(5), TcpStream::connect((Ipv4Addr::LOCALHOST, port))).await.map_err(|_| io::Error::other("connect timed out"))??;
    let body_text = body.map(Value::to_string).unwrap_or_default();
    let mut head = format!("{method} {path} HTTP/1.1\r\n");
    if !extra_headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("host")) {
        head.push_str(&format!("Host: 127.0.0.1:{port}\r\n"));
    }
    if let Some(t) = token {
        head.push_str(&format!("Authorization: Bearer {t}\r\n"));
    }
    for (k, v) in extra_headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    if body.is_some() {
        head.push_str(&format!("Content-Type: application/json\r\nContent-Length: {}\r\n", body_text.len()));
    }
    head.push_str("Connection: close\r\n\r\n");
    s.write_all(head.as_bytes()).await?;
    s.write_all(body_text.as_bytes()).await?;
    let mut raw = Vec::new();
    tokio::time::timeout(Duration::from_secs(40), s.read_to_end(&mut raw)).await.map_err(|_| io::Error::other("response timed out"))??;
    let text = String::from_utf8_lossy(&raw);
    let (head, body) = text.split_once("\r\n\r\n").ok_or_else(|| invalid("malformed response"))?;
    let status: u16 = head.split(' ').nth(1).and_then(|s| s.parse().ok()).ok_or_else(|| invalid("malformed status line"))?;
    let value = serde_json::from_str(body).unwrap_or(Value::Null);
    Ok((status, value))
}

/// Auth checks shared by the unit tests and `--self-test`.
pub async fn verify_auth() -> Result<String, String> {
    let dir = std::env::temp_dir().join(format!("mesaved-control-{}", mesaved::config::new_id()));
    let core = Core::start(dir.join("gecko-config.json"), crate::core::network_lookup()).await.map_err(|e| e.to_string())?;
    let token = crate::ext::random_token();
    let server = ControlServer::start(core.clone(), token.clone()).await.map_err(|e| e.to_string())?;
    let port = server.port();
    let e = |e: io::Error| e.to_string();
    let expect = |what: &str, got: u16, want: u16| if got == want { Ok(()) } else { Err(format!("{what}: HTTP {got}, expected {want}")) };

    let (s, _) = request(port, None, "GET", "/api/state", None, &[]).await.map_err(e)?;
    expect("no token", s, 401)?;
    let (s, _) = request(port, Some("0000"), "GET", "/api/state", None, &[]).await.map_err(e)?;
    expect("wrong token", s, 401)?;
    let almost = format!("{}x", &token[..token.len() - 1]);
    let (s, _) = request(port, Some(&almost), "POST", "/api/disconnect", None, &[]).await.map_err(e)?;
    expect("near-miss token", s, 401)?;
    let (s, _) = request(port, Some(&token), "GET", "/api/state", None, &[("Host", "evil.example")]).await.map_err(e)?;
    expect("foreign Host", s, 403)?;
    let (s, _) = request(port, Some(&token), "GET", "/api/state", None, &[("Origin", "https://evil.example")]).await.map_err(e)?;
    expect("web origin", s, 403)?;
    let (s, _) = request(port, None, "OPTIONS", "/api/state", None, &[("Origin", "https://evil.example"), ("Access-Control-Request-Method", "POST")]).await.map_err(e)?;
    expect("CORS preflight", s, 403)?;
    let (s, v) = request(port, Some(&token), "GET", "/api/state", None, &[("Origin", "moz-extension://0b0b0b0b-aaaa-bbbb-cccc-121212121212")]).await.map_err(e)?;
    expect("valid token", s, 200)?;
    if v["connection"]["status"].as_str().is_none() || v["app"]["name"] != "MeSaved" {
        return Err("state JSON is incomplete".into());
    }
    server.stop();
    core.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
    Ok(format!("127.0.0.1:{port} — 401 without/with wrong token, 403 for foreign Host, web Origin and preflight, 200 with the session token"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::testing::{lookup, temp_config, wait_until};
    use crate::core::Status;

    async fn server() -> (Arc<Core>, ControlServer, String) {
        let core = Core::start(temp_config(), lookup()).await.unwrap();
        let token = crate::ext::random_token();
        let server = ControlServer::start(core.clone(), token.clone()).await.unwrap();
        (core, server, token)
    }

    #[test]
    fn constant_time_compare() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"abcd"));
        assert!(!constant_time_eq(b"", b"a"));
    }

    #[tokio::test]
    async fn token_host_and_origin_are_enforced() {
        let summary = verify_auth().await.unwrap();
        assert!(summary.contains("401"), "{summary}");
    }

    #[tokio::test]
    async fn every_route_requires_the_token() {
        let (_core, server, _token) = server().await;
        let port = server.port();
        for (method, path) in [
            ("GET", "/api/ping"),
            ("GET", "/api/state"),
            ("POST", "/api/connect"),
            ("POST", "/api/disconnect"),
            ("POST", "/api/check"),
            ("POST", "/api/proxies"),
            ("DELETE", "/api/proxies/abc"),
            ("POST", "/api/proxies/abc/check"),
            ("POST", "/api/settings"),
            ("POST", "/api/profiles"),
            ("POST", "/api/profiles/switch"),
            ("POST", "/api/window"),
            ("GET", "/"),
            ("GET", "/session.json"),
        ] {
            let (status, body) = request(port, None, method, path, Some(&json!({})), &[]).await.unwrap();
            assert_eq!(status, 401, "{method} {path}");
            assert!(body.get("proxies").is_none());
        }
    }

    #[tokio::test]
    async fn panel_flow_add_connect_switch_and_settings() {
        let (core, server, token) = server().await;
        let port = server.port();
        let t = Some(token.as_str());

        let (s, v) = request(port, t, "POST", "/api/proxies", Some(&json!({ "text": "tr:pw@10.1.1.1:8080\n10.1.1.2:1080:de:pw\nnot a proxy", "scheme": "socks5" })), &[]).await.unwrap();
        assert_eq!(s, 200);
        assert_eq!(v["added"], 2);
        assert_eq!(v["errors"].as_array().unwrap().len(), 1);
        assert!(!v.to_string().contains("pw@") && !v.to_string().contains(":pw"), "no passwords in responses");
        wait_until(&core, "checks", |c| c.state_json()["proxies"].as_array().unwrap().iter().all(|p| p["checking"] == false)).await;

        let (s, v) = request(port, t, "POST", "/api/connect", Some(&json!({ "kind": "country", "value": "tr" })), &[]).await.unwrap();
        assert_eq!(s, 200);
        let rev = v["rev"].as_u64().unwrap();
        // Long poll: returns as soon as the connection settles.
        let (_, v) = request(port, t, "GET", &format!("/api/state?since={rev}&wait=10"), None, &[("X-MeSaved-Client", "background")]).await.unwrap();
        assert!(v["rev"].as_u64().unwrap() > rev);
        assert!(core.extension_seen());
        wait_until(&core, "TR", |c| c.status() == Status::Connected).await;
        let (_, v) = request(port, t, "GET", "/api/state", None, &[]).await.unwrap();
        assert_eq!(v["exit"]["country_code"], "TR");
        assert_eq!(v["extension"], true);

        let de = v["proxies"].as_array().unwrap().iter().find(|p| p["country_code"] == "DE").unwrap()["id"].as_str().unwrap().to_string();
        let (s, _) = request(port, t, "POST", "/api/connect", Some(&json!({ "kind": "proxy", "value": de })), &[]).await.unwrap();
        assert_eq!(s, 200);
        wait_until(&core, "DE", |c| c.status() == Status::Connected && c.state_json()["exit"]["country_code"] == "DE").await;

        let (s, v) = request(port, t, "POST", "/api/settings", Some(&json!({ "sync_workers": false })), &[]).await.unwrap();
        assert_eq!((s, &v["settings"]["sync_workers"], &v["settings"]["webrtc_disabled"]), (200, &json!(false), &json!(false)));
        let (s, v) = request(port, t, "POST", "/api/profiles", Some(&json!({ "name": "Shop DE" })), &[]).await.unwrap();
        assert_eq!(s, 200);
        assert_eq!(v["profiles"], json!(["default", "Shop DE"]));
        let (s, _) = request(port, t, "POST", "/api/profiles/switch", Some(&json!({ "name": "Shop DE" })), &[]).await.unwrap();
        assert_eq!(s, 200);
        assert_eq!(core.take_pending_profile().as_deref(), Some("Shop DE"));

        let (s, _) = request(port, t, "DELETE", &format!("/api/proxies/{de}"), None, &[]).await.unwrap();
        assert_eq!(s, 200);
        let (s, _) = request(port, t, "DELETE", &format!("/api/proxies/{de}"), None, &[]).await.unwrap();
        assert_eq!(s, 404);
        let (s, _) = request(port, t, "POST", "/api/disconnect", None, &[]).await.unwrap();
        assert_eq!(s, 200);
        assert_eq!(core.status(), Status::Direct);
    }

    #[tokio::test]
    async fn bad_requests_are_rejected_cleanly() {
        let (_core, server, token) = server().await;
        let port = server.port();
        let t = Some(token.as_str());
        let (s, _) = request(port, t, "POST", "/api/connect", Some(&json!({ "kind": "country", "value": "Turkey" })), &[]).await.unwrap();
        assert_eq!(s, 400);
        let (s, _) = request(port, t, "POST", "/api/proxies", Some(&json!({ "text": "1.2.3.4:80", "scheme": "ftp" })), &[]).await.unwrap();
        assert_eq!(s, 400);
        let (s, _) = request(port, t, "POST", "/api/profiles", Some(&json!({ "name": "../../x" })), &[]).await.unwrap();
        assert_eq!(s, 400);
        let (s, _) = request(port, t, "GET", "/api/nope", None, &[]).await.unwrap();
        assert_eq!(s, 404);
        let (s, _) = request(port, t, "PUT", "/api/state", None, &[]).await.unwrap();
        assert_eq!(s, 405);
        let (s, _) = request(port, t, "DELETE", "/api/proxies/..%2f..", None, &[]).await.unwrap();
        assert_eq!(s, 404);
        // Oversized body is refused before it is read.
        let mut raw = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await.unwrap();
        raw.write_all(format!("POST /api/proxies HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nContent-Length: 99999999\r\n\r\n").as_bytes()).await.unwrap();
        let mut out = Vec::new();
        raw.read_to_end(&mut out).await.unwrap();
        assert!(String::from_utf8_lossy(&out).starts_with("HTTP/1.1 413"));
    }
}
