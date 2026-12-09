//! `MeSaved.exe --self-test`: headless verification of the packaged binary.
//!
//! Checks icon embedding, helper-extension generation, proxy parsing, launch
//! argument hygiene and proxy-relay startup (with in-process SOCKS5 / HTTP
//! upstreams, no internet needed). Prints a report to the parent console,
//! writes `MeSaved-Chromium-selftest.log` next to the executable (or the temp dir) and
//! returns the process exit code (0 = all passed).

use std::fmt::Write as _;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::browser::{self, BrowserKind, LaunchSpec, FORBIDDEN_SWITCHES};
use mesaved::config::{new_id, ProxyConfig, ProxyKind, RegionSettings};
use crate::helper_ext::{self, HelperConfig};

#[cfg(windows)]
fn attach_console() {
    use windows_sys::Win32::System::Console::{AttachConsole, ATTACH_PARENT_PROCESS};
    // SAFETY: harmless if already attached or no parent console exists.
    unsafe {
        AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

#[cfg(not(windows))]
fn attach_console() {}

struct Report {
    text: String,
    failures: usize,
}

impl Report {
    fn check(&mut self, name: &str, r: Result<String, String>) {
        let line = match r {
            Ok(detail) => format!("[PASS] {name}: {detail}"),
            Err(e) => {
                self.failures += 1;
                format!("[FAIL] {name}: {e}")
            }
        };
        println!("{line}");
        let _ = writeln!(self.text, "{line}");
    }
}

pub fn run() -> i32 {
    attach_console();
    let started = Instant::now();
    let mut rep = Report { text: String::new(), failures: 0 };
    let header = format!("MeSaved {} self-test ({} {})", env!("CARGO_PKG_VERSION"), std::env::consts::OS, std::env::consts::ARCH);
    println!("\n{header}\n{}", "=".repeat(header.len()));
    let _ = writeln!(rep.text, "{header}");

    // 1. Icon
    rep.check("icon embedding", mesaved::icon::verify_embedded());

    // 2. Helper extension
    rep.check("helper extension generation", check_helper());

    // 3. Proxy parsing
    rep.check("proxy string parsing", check_parsing());

    // 4. Launch arguments
    rep.check("clean launch arguments", check_args());

    // 5. Strict proxy-only egress: switches, profile settings, kill switch, local-network guard
    rep.check("strict egress switches", check_strict_args());
    rep.check("strict egress profile settings", check_strict_prefs());
    rep.check("kill switch (no direct fallback)", check_scenarios(mesaved::proxy::fixtures::verify_fail_closed));
    rep.check("local-network probe guard", check_scenarios(mesaved::proxy::fixtures::verify_private_guard));

    // 5. Relay
    rep.check("proxy relay startup & forwarding", check_relay());

    let summary = if rep.failures == 0 {
        format!("ALL CHECKS PASSED in {:.2}s", started.elapsed().as_secs_f32())
    } else {
        format!("{} CHECK(S) FAILED", rep.failures)
    };
    println!("{summary}\n");
    let _ = writeln!(rep.text, "{summary}");

    let log_dir = std::env::current_exe().ok().and_then(|e| e.parent().map(PathBuf::from)).unwrap_or_else(std::env::temp_dir);
    if std::fs::write(log_dir.join("MeSaved-Chromium-selftest.log"), &rep.text).is_err() {
        let _ = std::fs::write(std::env::temp_dir().join("MeSaved-Chromium-selftest.log"), &rep.text);
    }
    if rep.failures == 0 {
        0
    } else {
        1
    }
}

fn check_helper() -> Result<String, String> {
    let dir = std::env::temp_dir().join(format!("mesaved-selftest-{}", new_id())).join("helper");
    let cfg = HelperConfig::from_region(&RegionSettings {
        timezone: "Europe/Istanbul".into(),
        locale: "tr-TR".into(),
        latitude: 41.0082,
        longitude: 28.9784,
        accuracy: 60.0,
    });
    helper_ext::write(&dir, &cfg).map_err(|e| e.to_string())?;
    let result = helper_ext::verify_dir(&dir, &cfg);
    let files = std::fs::read_dir(&dir).map(|r| r.count()).unwrap_or(0);
    let _ = std::fs::remove_dir_all(dir.parent().unwrap_or(&dir));
    result.map(|_| format!("Manifest V3 with privacy permission, MAIN-world document_start script, WebRTC policy worker ({files} files)"))
}

fn check_parsing() -> Result<String, String> {
    let cases = [
        ("203.0.113.7:8080", ProxyKind::Http, "http://203.0.113.7:8080"),
        ("gate.example.net:1080:alice:pa:ss", ProxyKind::Socks5, "socks5://alice:pa%3Ass@gate.example.net:1080"),
        ("https://bob:pw@secure.example.org:8443", ProxyKind::Http, "https://bob:pw@secure.example.org:8443"),
    ];
    for (input, kind, want) in cases {
        let p = ProxyConfig::parse(input, kind).map_err(|e| format!("{input}: {e}"))?;
        if p.to_url() != want {
            return Err(format!("{input} parsed to {} (want {want})", p.to_url()));
        }
    }
    if ProxyConfig::parse("ftp://x:1", ProxyKind::Http).is_ok() {
        return Err("accepted unsupported scheme".into());
    }
    Ok("host:port, host:port:user:pass and scheme:// URLs".into())
}

fn check_args() -> Result<String, String> {
    let spec = LaunchSpec {
        exe: PathBuf::from("chrome.exe"),
        kind: BrowserKind::Portable,
        user_data_dir: PathBuf::from("profiles/selftest"),
        relay: Some("127.0.0.1:50000".parse().unwrap()),
        region: RegionSettings::default(),
        extension_dirs: vec![PathBuf::from("helper")],
        start_url: None,
    };
    let args = browser::build_args(&spec);
    for a in &args {
        if FORBIDDEN_SWITCHES.iter().any(|f| a.starts_with(f)) {
            return Err(format!("forbidden switch present: {a}"));
        }
    }
    for required in ["--host-resolver-rules=", "--force-webrtc-ip-handling-policy=disable_non_proxied_udp", "--proxy-server=http://127.0.0.1:", "--user-data-dir="] {
        if !args.iter().any(|a| a.starts_with(required)) {
            return Err(format!("missing {required}"));
        }
    }
    Ok(format!("{} args, no automation/remote-debugging switches, DNS + WebRTC leak flags present", args.len()))
}

fn check_strict_args() -> Result<String, String> {
    let relay = "127.0.0.1:50000".parse().unwrap();
    let mut verified = String::new();
    // Branded Chrome adds its own entry to --disable-features: both must hold.
    for kind in [BrowserKind::Portable, BrowserKind::Chrome] {
        let spec = LaunchSpec {
            exe: PathBuf::from("chrome.exe"),
            kind,
            user_data_dir: PathBuf::from("profiles/selftest"),
            relay: Some(relay),
            region: RegionSettings::default(),
            extension_dirs: vec![PathBuf::from("helper")],
            start_url: None,
        };
        verified = browser::verify_strict_egress_args(&browser::build_args(&spec), relay)?;
    }
    Ok(verified)
}

fn check_strict_prefs() -> Result<String, String> {
    let dir = std::env::temp_dir().join(format!("mesaved-selftest-{}", new_id()));
    let result = browser::prepare_profile(&dir, "self-test", &RegionSettings::default(), true, true)
        .map_err(|e| e.to_string())
        .and_then(|_| browser::verify_strict_egress_prefs(&dir));
    let _ = std::fs::remove_dir_all(&dir);
    result
}

/// Run one of the relay scenario suites from `mesaved::proxy::fixtures`.
fn check_scenarios<F, Fut>(suite: F) -> Result<String, String>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = std::io::Result<Vec<String>>>,
{
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().map_err(|e| e.to_string())?;
    let r = rt.block_on(async { tokio::time::timeout(Duration::from_secs(40), suite()).await });
    rt.shutdown_timeout(Duration::from_millis(200));
    match r {
        Ok(Ok(lines)) => {
            for l in &lines {
                println!("       · {l}");
            }
            Ok(format!("{} scenarios verified", lines.len()))
        }
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err("timed out".into()),
    }
}

fn check_relay() -> Result<String, String> {
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().map_err(|e| e.to_string())?;
    let r = rt.block_on(async { tokio::time::timeout(Duration::from_secs(20), mesaved::proxy::fixtures::verify_relay_end_to_end()).await });
    rt.shutdown_timeout(Duration::from_millis(200));
    match r {
        Ok(Ok(lines)) => {
            for l in &lines {
                println!("       · {l}");
            }
            Ok(format!("{} relay scenarios verified", lines.len()))
        }
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err("timed out".into()),
    }
}
