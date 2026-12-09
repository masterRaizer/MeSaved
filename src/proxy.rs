//! Local loopback proxy relay.
//!
//! Chromium is pointed at `http://127.0.0.1:<ephemeral>` (no credentials, so
//! it never shows an authentication prompt). The relay accepts HTTP proxy
//! requests (`CONNECT host:port` for TLS / WebSockets and absolute-form
//! `GET http://…` for plain HTTP) and forwards them through the configured
//! upstream proxy, adding authentication itself:
//!
//! * HTTP / HTTPS upstream – `CONNECT` with `Proxy-Authorization: Basic …`
//!   (TLS to the proxy itself for `https://` proxies).
//! * SOCKS5 upstream – RFC 1928 with RFC 1929 username/password auth, always
//!   sending the *hostname* (ATYP 0x03) so DNS is resolved by the proxy.
//!
//! The relay never resolves destination hostnames locally when an upstream
//! is configured, which together with Chromium's `--host-resolver-rules`
//! keeps every DNS lookup on the proxy side.
//!
//! The same port also speaks SOCKS5 (no auth) to the browser, which is what
//! Firefox uses for non-HTTP traffic (`network.proxy.socks`).
//!
//! The upstream can be **hot-swapped** with [`Bridge::set_upstream`]: new
//! connections use the new route immediately and every connection opened
//! through the previous route is torn down, so nothing keeps flowing through
//! the old exit. [`Upstream::Blocked`] is a kill switch: the relay stays up
//! but refuses every request.
//!
//! **Fail closed.** With an upstream proxy configured there is exactly one way
//! out: through that proxy. If it is unreachable, rejects the credentials,
//! stalls or drops mid-session, the browser gets a gateway error (`502`/`504`,
//! or a SOCKS5 failure reply) and the connection is closed. No code path
//! connects to a destination directly in that mode.
//!
//! **Private-network guard.** While an upstream proxy is in use, destinations
//! on this machine or its local network (loopback, RFC 1918, link-local,
//! `localhost`, …) are refused before the upstream is even contacted, so a web
//! page cannot use the relay to probe local services.

use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

use crate::config::{b64, format_host_port, ProxyConfig, ProxyKind};

const MAX_HEAD: usize = 64 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const HEAD_TIMEOUT: Duration = Duration::from_secs(30);

/// Boxed bidirectional stream (plain TCP or TLS to an HTTPS proxy).
pub trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}
pub type BoxStream = Box<dyn Stream>;

/// Counters exposed to the UI.
#[derive(Debug, Default)]
pub struct BridgeStats {
    pub connections: AtomicU64,
    pub active: AtomicU64,
    pub failures: AtomicU64,
    pub bytes_up: AtomicU64,
    pub bytes_down: AtomicU64,
    /// Requests refused by the private-network guard.
    pub blocked: AtomicU64,
    /// Loopback ports that are never a destination, whatever the route: the
    /// relay's own port and any registered with
    /// [`Bridge::protect_loopback_port`] (MeSaved's control API).
    protected_ports: RwLock<Vec<u16>>,
}

/// Behaviour switches of a relay.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RelayOptions {
    /// Refuse loopback / private / link-local destinations while an upstream
    /// proxy is in use (see [`is_private_destination`]).
    pub block_private_destinations: bool,
    /// How long reaching the destination through the upstream may take
    /// (TCP connect plus proxy handshake) before the browser gets `504`.
    pub connect_timeout: Duration,
}

impl Default for RelayOptions {
    fn default() -> Self {
        RelayOptions { block_private_destinations: true, connect_timeout: CONNECT_TIMEOUT }
    }
}

/// True for destinations that live on this machine or its local network:
/// `localhost` names, `127.0.0.0/8`, `10.0.0.0/8`, `172.16.0.0/12`,
/// `192.168.0.0/16`, `169.254.0.0/16`, `0.0.0.0/8`, `::1`, `::`, `fc00::/7`,
/// `fe80::/10`, and IPv6 forms that embed one of those IPv4 ranges. IPv4
/// literals are also recognised in their shorthand, hex and octal spellings
/// (`127.1`, `0x7f000001`, `2130706433`).
pub fn is_private_destination(host: &str) -> bool {
    let h = host.trim().trim_start_matches('[').trim_end_matches(']').trim_end_matches('.').to_ascii_lowercase();
    if h.is_empty() || h == "localhost" || h.ends_with(".localhost") || h == "localhost.localdomain" || h == "ip6-localhost" || h == "ip6-loopback" {
        return true;
    }
    // An IPv6 zone id (`fe80::1%eth0`) is not part of the address.
    let addr = h.split('%').next().unwrap_or(&h);
    if let Ok(v6) = addr.parse::<Ipv6Addr>() {
        return private_v6(v6);
    }
    parse_ipv4_loose(addr).is_some_and(private_v4)
}

/// True for names and addresses that mean "this machine".
pub fn is_loopback_destination(host: &str) -> bool {
    let h = host.trim().trim_start_matches('[').trim_end_matches(']').trim_end_matches('.').to_ascii_lowercase();
    if h.is_empty() || h == "localhost" || h.ends_with(".localhost") || h == "localhost.localdomain" || h == "ip6-localhost" || h == "ip6-loopback" {
        return true;
    }
    let addr = h.split('%').next().unwrap_or(&h);
    let v4_local = |a: Ipv4Addr| a.octets()[0] == 127 || a.octets()[0] == 0;
    if let Ok(v6) = addr.parse::<Ipv6Addr>() {
        let s = v6.segments();
        let embeds_v4 = s[..5] == [0, 0, 0, 0, 0] && (s[5] == 0xffff || s[5] == 0) || s[..6] == [0x64, 0xff9b, 0, 0, 0, 0];
        return v6.is_loopback() || v6.is_unspecified() || (embeds_v4 && v4_local(Ipv4Addr::new((s[6] >> 8) as u8, s[6] as u8, (s[7] >> 8) as u8, s[7] as u8)));
    }
    parse_ipv4_loose(addr).is_some_and(v4_local)
}

fn private_v4(a: Ipv4Addr) -> bool {
    let o = a.octets();
    o[0] == 0 || o[0] == 127 || o[0] == 10 || (o[0] == 172 && (16..=31).contains(&o[1])) || (o[0] == 192 && o[1] == 168) || (o[0] == 169 && o[1] == 254) || a.is_broadcast()
}

fn private_v6(a: Ipv6Addr) -> bool {
    let s = a.segments();
    if a.is_loopback() || a.is_unspecified() || (s[0] & 0xfe00) == 0xfc00 || (s[0] & 0xffc0) == 0xfe80 {
        return true;
    }
    // IPv4-mapped (::ffff:a.b.c.d), IPv4-compatible (::a.b.c.d) and NAT64 (64:ff9b::a.b.c.d).
    let embeds_v4 = s[..5] == [0, 0, 0, 0, 0] && (s[5] == 0xffff || s[5] == 0) || s[..6] == [0x64, 0xff9b, 0, 0, 0, 0];
    embeds_v4 && private_v4(Ipv4Addr::new((s[6] >> 8) as u8, s[6] as u8, (s[7] >> 8) as u8, s[7] as u8))
}

/// IPv4 literal the way browsers and `inet_aton` read it: 1–4 dot-separated
/// numbers, each decimal, `0x` hex or `0`-prefixed octal, the last one filling
/// the remaining bytes. `None` for anything that is a host name.
fn parse_ipv4_loose(h: &str) -> Option<Ipv4Addr> {
    let parts: Vec<&str> = h.split('.').collect();
    if parts.len() > 4 {
        return None;
    }
    let mut nums = Vec::with_capacity(4);
    for p in &parts {
        let (digits, radix) = match p.strip_prefix("0x") {
            Some(x) => (x, 16),
            None if p.len() > 1 && p.starts_with('0') => (&p[1..], 8),
            None => (*p, 10),
        };
        if p.is_empty() || !digits.chars().all(|c| c.is_digit(radix)) {
            return None;
        }
        nums.push(if digits.is_empty() { 0 } else { u64::from_str_radix(digits, radix).ok()? });
    }
    let last = nums.pop()?;
    if nums.iter().any(|n| *n > 255) || last >= 256u64.pow(4 - nums.len() as u32) {
        return None;
    }
    let mut v = last as u32;
    for (i, n) in nums.iter().enumerate() {
        v |= (*n as u32) << (8 * (3 - i));
    }
    Some(Ipv4Addr::from(v))
}

/// Where the relay sends traffic.
#[derive(Debug, Clone, PartialEq)]
pub enum Upstream {
    /// Straight to the destination (no proxy).
    Direct,
    /// Through an upstream proxy (credentials added by the relay).
    Proxy(ProxyConfig),
    /// Refuse everything (used while no safe route is available).
    Blocked,
}

impl Upstream {
    pub fn label(&self) -> String {
        match self {
            Upstream::Direct => "direct".into(),
            Upstream::Proxy(p) => p.display_redacted(),
            Upstream::Blocked => "blocked".into(),
        }
    }
}

impl From<Option<ProxyConfig>> for Upstream {
    fn from(p: Option<ProxyConfig>) -> Self {
        p.map(Upstream::Proxy).unwrap_or(Upstream::Direct)
    }
}

struct Route {
    upstream: RwLock<Upstream>,
    /// Bumped on every swap; connections watching it close themselves.
    generation: watch::Sender<u64>,
}

/// A running relay. Dropping it (or calling [`Bridge::stop`]) shuts it down
/// and tears down every connection it carries.
pub struct Bridge {
    addr: SocketAddr,
    shutdown: watch::Sender<bool>,
    pub stats: Arc<BridgeStats>,
    route: Arc<Route>,
}

impl std::fmt::Debug for Bridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Bridge").field("addr", &self.addr).field("upstream", &self.upstream_label()).finish()
    }
}

impl Bridge {
    /// Bind `127.0.0.1:0` and start relaying to `upstream` (`None` = direct)
    /// with the default (strict) [`RelayOptions`].
    /// Must be called from within a Tokio runtime.
    pub async fn start(upstream: Option<ProxyConfig>) -> io::Result<Bridge> {
        Bridge::start_with(upstream, RelayOptions::default()).await
    }

    pub async fn start_with(upstream: Option<ProxyConfig>, opts: RelayOptions) -> io::Result<Bridge> {
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).await?;
        let addr = listener.local_addr()?;
        let (tx, rx) = watch::channel(false);
        let stats = Arc::new(BridgeStats::default());
        // The relay never connects to itself.
        stats.protected_ports.write().unwrap().push(addr.port());
        let upstream: Upstream = upstream.into();
        log::info!("proxy relay listening on {addr} -> {}", upstream.label());
        let (gen_tx, gen_rx) = watch::channel(0u64);
        let route = Arc::new(Route { upstream: RwLock::new(upstream), generation: gen_tx });
        let shared = route.clone();

        let st = stats.clone();
        tokio::spawn(async move {
            let mut rx_accept = rx.clone();
            loop {
                tokio::select! {
                    _ = rx_accept.changed() => break,
                    res = listener.accept() => match res {
                        Ok((sock, peer)) => {
                            if !peer.ip().is_loopback() {
                                continue;
                            }
                            let _ = sock.set_nodelay(true);
                            // Snapshot the route: this connection lives and dies with it.
                            let up = shared.upstream.read().unwrap().clone();
                            let st = st.clone();
                            let mut rx_conn = rx.clone();
                            let mut rx_gen = gen_rx.clone();
                            rx_gen.borrow_and_update();
                            st.connections.fetch_add(1, Ordering::Relaxed);
                            st.active.fetch_add(1, Ordering::Relaxed);
                            tokio::spawn(async move {
                                tokio::select! {
                                    _ = rx_conn.changed() => {}
                                    _ = rx_gen.changed() => {}
                                    r = handle_client(sock, up, st.clone(), opts) => {
                                        if let Err(e) = r {
                                            st.failures.fetch_add(1, Ordering::Relaxed);
                                            log::debug!("relay connection error: {e}");
                                        }
                                    }
                                }
                                st.active.fetch_sub(1, Ordering::Relaxed);
                            });
                        }
                        Err(e) => {
                            log::warn!("relay accept error: {e}");
                            tokio::time::sleep(Duration::from_millis(50)).await;
                        }
                    }
                }
            }
            log::info!("proxy relay {addr} stopped");
        });

        Ok(Bridge { addr, shutdown: tx, stats, route })
    }

    /// Switch the route live. Existing connections are closed so no traffic
    /// keeps using the previous exit.
    pub fn set_upstream(&self, upstream: Upstream) {
        log::info!("proxy relay {} -> {}", self.addr, upstream.label());
        *self.route.upstream.write().unwrap() = upstream;
        self.route.generation.send_modify(|g| *g += 1);
    }

    pub fn upstream(&self) -> Upstream {
        self.route.upstream.read().unwrap().clone()
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn port(&self) -> u16 {
        self.addr.port()
    }

    /// Never relay to this loopback port, on any route (direct included).
    /// Used for MeSaved's own control API so no page can reach it through
    /// the relay.
    pub fn protect_loopback_port(&self, port: u16) {
        let mut ports = self.stats.protected_ports.write().unwrap();
        if !ports.contains(&port) {
            ports.push(port);
        }
    }

    pub fn upstream_label(&self) -> String {
        self.upstream().label()
    }

    pub fn stop(&self) {
        let _ = self.shutdown.send(true);
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.stop();
    }
}

// ---------------------------------------------------------------------------
// Client side (Chromium -> relay)
// ---------------------------------------------------------------------------

struct RequestHead {
    method: String,
    target: String,
    version: String,
    headers: Vec<(String, String)>,
}

/// Read an HTTP message head (up to and including CRLFCRLF). Returns the
/// head bytes and any extra bytes already read past it.
async fn read_head<R: AsyncRead + Unpin>(r: &mut R) -> io::Result<(Vec<u8>, Vec<u8>)> {
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    loop {
        let n = r.read(&mut chunk).await?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "connection closed before request head"));
        }
        let start = buf.len().saturating_sub(3);
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = find_crlfcrlf(&buf[start..]) {
            let end = start + pos + 4;
            let rest = buf.split_off(end);
            return Ok((buf, rest));
        }
        if buf.len() > MAX_HEAD {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "request head too large"));
        }
    }
}

fn find_crlfcrlf(b: &[u8]) -> Option<usize> {
    b.windows(4).position(|w| w == b"\r\n\r\n")
}

fn parse_request_head(head: &[u8]) -> io::Result<RequestHead> {
    let text = std::str::from_utf8(head).map_err(|_| bad("request head is not UTF-8"))?;
    let mut lines = text.split("\r\n");
    let first = lines.next().ok_or_else(|| bad("empty request"))?;
    let mut parts = first.split(' ');
    let method = parts.next().filter(|s| !s.is_empty()).ok_or_else(|| bad("missing method"))?.to_string();
    let target = parts.next().filter(|s| !s.is_empty()).ok_or_else(|| bad("missing request target"))?.to_string();
    let version = parts.next().unwrap_or("HTTP/1.1").to_string();
    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if let Some(i) = line.find(':') {
            headers.push((line[..i].trim().to_string(), line[i + 1..].trim().to_string()));
        }
    }
    Ok(RequestHead { method, target, version, headers })
}

fn bad(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.to_string())
}

/// Split `host:port` / `[v6]:port` with a default port.
pub fn split_authority(auth: &str, default_port: u16) -> io::Result<(String, u16)> {
    if let Some(rest) = auth.strip_prefix('[') {
        let end = rest.find(']').ok_or_else(|| bad("bad IPv6 authority"))?;
        let host = rest[..end].to_string();
        let port = match rest[end + 1..].strip_prefix(':') {
            Some(p) => p.parse().map_err(|_| bad("bad port"))?,
            None => default_port,
        };
        return Ok((host, port));
    }
    match auth.rfind(':') {
        Some(i) => Ok((auth[..i].to_string(), auth[i + 1..].parse().map_err(|_| bad("bad port"))?)),
        None => Ok((auth.to_string(), default_port)),
    }
}

/// Split `http://host[:port]/path?q` into (host, port, origin-form path).
fn split_absolute_http(url: &str) -> io::Result<(String, u16, String)> {
    let rest = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("HTTP://"))
        .ok_or_else(|| bad("only absolute http:// URLs are accepted for plain requests"))?;
    let (auth, path) = match rest.find(['/', '?']) {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let auth = auth.rsplit('@').next().unwrap_or(auth);
    let (host, port) = split_authority(auth, 80)?;
    let path = if path.starts_with('?') { format!("/{path}") } else { path.to_string() };
    Ok((host, port, path))
}

const FORBIDDEN: &[u8] = b"HTTP/1.1 403 Forbidden\r\nX-MeSaved-Blocked: private-destination\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

/// Shown when someone opens a local address in a tab while a proxy is active
/// (plain HTTP only: browsers do not display the body of a refused CONNECT).
const FORBIDDEN_PAGE_BODY: &str = "<!doctype html><meta charset=\"utf-8\"><title>Blocked by MeSaved</title>\
<body style=\"font:15px system-ui,sans-serif;background:#1c1b22;color:#fbfbfe;margin:12vh auto;max-width:34em;padding:0 1.5em\">\
<h1 style=\"font-size:1.35em\">MeSaved blocked this address</h1>\
<p>This computer and its local network are not reachable while a proxy is active: pages must not be able to probe them.</p>\
<p>Turn the proxy off to open local addresses.</p></body>";

fn forbidden_page() -> Vec<u8> {
    format!(
        "HTTP/1.1 403 Forbidden\r\nX-MeSaved-Blocked: private-destination\r\nContent-Type: text/html; charset=utf-8\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        FORBIDDEN_PAGE_BODY.len(),
        FORBIDDEN_PAGE_BODY
    )
    .into_bytes()
}

/// The private-network guard (only while an upstream proxy carries the
/// traffic) plus MeSaved's own loopback ports (on every route).
fn refuses(opts: RelayOptions, proxied: bool, host: &str, port: u16, stats: &BridgeStats) -> bool {
    let own_port = is_loopback_destination(host) && stats.protected_ports.read().unwrap().contains(&port);
    let refuse = own_port || (proxied && opts.block_private_destinations && is_private_destination(host));
    if refuse {
        stats.blocked.fetch_add(1, Ordering::Relaxed);
        log::debug!("relay refused a local destination: {host}:{port}");
    }
    refuse
}

async fn handle_client(mut client: TcpStream, route: Upstream, stats: Arc<BridgeStats>, opts: RelayOptions) -> io::Result<()> {
    // SOCKS5 greeting starts with 0x05; HTTP methods are ASCII letters.
    let mut first = [0u8; 1];
    let n = tokio::time::timeout(HEAD_TIMEOUT, client.peek(&mut first))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "timed out waiting for the first byte"))??;
    if n == 1 && first[0] == 0x05 {
        return handle_socks5_client(client, route, &stats, opts).await;
    }
    let upstream: Option<ProxyConfig> = match route {
        Upstream::Direct => None,
        Upstream::Proxy(p) => Some(p),
        Upstream::Blocked => {
            let _ = client.write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
            return Ok(());
        }
    };
    let (head, rest) = tokio::time::timeout(HEAD_TIMEOUT, read_head(&mut client))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "timed out reading request head"))??;
    let req = parse_request_head(&head)?;

    if req.method.eq_ignore_ascii_case("CONNECT") {
        let (host, port) = split_authority(&req.target, 443)?;
        if refuses(opts, upstream.is_some(), &host, port, &stats) {
            let _ = client.write_all(FORBIDDEN).await;
            return Ok(());
        }
        let mut remote = match tokio::time::timeout(opts.connect_timeout, open_tunnel(upstream.as_ref(), &host, port)).await {
            Ok(Ok(s)) => s,
            Ok(Err(e)) => {
                let _ = client.write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                return Err(e);
            }
            Err(_) => {
                let _ = client.write_all(b"HTTP/1.1 504 Gateway Timeout\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                return Err(io::Error::new(io::ErrorKind::TimedOut, format!("tunnel to {host}:{port} timed out")));
            }
        };
        client.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n").await?;
        if !rest.is_empty() {
            remote.write_all(&rest).await?;
        }
        pipe(client, remote, &stats).await
    } else {
        forward_plain_http(client, req, rest, upstream.as_ref(), &stats, opts).await
    }
}

/// Browser-facing SOCKS5 (RFC 1928, no authentication, CONNECT only). The
/// destination is passed on as a hostname whenever the browser sent one, so
/// DNS still happens at the upstream proxy.
async fn handle_socks5_client(mut client: TcpStream, route: Upstream, stats: &BridgeStats, opts: RelayOptions) -> io::Result<()> {
    let mut hdr = [0u8; 2];
    client.read_exact(&mut hdr).await?;
    let mut methods = vec![0u8; hdr[1] as usize];
    client.read_exact(&mut methods).await?;
    if !methods.contains(&0x00) {
        client.write_all(&[0x05, 0xff]).await?;
        return Err(bad("SOCKS5 client offers no 'no authentication' method"));
    }
    client.write_all(&[0x05, 0x00]).await?;
    let mut req = [0u8; 4];
    client.read_exact(&mut req).await?;
    let host = match req[3] {
        0x01 => {
            let mut a = [0u8; 4];
            client.read_exact(&mut a).await?;
            Ipv4Addr::from(a).to_string()
        }
        0x03 => {
            let mut len = [0u8; 1];
            client.read_exact(&mut len).await?;
            let mut name = vec![0u8; len[0] as usize];
            client.read_exact(&mut name).await?;
            String::from_utf8(name).map_err(|_| bad("SOCKS5 hostname is not UTF-8"))?
        }
        0x04 => {
            let mut a = [0u8; 16];
            client.read_exact(&mut a).await?;
            std::net::Ipv6Addr::from(a).to_string()
        }
        _ => {
            client.write_all(&[0x05, 0x08, 0x00, 0x01, 0, 0, 0, 0, 0, 0]).await?;
            return Err(bad("SOCKS5 address type not supported"));
        }
    };
    let mut port = [0u8; 2];
    client.read_exact(&mut port).await?;
    let port = u16::from_be_bytes(port);
    let reply = |code: u8| [0x05, code, 0x00, 0x01, 0, 0, 0, 0, 0, 0];
    if req[0] != 0x05 || req[1] != 0x01 {
        client.write_all(&reply(0x07)).await?; // command not supported (no BIND / UDP)
        return Err(bad("SOCKS5 command not supported"));
    }
    let upstream = match route {
        Upstream::Direct => None,
        Upstream::Proxy(p) => Some(p),
        Upstream::Blocked => {
            client.write_all(&reply(0x02)).await?; // connection not allowed by ruleset
            return Ok(());
        }
    };
    if refuses(opts, upstream.is_some(), &host, port, stats) {
        client.write_all(&reply(0x02)).await?; // connection not allowed by ruleset
        return Ok(());
    }
    let remote = match tokio::time::timeout(opts.connect_timeout, open_tunnel(upstream.as_ref(), &host, port)).await {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => {
            client.write_all(&reply(0x05)).await?;
            return Err(e);
        }
        Err(_) => {
            client.write_all(&reply(0x04)).await?;
            return Err(io::Error::new(io::ErrorKind::TimedOut, format!("tunnel to {host}:{port} timed out")));
        }
    };
    client.write_all(&reply(0x00)).await?;
    pipe(client, remote, stats).await
}

const HOP_BY_HOP: [&str; 8] = [
    "connection",
    "proxy-connection",
    "keep-alive",
    "proxy-authorization",
    "proxy-authenticate",
    "te",
    "trailer",
    "upgrade",
];

async fn forward_plain_http(
    mut client: TcpStream,
    req: RequestHead,
    rest: Vec<u8>,
    upstream: Option<&ProxyConfig>,
    stats: &BridgeStats,
    opts: RelayOptions,
) -> io::Result<()> {
    let (host, port, path) = match split_absolute_http(&req.target) {
        Ok(v) => v,
        Err(e) => {
            let _ = client
                .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await;
            return Err(e);
        }
    };

    if refuses(opts, upstream.is_some(), &host, port, stats) {
        let _ = client.write_all(&forbidden_page()).await;
        return Ok(());
    }

    // WebSocket upgrades over plain HTTP need the Upgrade/Connection headers.
    let is_upgrade = req.headers.iter().any(|(k, v)| k.eq_ignore_ascii_case("upgrade") && !v.is_empty());

    let via_http_proxy = matches!(upstream, Some(u) if u.kind != ProxyKind::Socks5);
    let mut out = String::with_capacity(1024);
    let target = if via_http_proxy { req.target.clone() } else { path };
    out.push_str(&format!("{} {} {}\r\n", req.method, target, req.version));
    let mut has_host = false;
    for (k, v) in &req.headers {
        let lk = k.to_ascii_lowercase();
        if HOP_BY_HOP.contains(&lk.as_str()) && !(is_upgrade && (lk == "upgrade" || lk == "connection")) {
            continue;
        }
        if lk == "host" {
            has_host = true;
        }
        out.push_str(&format!("{k}: {v}\r\n"));
    }
    if !has_host {
        out.push_str(&format!("Host: {}\r\n", format_host_port(&host, port).trim_end_matches(":80")));
    }
    if !is_upgrade {
        // One request per relay connection keeps message framing trivial and correct.
        out.push_str("Connection: close\r\n");
    }
    if let Some(u) = upstream.filter(|_| via_http_proxy) {
        if let Some(auth) = basic_auth(u) {
            out.push_str(&format!("Proxy-Authorization: {auth}\r\n"));
        }
    }
    out.push_str("\r\n");

    let connect = async {
        match upstream {
            Some(u) if via_http_proxy => connect_to_proxy(u).await,
            _ => open_tunnel(upstream, &host, port).await,
        }
    };
    let mut remote = match tokio::time::timeout(opts.connect_timeout, connect).await {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => {
            let _ = client.write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
            return Err(e);
        }
        Err(_) => {
            let _ = client.write_all(b"HTTP/1.1 504 Gateway Timeout\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
            return Err(io::Error::new(io::ErrorKind::TimedOut, "upstream connect timed out"));
        }
    };
    remote.write_all(out.as_bytes()).await?;
    if !rest.is_empty() {
        remote.write_all(&rest).await?;
    }
    pipe(client, remote, stats).await
}

async fn pipe(mut client: TcpStream, mut remote: BoxStream, stats: &BridgeStats) -> io::Result<()> {
    match tokio::io::copy_bidirectional(&mut client, &mut remote).await {
        Ok((up, down)) => {
            stats.bytes_up.fetch_add(up, Ordering::Relaxed);
            stats.bytes_down.fetch_add(down, Ordering::Relaxed);
            Ok(())
        }
        // Resets at the end of a session are normal browser behaviour.
        Err(e) if matches!(e.kind(), io::ErrorKind::ConnectionReset | io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionAborted) => Ok(()),
        Err(e) => Err(e),
    }
}

// ---------------------------------------------------------------------------
// Upstream side (relay -> proxy -> destination)
// ---------------------------------------------------------------------------

fn basic_auth(u: &ProxyConfig) -> Option<String> {
    let user = u.username.as_ref()?;
    let pass = u.password.as_deref().unwrap_or("");
    Some(format!("Basic {}", b64(format!("{user}:{pass}").as_bytes())))
}

/// Open a raw byte tunnel to `host:port` through `upstream`.
///
/// With an upstream this never touches the destination itself: the host name
/// travels to the proxy as text (SOCKS5 `ATYP = 0x03`, or the `CONNECT`
/// authority) and is resolved there. Any failure is returned to the caller;
/// there is no fallback to the `None` (direct) arm.
pub async fn open_tunnel(upstream: Option<&ProxyConfig>, host: &str, port: u16) -> io::Result<BoxStream> {
    match upstream {
        None => {
            let s = TcpStream::connect((host, port)).await?;
            let _ = s.set_nodelay(true);
            Ok(Box::new(s))
        }
        Some(u) if u.kind == ProxyKind::Socks5 => {
            let mut s = TcpStream::connect((u.host.as_str(), u.port)).await?;
            let _ = s.set_nodelay(true);
            socks5_handshake(&mut s, u, host, port).await?;
            Ok(Box::new(s))
        }
        Some(u) => {
            let mut s = connect_to_proxy(u).await?;
            http_connect(&mut s, u, host, port).await?;
            Ok(s)
        }
    }
}

/// TCP (and TLS for `https://`) connection to an HTTP-family proxy.
async fn connect_to_proxy(u: &ProxyConfig) -> io::Result<BoxStream> {
    let tcp = TcpStream::connect((u.host.as_str(), u.port)).await?;
    let _ = tcp.set_nodelay(true);
    if u.kind == ProxyKind::Https {
        let connector = tokio_rustls::TlsConnector::from(tls_config()?);
        let name = rustls::pki_types::ServerName::try_from(u.host.clone())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid proxy TLS server name"))?;
        let tls = connector.connect(name, tcp).await?;
        Ok(Box::new(tls))
    } else {
        Ok(Box::new(tcp))
    }
}

fn tls_config() -> io::Result<Arc<rustls::ClientConfig>> {
    static CFG: OnceLock<Result<Arc<rustls::ClientConfig>, String>> = OnceLock::new();
    CFG.get_or_init(|| {
        crate::install_crypto_provider();
        use rustls_platform_verifier::BuilderVerifierExt;
        rustls::ClientConfig::builder()
            .with_platform_verifier()
            .map(|b| Arc::new(b.with_no_client_auth()))
            .map_err(|e| e.to_string())
    })
    .clone()
    .map_err(io::Error::other)
}

async fn http_connect(s: &mut BoxStream, u: &ProxyConfig, host: &str, port: u16) -> io::Result<()> {
    let authority = format_host_port(host, port);
    let mut req = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\nProxy-Connection: Keep-Alive\r\n");
    if let Some(auth) = basic_auth(u) {
        req.push_str(&format!("Proxy-Authorization: {auth}\r\n"));
    }
    req.push_str("\r\n");
    s.write_all(req.as_bytes()).await?;
    s.flush().await?;

    // Read the response head byte-by-byte so no tunnel payload is consumed.
    let mut head = Vec::with_capacity(256);
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if s.read(&mut byte).await? == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "proxy closed connection during CONNECT"));
        }
        head.push(byte[0]);
        if head.len() > MAX_HEAD {
            return Err(bad("proxy CONNECT response too large"));
        }
    }
    let line = String::from_utf8_lossy(&head);
    let status = line.split_whitespace().nth(1).and_then(|c| c.parse::<u16>().ok()).unwrap_or(0);
    match status {
        200..=299 => Ok(()),
        407 => Err(io::Error::new(io::ErrorKind::PermissionDenied, "upstream proxy rejected credentials (407)")),
        _ => Err(io::Error::new(
            io::ErrorKind::ConnectionRefused,
            format!("upstream proxy CONNECT failed: {}", line.lines().next().unwrap_or("")),
        )),
    }
}

/// RFC 1928 / RFC 1929 client handshake. Hostnames are sent as ATYP=DOMAIN so
/// the proxy performs DNS resolution.
pub async fn socks5_handshake<S: AsyncRead + AsyncWrite + Unpin>(s: &mut S, u: &ProxyConfig, host: &str, port: u16) -> io::Result<()> {
    let auth = u.username.is_some();
    if auth {
        s.write_all(&[0x05, 0x02, 0x00, 0x02]).await?;
    } else {
        s.write_all(&[0x05, 0x01, 0x00]).await?;
    }
    let mut resp = [0u8; 2];
    s.read_exact(&mut resp).await?;
    if resp[0] != 0x05 {
        return Err(bad("upstream is not a SOCKS5 proxy"));
    }
    match resp[1] {
        0x00 => {}
        0x02 if auth => {
            let user = u.username.as_deref().unwrap_or("").as_bytes();
            let pass = u.password.as_deref().unwrap_or("").as_bytes();
            let mut msg = Vec::with_capacity(3 + user.len() + pass.len());
            msg.push(0x01);
            msg.push(user.len() as u8);
            msg.extend_from_slice(user);
            msg.push(pass.len() as u8);
            msg.extend_from_slice(pass);
            s.write_all(&msg).await?;
            let mut r = [0u8; 2];
            s.read_exact(&mut r).await?;
            if r[1] != 0x00 {
                return Err(io::Error::new(io::ErrorKind::PermissionDenied, "SOCKS5 proxy rejected credentials"));
            }
        }
        0x02 => return Err(io::Error::new(io::ErrorKind::PermissionDenied, "SOCKS5 proxy requires credentials")),
        _ => return Err(io::Error::new(io::ErrorKind::PermissionDenied, "SOCKS5 proxy offered no acceptable auth method")),
    }

    let mut req = vec![0x05, 0x01, 0x00];
    if let Ok(v4) = host.parse::<std::net::Ipv4Addr>() {
        req.push(0x01);
        req.extend_from_slice(&v4.octets());
    } else if let Ok(v6) = host.parse::<std::net::Ipv6Addr>() {
        req.push(0x04);
        req.extend_from_slice(&v6.octets());
    } else {
        let h = host.as_bytes();
        if h.len() > 255 {
            return Err(bad("hostname too long for SOCKS5"));
        }
        req.push(0x03);
        req.push(h.len() as u8);
        req.extend_from_slice(h);
    }
    req.extend_from_slice(&port.to_be_bytes());
    s.write_all(&req).await?;

    let mut rep = [0u8; 4];
    s.read_exact(&mut rep).await?;
    if rep[1] != 0x00 {
        let why = match rep[1] {
            0x01 => "general failure",
            0x02 => "connection not allowed by ruleset",
            0x03 => "network unreachable",
            0x04 => "host unreachable",
            0x05 => "connection refused",
            0x06 => "TTL expired",
            0x07 => "command not supported",
            0x08 => "address type not supported",
            _ => "unknown error",
        };
        return Err(io::Error::new(io::ErrorKind::ConnectionRefused, format!("SOCKS5 connect to {host}:{port} failed: {why}")));
    }
    let skip = match rep[3] {
        0x01 => 4,
        0x04 => 16,
        0x03 => {
            let mut l = [0u8; 1];
            s.read_exact(&mut l).await?;
            l[0] as usize
        }
        _ => return Err(bad("bad SOCKS5 reply address type")),
    } + 2;
    let mut sink = vec![0u8; skip];
    s.read_exact(&mut sink).await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Test fixtures (also used by `--self-test`): tiny origin + upstream proxies
// ---------------------------------------------------------------------------

pub mod fixtures {
    //! Minimal in-process servers used to verify the relay end-to-end
    //! without any network access.

    use super::*;

    /// HTTP origin answering every request with `200 OK` and body `body`.
    pub async fn origin_server(body: &'static str) -> io::Result<SocketAddr> {
        let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let addr = l.local_addr()?;
        tokio::spawn(async move {
            while let Ok((mut s, _)) = l.accept().await {
                tokio::spawn(async move {
                    if read_head(&mut s).await.is_ok() {
                        let resp = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body);
                        let _ = s.write_all(resp.as_bytes()).await;
                        let _ = s.shutdown().await;
                    }
                });
            }
        });
        Ok(addr)
    }

    /// SOCKS5 server requiring `user`/`pass`; records requested hostnames
    /// and always connects to `127.0.0.1:<requested port>`.
    pub async fn socks5_server(user: &'static str, pass: &'static str, seen: Arc<std::sync::Mutex<Vec<String>>>) -> io::Result<SocketAddr> {
        let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let addr = l.local_addr()?;
        tokio::spawn(async move {
            while let Ok((mut s, _)) = l.accept().await {
                let seen = seen.clone();
                tokio::spawn(async move {
                    let r: io::Result<()> = async {
                        let mut h = [0u8; 2];
                        s.read_exact(&mut h).await?;
                        let mut m = vec![0u8; h[1] as usize];
                        s.read_exact(&mut m).await?;
                        if !m.contains(&0x02) {
                            s.write_all(&[0x05, 0xff]).await?;
                            return Ok(());
                        }
                        s.write_all(&[0x05, 0x02]).await?;
                        let mut v = [0u8; 2];
                        s.read_exact(&mut v).await?;
                        let mut un = vec![0u8; v[1] as usize];
                        s.read_exact(&mut un).await?;
                        let mut pl = [0u8; 1];
                        s.read_exact(&mut pl).await?;
                        let mut pw = vec![0u8; pl[0] as usize];
                        s.read_exact(&mut pw).await?;
                        if un != user.as_bytes() || pw != pass.as_bytes() {
                            s.write_all(&[0x01, 0x01]).await?;
                            return Ok(());
                        }
                        s.write_all(&[0x01, 0x00]).await?;
                        let mut rq = [0u8; 4];
                        s.read_exact(&mut rq).await?;
                        let host = match rq[3] {
                            0x03 => {
                                let mut l = [0u8; 1];
                                s.read_exact(&mut l).await?;
                                let mut hb = vec![0u8; l[0] as usize];
                                s.read_exact(&mut hb).await?;
                                String::from_utf8_lossy(&hb).to_string()
                            }
                            0x01 => {
                                let mut b = [0u8; 4];
                                s.read_exact(&mut b).await?;
                                Ipv4Addr::from(b).to_string()
                            }
                            _ => return Ok(()),
                        };
                        let mut pb = [0u8; 2];
                        s.read_exact(&mut pb).await?;
                        let port = u16::from_be_bytes(pb);
                        seen.lock().unwrap().push(host);
                        let mut target = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await?;
                        s.write_all(&[0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, 0, 0]).await?;
                        let _ = tokio::io::copy_bidirectional(&mut s, &mut target).await;
                        Ok(())
                    }
                    .await;
                    let _ = r;
                });
            }
        });
        Ok(addr)
    }

    /// HTTP proxy requiring Basic `user:pass`; supports CONNECT and
    /// absolute-form requests, always connecting to `127.0.0.1:<port>`.
    pub async fn http_proxy_server(user: &'static str, pass: &'static str, seen: Arc<std::sync::Mutex<Vec<String>>>) -> io::Result<SocketAddr> {
        let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let addr = l.local_addr()?;
        let expected = format!("Basic {}", b64(format!("{user}:{pass}").as_bytes()));
        tokio::spawn(async move {
            while let Ok((mut s, _)) = l.accept().await {
                let seen = seen.clone();
                let expected = expected.clone();
                tokio::spawn(async move {
                    let r: io::Result<()> = async {
                        let (head, rest) = read_head(&mut s).await?;
                        let req = parse_request_head(&head)?;
                        let ok = req.headers.iter().any(|(k, v)| k.eq_ignore_ascii_case("proxy-authorization") && *v == expected);
                        if !ok {
                            s.write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\nContent-Length: 0\r\n\r\n").await?;
                            return Ok(());
                        }
                        if req.method == "CONNECT" {
                            let (host, port) = split_authority(&req.target, 443)?;
                            seen.lock().unwrap().push(format!("CONNECT {host}"));
                            let mut t = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await?;
                            s.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n").await?;
                            let _ = tokio::io::copy_bidirectional(&mut s, &mut t).await;
                        } else {
                            let (host, port, path) = split_absolute_http(&req.target)?;
                            seen.lock().unwrap().push(format!("{} {host}", req.method));
                            let mut t = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await?;
                            let mut out = format!("{} {} {}\r\n", req.method, path, req.version);
                            for (k, v) in &req.headers {
                                if !k.eq_ignore_ascii_case("proxy-authorization") {
                                    out.push_str(&format!("{k}: {v}\r\n"));
                                }
                            }
                            out.push_str("\r\n");
                            t.write_all(out.as_bytes()).await?;
                            t.write_all(&rest).await?;
                            let _ = tokio::io::copy_bidirectional(&mut s, &mut t).await;
                        }
                        Ok(())
                    }
                    .await;
                    let _ = r;
                });
            }
        });
        Ok(addr)
    }

    /// Send a plain absolute-form GET through the relay and return the body.
    pub async fn get_via_relay(relay: SocketAddr, host: &str, port: u16) -> io::Result<String> {
        let mut s = TcpStream::connect(relay).await?;
        let req = format!("GET http://{host}:{port}/probe HTTP/1.1\r\nHost: {host}:{port}\r\nProxy-Connection: keep-alive\r\n\r\n");
        s.write_all(req.as_bytes()).await?;
        let mut resp = Vec::new();
        s.read_to_end(&mut resp).await?;
        body_of(&resp)
    }

    /// Open a CONNECT tunnel through the relay, then issue a GET inside it.
    pub async fn connect_via_relay(relay: SocketAddr, host: &str, port: u16) -> io::Result<String> {
        let mut s = TcpStream::connect(relay).await?;
        s.write_all(format!("CONNECT {host}:{port} HTTP/1.1\r\nHost: {host}:{port}\r\n\r\n").as_bytes()).await?;
        let (head, rest) = read_head(&mut s).await?;
        if !head.starts_with(b"HTTP/1.1 200") {
            return Err(io::Error::other(format!("CONNECT failed: {}", String::from_utf8_lossy(&head))));
        }
        s.write_all(format!("GET /tunnel HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n").as_bytes()).await?;
        let mut resp = rest;
        s.read_to_end(&mut resp).await?;
        body_of(&resp)
    }

    fn body_of(resp: &[u8]) -> io::Result<String> {
        let pos = find_crlfcrlf(resp).ok_or_else(|| io::Error::other("no HTTP response"))?;
        let head = String::from_utf8_lossy(&resp[..pos]);
        if !head.starts_with("HTTP/1.1 200") && !head.starts_with("HTTP/1.0 200") {
            return Err(io::Error::other(format!("unexpected response: {}", head.lines().next().unwrap_or(""))));
        }
        Ok(String::from_utf8_lossy(&resp[pos + 4..]).to_string())
    }

    /// Speak SOCKS5 to the relay (as Firefox does), then GET inside the tunnel.
    pub async fn socks5_via_relay(relay: SocketAddr, host: &str, port: u16) -> io::Result<String> {
        let mut s = TcpStream::connect(relay).await?;
        s.write_all(&[0x05, 0x01, 0x00]).await?;
        let mut m = [0u8; 2];
        s.read_exact(&mut m).await?;
        if m != [0x05, 0x00] {
            return Err(io::Error::other("relay refused SOCKS5 no-auth"));
        }
        let mut req = vec![0x05, 0x01, 0x00, 0x03, host.len() as u8];
        req.extend_from_slice(host.as_bytes());
        req.extend_from_slice(&port.to_be_bytes());
        s.write_all(&req).await?;
        let mut rep = [0u8; 10];
        s.read_exact(&mut rep).await?;
        if rep[1] != 0x00 {
            return Err(io::Error::other(format!("SOCKS5 connect refused by relay (code {})", rep[1])));
        }
        s.write_all(format!("GET /socks HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n").as_bytes()).await?;
        let mut resp = Vec::new();
        s.read_to_end(&mut resp).await?;
        body_of(&resp)
    }

    /// Hot-swap verification: one relay, upstream switched live between a
    /// SOCKS5 proxy, an HTTP proxy, the kill switch and direct, while a
    /// long-lived tunnel opened through the first route gets cut on the swap.
    pub async fn verify_hot_swap() -> io::Result<Vec<String>> {
        let mut report = Vec::new();
        let origin = origin_server("mesaved-ok").await?;
        let host = "swap.mesaved.test";
        let seen_a = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_b = Arc::new(std::sync::Mutex::new(Vec::new()));
        let a = socks5_server("ua", "pa", seen_a.clone()).await?;
        let b = http_proxy_server("ub", "pb", seen_b.clone()).await?;
        let up_a = ProxyConfig::parse(&format!("socks5://ua:pa@127.0.0.1:{}", a.port()), ProxyKind::Socks5).map_err(io::Error::other)?;
        let up_b = ProxyConfig::parse(&format!("127.0.0.1:{}:ub:pb", b.port()), ProxyKind::Http).map_err(io::Error::other)?;

        let relay = Bridge::start(Some(up_a)).await?;
        let addr = relay.addr();
        expect(&connect_via_relay(addr, host, origin.port()).await?, "mesaved-ok", "route A")?;
        expect(&socks5_via_relay(addr, host, origin.port()).await?, "mesaved-ok", "route A via SOCKS5 front end")?;
        if seen_a.lock().unwrap().len() != 2 || !seen_b.lock().unwrap().is_empty() {
            return Err(io::Error::other("traffic did not use upstream A"));
        }
        report.push(format!("relay {addr}: HTTP CONNECT and SOCKS5 front ends both reach upstream A (SOCKS5 + auth)"));

        // Keep a tunnel open through A, then swap to B: it must be closed.
        let mut held = TcpStream::connect(addr).await?;
        held.write_all(format!("CONNECT {host}:{} HTTP/1.1\r\n\r\n", origin.port()).as_bytes()).await?;
        let (head, _) = read_head(&mut held).await?;
        if !head.starts_with(b"HTTP/1.1 200") {
            return Err(io::Error::other("could not open the long-lived tunnel"));
        }
        relay.set_upstream(Upstream::Proxy(up_b));
        let mut byte = [0u8; 1];
        match tokio::time::timeout(Duration::from_secs(3), held.read(&mut byte)).await {
            Ok(Ok(0)) | Ok(Err(_)) => {}
            _ => return Err(io::Error::other("a tunnel through the old upstream survived the swap")),
        }
        expect(&connect_via_relay(addr, host, origin.port()).await?, "mesaved-ok", "route B")?;
        if seen_a.lock().unwrap().len() != 3 || seen_b.lock().unwrap().as_slice() != [format!("CONNECT {host}")] {
            return Err(io::Error::other("traffic did not move to upstream B after the swap"));
        }
        report.push("hot swap A -> B on the same port: old tunnel cut, new traffic via upstream B (HTTP + Basic auth)".into());

        relay.set_upstream(Upstream::Blocked);
        if connect_via_relay(addr, host, origin.port()).await.is_ok() || socks5_via_relay(addr, host, origin.port()).await.is_ok() {
            return Err(io::Error::other("kill switch let a connection through"));
        }
        if seen_b.lock().unwrap().len() != 1 {
            return Err(io::Error::other("kill switch still contacted the upstream"));
        }
        report.push("kill switch: relay refuses HTTP and SOCKS5 requests, nothing reaches any upstream".into());

        relay.set_upstream(Upstream::Direct);
        expect(&connect_via_relay(addr, "127.0.0.1", origin.port()).await?, "mesaved-ok", "direct after swap")?;
        report.push("swap to direct: same port keeps serving".into());
        relay.stop();
        Ok(report)
    }

    /// Full relay verification used by unit tests and `--self-test`:
    /// direct, SOCKS5-with-auth and HTTP-with-auth upstreams, both plain HTTP
    /// and CONNECT. Returns a list of human-readable check results.
    pub async fn verify_relay_end_to_end() -> io::Result<Vec<String>> {
        let mut report = Vec::new();
        let origin = origin_server("mesaved-ok").await?;
        let host = "geo-qa.mesaved.test";

        // 1. Direct relay (no upstream): bind + plain + CONNECT.
        let direct = Bridge::start(None).await?;
        if !direct.addr().ip().is_loopback() || direct.port() == 0 {
            return Err(io::Error::other("relay did not bind a loopback ephemeral port"));
        }
        let body = get_via_relay(direct.addr(), "127.0.0.1", origin.port()).await?;
        expect(&body, "mesaved-ok", "direct plain HTTP")?;
        let body = connect_via_relay(direct.addr(), "127.0.0.1", origin.port()).await?;
        expect(&body, "mesaved-ok", "direct CONNECT")?;
        report.push(format!("relay bound on {} (direct mode) — plain HTTP + CONNECT OK", direct.addr()));
        direct.stop();

        // 2. SOCKS5 upstream with username/password, remote DNS.
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let socks = socks5_server("qa-user", "p@ss:word", seen.clone()).await?;
        let up = ProxyConfig::parse(&format!("socks5://qa-user:p%40ss%3Aword@127.0.0.1:{}", socks.port()), ProxyKind::Socks5)
            .map_err(io::Error::other)?;
        let relay = Bridge::start(Some(up)).await?;
        expect(&get_via_relay(relay.addr(), host, origin.port()).await?, "mesaved-ok", "SOCKS5 plain HTTP")?;
        expect(&connect_via_relay(relay.addr(), host, origin.port()).await?, "mesaved-ok", "SOCKS5 CONNECT")?;
        if !seen.lock().unwrap().iter().all(|h| h == host) {
            return Err(io::Error::other("SOCKS5 upstream did not receive the hostname (local DNS leak)"));
        }
        report.push(format!("SOCKS5 upstream with auth via relay {} — hostname forwarded for remote DNS", relay.addr()));
        relay.stop();

        // 3. HTTP upstream with Basic auth.
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let hp = http_proxy_server("alice", "s3cret", seen.clone()).await?;
        let up = ProxyConfig::parse(&format!("127.0.0.1:{}:alice:s3cret", hp.port()), ProxyKind::Http).map_err(io::Error::other)?;
        let relay = Bridge::start(Some(up)).await?;
        expect(&get_via_relay(relay.addr(), host, origin.port()).await?, "mesaved-ok", "HTTP-proxy plain HTTP")?;
        expect(&connect_via_relay(relay.addr(), host, origin.port()).await?, "mesaved-ok", "HTTP-proxy CONNECT")?;
        let seen = seen.lock().unwrap().clone();
        if seen != vec![format!("GET {host}"), format!("CONNECT {host}")] {
            return Err(io::Error::other(format!("unexpected upstream HTTP proxy log: {seen:?}")));
        }
        report.push(format!("HTTP upstream with Basic auth via relay {} — CONNECT + absolute-form OK", relay.addr()));
        relay.stop();

        // 4. Wrong credentials must surface as a gateway error, never a prompt.
        let bad_up = ProxyConfig::parse(&format!("127.0.0.1:{}:alice:wrong", hp.port()), ProxyKind::Http).map_err(io::Error::other)?;
        let relay = Bridge::start(Some(bad_up)).await?;
        if connect_via_relay(relay.addr(), host, origin.port()).await.is_ok() {
            return Err(io::Error::other("relay accepted a tunnel with wrong upstream credentials"));
        }
        report.push("wrong upstream credentials -> 502 to browser (no auth prompt)".into());
        relay.stop();
        Ok(report)
    }

    /// Origin that counts every TCP connection it accepts. It answers a
    /// request like [`origin_server`]; a connection that sends nothing is
    /// simply held open.
    pub async fn counting_origin(body: &'static str) -> io::Result<(SocketAddr, Arc<AtomicU64>)> {
        let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let addr = l.local_addr()?;
        let hits = Arc::new(AtomicU64::new(0));
        let counter = hits.clone();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = l.accept().await {
                counter.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    if read_head(&mut s).await.is_ok() {
                        let resp = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body);
                        let _ = s.write_all(resp.as_bytes()).await;
                        let _ = s.shutdown().await;
                    }
                });
            }
        });
        Ok((addr, hits))
    }

    /// An upstream proxy that can be switched off mid-session.
    pub struct StoppableProxy {
        pub addr: SocketAddr,
        stop: watch::Sender<bool>,
    }

    impl StoppableProxy {
        /// Stop listening and cut every connection it carries.
        pub fn stop(&self) {
            let _ = self.stop.send(true);
        }
    }

    /// SOCKS5 upstream without authentication (domain and IPv4 requests),
    /// always connecting to `127.0.0.1:<requested port>`, that dies on
    /// [`StoppableProxy::stop`].
    pub async fn stoppable_socks5_server() -> io::Result<StoppableProxy> {
        let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let addr = l.local_addr()?;
        let (stop, rx) = watch::channel(false);
        tokio::spawn(async move {
            let mut rx_accept = rx.clone();
            loop {
                let mut s = tokio::select! {
                    _ = rx_accept.changed() => break,
                    r = l.accept() => match r { Ok((s, _)) => s, Err(_) => break },
                };
                let mut rx_conn = rx.clone();
                tokio::spawn(async move {
                    let serve = async {
                        let mut h = [0u8; 2];
                        s.read_exact(&mut h).await?;
                        let mut m = vec![0u8; h[1] as usize];
                        s.read_exact(&mut m).await?;
                        s.write_all(&[0x05, 0x00]).await?;
                        let mut rq = [0u8; 4];
                        s.read_exact(&mut rq).await?;
                        let skip = match rq[3] {
                            0x03 => {
                                let mut n = [0u8; 1];
                                s.read_exact(&mut n).await?;
                                n[0] as usize
                            }
                            0x01 => 4,
                            _ => return Ok(()),
                        };
                        let mut name = vec![0u8; skip];
                        s.read_exact(&mut name).await?;
                        let mut pb = [0u8; 2];
                        s.read_exact(&mut pb).await?;
                        let mut target = TcpStream::connect((Ipv4Addr::LOCALHOST, u16::from_be_bytes(pb))).await?;
                        s.write_all(&[0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, 0, 0]).await?;
                        let _ = tokio::io::copy_bidirectional(&mut s, &mut target).await;
                        io::Result::Ok(())
                    };
                    tokio::select! {
                        _ = rx_conn.changed() => {}
                        _ = serve => {}
                    }
                });
            }
        });
        Ok(StoppableProxy { addr, stop })
    }

    /// A port nothing listens on (bound once, then released).
    pub async fn dead_port() -> io::Result<u16> {
        Ok(TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?.local_addr()?.port())
    }

    /// An "upstream" that accepts connections and then never says a word.
    pub async fn silent_server() -> io::Result<SocketAddr> {
        let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let addr = l.local_addr()?;
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((s, _)) = l.accept().await {
                held.push(s);
            }
        });
        Ok(addr)
    }

    /// Status code the relay answers to a raw HTTP proxy request line
    /// (`GET http://…` or `CONNECT host:port`). `0` = closed without answer.
    pub async fn http_status_via_relay(relay: SocketAddr, method: &str, target: &str) -> io::Result<u16> {
        let mut s = TcpStream::connect(relay).await?;
        s.write_all(format!("{method} {target} HTTP/1.1\r\nHost: {target}\r\n\r\n").as_bytes()).await?;
        let mut buf = Vec::new();
        let mut chunk = [0u8; 512];
        while find_crlfcrlf(&buf).is_none() {
            match s.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        }
        Ok(String::from_utf8_lossy(&buf).split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0))
    }

    /// Reply code the relay's SOCKS5 front end gives to a CONNECT request
    /// built from `address` (the raw `ATYP` byte and address bytes).
    pub async fn socks5_reply_via_relay(relay: SocketAddr, address: &[u8], port: u16) -> io::Result<u8> {
        let mut s = TcpStream::connect(relay).await?;
        s.write_all(&[0x05, 0x01, 0x00]).await?;
        let mut m = [0u8; 2];
        s.read_exact(&mut m).await?;
        let mut req = vec![0x05, 0x01, 0x00];
        req.extend_from_slice(address);
        req.extend_from_slice(&port.to_be_bytes());
        s.write_all(&req).await?;
        let mut rep = [0u8; 10];
        s.read_exact(&mut rep).await?;
        Ok(rep[1])
    }

    fn socks_domain(host: &str) -> Vec<u8> {
        let mut v = vec![0x03, host.len() as u8];
        v.extend_from_slice(host.as_bytes());
        v
    }

    fn check(ok: bool, what: impl FnOnce() -> String) -> io::Result<()> {
        if ok {
            Ok(())
        } else {
            Err(io::Error::other(what()))
        }
    }

    /// Kill-switch verification, used by the unit tests and both
    /// `--self-test`s. The destination is a counting server on this machine
    /// that a direct connection *would* reach (the private-network guard is
    /// switched off for these relays so that only fail-closed routing stands
    /// between the request and that server): whatever goes wrong with the
    /// upstream, the browser must get an error and the server must see
    /// nothing.
    pub async fn verify_fail_closed() -> io::Result<Vec<String>> {
        let mut report = Vec::new();
        let (origin, hits) = counting_origin("direct-target").await?;
        let seen = || hits.load(Ordering::SeqCst);
        let (ip, port) = ("127.0.0.1", origin.port());
        // The guard is off so that only fail-closed routing protects the target.
        // Windows reports a refused loopback connection only after about two
        // seconds of retries, so scenarios that expect "refused" (502) get a
        // generous deadline; the stalled scenario gets a short one (504).
        let open = RelayOptions { block_private_destinations: false, connect_timeout: Duration::from_secs(12) };
        let hasty = RelayOptions { connect_timeout: Duration::from_millis(700), ..open };
        let get = format!("http://{ip}:{port}/probe");
        let connect = format!("{ip}:{port}");
        let v4 = [0x01, 127, 0, 0, 1];

        // 1. Upstream unreachable, for each proxy type.
        for kind in ["socks5", "http", "https"] {
            let up = ProxyConfig::parse(&format!("{kind}://user:pass@127.0.0.1:{}", dead_port().await?), ProxyKind::Http).map_err(io::Error::other)?;
            let relay = Bridge::start_with(Some(up), open).await?;
            let codes = tokio::try_join!(
                http_status_via_relay(relay.addr(), "GET", &get),
                http_status_via_relay(relay.addr(), "CONNECT", &connect),
                socks5_reply_via_relay(relay.addr(), &v4, port),
            )?;
            check(codes == (502, 502, 0x05), || format!("dead {kind} upstream: expected 502/502/SOCKS5 0x05, got {codes:?}"))?;
            relay.stop();
        }
        check(seen() == 0, || format!("{} connection(s) reached the direct target while the upstream was unreachable", seen()))?;
        report.push("upstream unreachable (SOCKS5, HTTP, HTTPS): 502 / SOCKS5 failure on every front end, 0 connections to the direct target".into());

        // 2. Upstream accepts but never answers: bounded wait, then an error.
        let silent = silent_server().await?;
        let up = ProxyConfig::parse(&format!("socks5://{silent}"), ProxyKind::Socks5).map_err(io::Error::other)?;
        let relay = Bridge::start_with(Some(up), hasty).await?;
        let codes = tokio::try_join!(
            http_status_via_relay(relay.addr(), "GET", &get),
            http_status_via_relay(relay.addr(), "CONNECT", &connect),
            socks5_reply_via_relay(relay.addr(), &v4, port),
        )?;
        check(codes == (504, 504, 0x04), || format!("stalled upstream: expected 504/504/SOCKS5 0x04, got {codes:?}"))?;
        relay.stop();
        check(seen() == 0, || "a stalled upstream led to a direct connection".into())?;
        report.push("upstream stalls: 504 / SOCKS5 timeout after the connect deadline, 0 connections to the direct target".into());

        // 3. Upstream rejects the credentials.
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let socks = socks5_server("user", "right", log.clone()).await?;
        let http = http_proxy_server("user", "right", log.clone()).await?;
        for up in [format!("socks5://user:wrong@{socks}"), format!("http://user:wrong@{http}")] {
            let up = ProxyConfig::parse(&up, ProxyKind::Http).map_err(io::Error::other)?;
            let relay = Bridge::start_with(Some(up), open).await?;
            let codes = (http_status_via_relay(relay.addr(), "CONNECT", &connect).await?, socks5_reply_via_relay(relay.addr(), &v4, port).await?);
            check(codes == (502, 0x05), || format!("rejected credentials: expected 502/SOCKS5 0x05, got {codes:?}"))?;
            relay.stop();
        }
        check(seen() == 0 && log.lock().unwrap().is_empty(), || "rejected credentials still produced a connection".into())?;
        report.push("upstream rejects the credentials: 502 / SOCKS5 failure, 0 connections to the direct target".into());

        // 4. Upstream dies mid-session: the open tunnel is cut and nothing reconnects directly.
        let upstream = stoppable_socks5_server().await?;
        let up = ProxyConfig::parse(&format!("socks5://{}", upstream.addr), ProxyKind::Socks5).map_err(io::Error::other)?;
        let relay = Bridge::start_with(Some(up), open).await?;
        let mut held = TcpStream::connect(relay.addr()).await?;
        held.write_all(format!("CONNECT {connect} HTTP/1.1\r\n\r\n").as_bytes()).await?;
        let (head, _) = read_head(&mut held).await?;
        check(head.starts_with(b"HTTP/1.1 200") && seen() == 1, || "could not open a tunnel through the live upstream".into())?;
        upstream.stop();
        let mut byte = [0u8; 1];
        let cut = matches!(tokio::time::timeout(Duration::from_secs(3), held.read(&mut byte)).await, Ok(Ok(0)) | Ok(Err(_)));
        check(cut, || "a tunnel stayed open after its upstream died".into())?;
        tokio::time::sleep(Duration::from_millis(100)).await;
        let codes = tokio::try_join!(
            http_status_via_relay(relay.addr(), "GET", &get),
            http_status_via_relay(relay.addr(), "CONNECT", &connect),
            socks5_reply_via_relay(relay.addr(), &v4, port),
        )?;
        check(codes == (502, 502, 0x05), || format!("after the upstream died: expected 502/502/SOCKS5 0x05, got {codes:?}"))?;
        relay.stop();
        check(seen() == 1, || format!("{} extra connection(s) reached the direct target after the upstream died", seen() - 1))?;
        report.push("upstream dies mid-session: open tunnel cut, new requests get 502, no direct reconnect".into());
        Ok(report)
    }

    /// Hosts the private-network guard must refuse, as a browser would put
    /// them into a proxy request (IPv6 in brackets).
    pub const PRIVATE_HOSTS: [&str; 16] = [
        "127.0.0.1",
        "127.8.9.10",
        "localhost",
        "app.localhost",
        "192.168.1.1",
        "10.0.0.5",
        "172.16.0.1",
        "172.31.255.254",
        "169.254.169.254",
        "0.0.0.0",
        "2130706433",
        "0x7f.1",
        "[::1]",
        "[fe80::1]",
        "[fd12:3456::1]",
        "[::ffff:192.168.1.1]",
    ];

    /// Private-network guard verification: through a relay with a *working*
    /// upstream, every local destination is refused on all three front ends
    /// and the upstream never hears about it; public names keep working.
    pub async fn verify_private_guard() -> io::Result<Vec<String>> {
        let mut report = Vec::new();
        let (origin, hits) = counting_origin("mesaved-ok").await?;
        let port = origin.port();
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let socks = socks5_server("u", "p", log.clone()).await?;
        let up = ProxyConfig::parse(&format!("socks5://u:p@{socks}"), ProxyKind::Socks5).map_err(io::Error::other)?;
        let relay = Bridge::start(Some(up.clone())).await?;
        let addr = relay.addr();
        for host in PRIVATE_HOSTS {
            let bare = host.trim_start_matches('[').trim_end_matches(']');
            let codes = (
                http_status_via_relay(addr, "GET", &format!("http://{host}:{port}/probe")).await?,
                http_status_via_relay(addr, "CONNECT", &format!("{host}:{port}")).await?,
                socks5_reply_via_relay(addr, &socks_domain(bare), port).await?,
            );
            check(codes == (403, 403, 0x02), || format!("{host}: expected 403/403/SOCKS5 0x02, got {codes:?}"))?;
        }
        // Binary SOCKS5 address forms (what Firefox sends for IP literals).
        let v6_loopback = [&[0x04u8][..], &Ipv6Addr::LOCALHOST.octets()].concat();
        for raw in [vec![0x01, 127, 0, 0, 1], vec![0x01, 192, 168, 1, 1], vec![0x01, 10, 1, 2, 3], v6_loopback] {
            let code = socks5_reply_via_relay(addr, &raw, port).await?;
            check(code == 0x02, || format!("SOCKS5 address {raw:?}: expected reply 0x02, got {code:#04x}"))?;
        }
        check(hits.load(Ordering::SeqCst) == 0 && log.lock().unwrap().is_empty(), || {
            format!("a refused destination still reached the upstream ({:?}) or the target ({} hits)", log.lock().unwrap(), hits.load(Ordering::SeqCst))
        })?;
        let refused = relay.stats.blocked.load(Ordering::Relaxed);
        report.push(format!(
            "{} local destinations (loopback, RFC 1918, link-local, localhost, IPv6 and numeric spellings) refused with 403 / SOCKS5 0x02 on every front end; upstream never contacted ({refused} refusals)",
            PRIVATE_HOSTS.len() + 4
        ));

        // Public names are untouched, and the name itself goes upstream.
        let host = "shop.mesaved.test";
        expect(&get_via_relay(addr, host, port).await?, "mesaved-ok", "public name, plain HTTP")?;
        expect(&connect_via_relay(addr, host, port).await?, "mesaved-ok", "public name, CONNECT")?;
        expect(&socks5_via_relay(addr, host, port).await?, "mesaved-ok", "public name, SOCKS5")?;
        check(log.lock().unwrap().iter().all(|h| h == host) && log.lock().unwrap().len() == 3, || format!("upstream log: {:?}", log.lock().unwrap()))?;
        relay.stop();
        report.push("public host names pass and reach the SOCKS5 upstream as names (ATYP 0x03): resolved by the proxy, not here".into());

        // Without a proxy the relay behaves like the browser's own connection,
        // except for MeSaved's own ports: those are never a destination.
        let direct = Bridge::start(None).await?;
        expect(&get_via_relay(direct.addr(), "127.0.0.1", port).await?, "mesaved-ok", "direct mode, loopback")?;
        let (own, own_hits) = counting_origin("control-api").await?;
        direct.protect_loopback_port(own.port());
        for host in ["127.0.0.1", "localhost", "[::1]", "127.0.0.2", "0.0.0.0"] {
            for (method, target) in [("GET", format!("http://{host}:{}/api/state", own.port())), ("CONNECT", format!("{host}:{}", own.port()))] {
                let status = http_status_via_relay(direct.addr(), method, &target).await?;
                check(status == 403, || format!("direct mode: {method} {target} answered {status}, expected 403"))?;
            }
        }
        let code = socks5_reply_via_relay(direct.addr(), &[0x01, 127, 0, 0, 1], own.port()).await?;
        check(code == 0x02, || format!("direct mode: SOCKS5 to a protected port answered {code:#04x}"))?;
        let itself = http_status_via_relay(direct.addr(), "GET", &format!("http://127.0.0.1:{}/", direct.port())).await?;
        check(itself == 403, || format!("the relay agreed to connect to itself ({itself})"))?;
        check(own_hits.load(Ordering::SeqCst) == 0, || format!("a protected port was reached {} time(s)", own_hits.load(Ordering::SeqCst)))?;
        expect(&get_via_relay(direct.addr(), "127.0.0.1", port).await?, "mesaved-ok", "direct mode, another loopback port")?;
        direct.stop();
        report.push("MeSaved's own loopback ports (relay, control API) are refused on every route, direct included; other local servers stay reachable without a proxy".into());
        Ok(report)
    }

    fn expect(got: &str, want: &str, what: &str) -> io::Result<()> {
        if got == want {
            Ok(())
        } else {
            Err(io::Error::other(format!("{what}: expected body {want:?}, got {got:?}")))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn relay_binds_loopback_ephemeral_port() {
        let b = Bridge::start(None).await.unwrap();
        assert!(b.addr().ip().is_loopback());
        assert_ne!(b.port(), 0);
        // The port is really accepting connections.
        TcpStream::connect(b.addr()).await.unwrap();
        b.stop();
    }

    #[tokio::test]
    async fn two_relays_get_distinct_ports() {
        let a = Bridge::start(None).await.unwrap();
        let b = Bridge::start(None).await.unwrap();
        assert_ne!(a.port(), b.port());
    }

    #[tokio::test]
    async fn relay_stops_accepting_after_stop() {
        let b = Bridge::start(None).await.unwrap();
        let addr = b.addr();
        drop(b);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(TcpStream::connect(addr).await.is_err());
    }

    #[tokio::test]
    async fn relay_end_to_end_all_upstreams() {
        let report = fixtures::verify_relay_end_to_end().await.unwrap();
        assert_eq!(report.len(), 4);
    }

    #[tokio::test]
    async fn upstream_can_be_hot_swapped_and_blocked() {
        let report = fixtures::verify_hot_swap().await.unwrap();
        assert_eq!(report.len(), 4, "{report:?}");
    }

    #[tokio::test]
    async fn kill_switch_never_falls_back_to_direct() {
        let report = fixtures::verify_fail_closed().await.unwrap();
        assert_eq!(report.len(), 4, "{report:?}");
    }

    #[tokio::test]
    async fn local_network_probes_are_refused_while_proxied() {
        let report = fixtures::verify_private_guard().await.unwrap();
        assert_eq!(report.len(), 3, "{report:?}");
    }

    #[test]
    fn private_destination_classifier() {
        for host in fixtures::PRIVATE_HOSTS {
            assert!(is_private_destination(host), "{host} must be refused");
        }
        for host in ["LOCALHOST", "localhost.", "127.1", "017700000001", "0x7f000001", "10.255.255.255", "172.20.1.1", "169.254.0.1", "0.1.2.3", "255.255.255.255", "::", "::1", "fe80::1%eth0", "fc00::1", "febf::1", "::127.0.0.1", "64:ff9b::10.0.0.1", "0x", ""] {
            assert!(is_private_destination(host), "{host} must be refused");
        }
        for host in [
            "example.com", "shop.mesaved.test", "localhost.example.com", "notlocalhost", "10.example.com", "1.1.1.1", "8.8.8.8", "172.15.0.1", "172.32.0.1", "192.167.1.1", "192.169.1.1", "169.253.1.1", "126.255.255.255",
            "128.0.0.1", "11.0.0.1", "2001:4860:4860::8888", "[2606:4700::1111]", "::ffff:8.8.8.8", "64:ff9b::8.8.8.8", "fec0::1", "1.2.3.4.5", "1e3.net", "0xzz",
        ] {
            assert!(!is_private_destination(host), "{host} is public and must pass");
        }
    }

    /// The SOCKS5 request for a host name carries the name itself.
    #[tokio::test]
    async fn socks5_upstream_gets_the_host_name_not_an_address() {
        let (mut ours, mut theirs) = tokio::io::duplex(1024);
        let server = tokio::spawn(async move {
            let mut greeting = [0u8; 3];
            theirs.read_exact(&mut greeting).await.unwrap();
            theirs.write_all(&[0x05, 0x00]).await.unwrap();
            let mut head = [0u8; 5];
            theirs.read_exact(&mut head).await.unwrap();
            let mut rest = vec![0u8; head[4] as usize + 2];
            theirs.read_exact(&mut rest).await.unwrap();
            theirs.write_all(&[0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0]).await.unwrap();
            (head, rest)
        });
        let up = ProxyConfig::parse("socks5://proxy.example:1080", ProxyKind::Socks5).unwrap();
        socks5_handshake(&mut ours, &up, "store.example.com.tr", 443).await.unwrap();
        let (head, rest) = server.await.unwrap();
        assert_eq!(head, [0x05, 0x01, 0x00, 0x03, 20], "CONNECT with ATYP = DOMAIN");
        assert_eq!(&rest[..20], b"store.example.com.tr");
        assert_eq!(&rest[20..], &443u16.to_be_bytes());
    }

    #[tokio::test]
    async fn socks5_front_end_rejects_bind_and_udp() {
        let b = Bridge::start(None).await.unwrap();
        let mut s = TcpStream::connect(b.addr()).await.unwrap();
        s.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
        let mut m = [0u8; 2];
        s.read_exact(&mut m).await.unwrap();
        // UDP ASSOCIATE (0x03) to 1.2.3.4:53 must be refused: no UDP path may bypass the proxy.
        s.write_all(&[0x05, 0x03, 0x00, 0x01, 1, 2, 3, 4, 0, 53]).await.unwrap();
        let mut rep = [0u8; 10];
        s.read_exact(&mut rep).await.unwrap();
        assert_eq!(rep[1], 0x07);
    }

    #[test]
    fn authority_and_url_splitting() {
        assert_eq!(split_authority("example.com:443", 1).unwrap(), ("example.com".into(), 443));
        assert_eq!(split_authority("[::1]:8443", 1).unwrap(), ("::1".into(), 8443));
        assert_eq!(split_authority("example.com", 80).unwrap(), ("example.com".into(), 80));
        assert_eq!(split_absolute_http("http://a.b:8080/x?y=1").unwrap(), ("a.b".into(), 8080, "/x?y=1".into()));
        assert_eq!(split_absolute_http("http://a.b").unwrap(), ("a.b".into(), 80, "/".into()));
        assert_eq!(split_absolute_http("http://a.b?q").unwrap(), ("a.b".into(), 80, "/?q".into()));
        assert!(split_absolute_http("/relative").is_err());
    }

    #[test]
    fn basic_auth_header() {
        let u = ProxyConfig::parse("h:1:Aladdin:open sesame".replace(' ', "_").as_str(), ProxyKind::Http).unwrap();
        assert_eq!(basic_auth(&u).unwrap(), format!("Basic {}", b64(b"Aladdin:open_sesame")));
    }
}
