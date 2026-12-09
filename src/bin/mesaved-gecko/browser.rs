//! Launching the portable Firefox runtime as an isolated, ordinary desktop
//! browser: its own process tree and profile folder, never an existing
//! Firefox, never an automation surface.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use serde_json::json;

/// Arguments that would expose an automation / remote-control surface.
/// They are never passed; the self-test and unit tests enforce it.
pub const FORBIDDEN_ARGS: [&str; 8] = ["-marionette", "--marionette", "--remote-debugging-port", "-remote-debugging-port", "--remote-allow-hosts", "-start-debugger-server", "--start-debugger-server", "-juggler"];

#[derive(Debug, Clone)]
pub struct LaunchSpec {
    pub exe: PathBuf,
    /// Absolute path of `./profiles-gecko/<name>/`.
    pub profile_dir: PathBuf,
    /// IANA zone for `TZ` (empty = leave the host zone).
    pub timezone: String,
    pub urls: Vec<String>,
    /// Test-only: run without a window.
    pub headless: bool,
}

/// Command line for the runtime.
pub fn build_args(spec: &LaunchSpec) -> Vec<String> {
    let mut args = vec!["-no-remote".to_string(), "-new-instance".to_string(), "-profile".to_string(), spec.profile_dir.to_string_lossy().into_owned()];
    if cfg!(windows) {
        // Keep the launcher process alive until the real browser exits so
        // the supervisor can tell when the last window closed.
        args.push("--wait-for-browser".into());
    }
    if spec.headless {
        args.push("-headless".into());
    }
    args.extend(spec.urls.iter().filter(|u| is_web_url(u)).cloned());
    args
}

/// Only plain web addresses are forwarded from MeSaved's command line.
pub fn is_web_url(u: &str) -> bool {
    let l = u.to_ascii_lowercase();
    (l.starts_with("http://") || l.starts_with("https://")) && !u.contains(char::is_whitespace)
}

/// Environment for the runtime: `(name, Some(value))` sets, `None` removes.
pub fn build_env(spec: &LaunchSpec) -> Vec<(&'static str, Option<String>)> {
    let mut env = vec![
        // Never talk to (or become) another Firefox instance.
        ("MOZ_NO_REMOTE", Some("1".to_string())),
        // Use exactly the profile folder given; no per-install profile lookup.
        ("MOZ_LEGACY_PROFILES", Some("1".to_string())),
        ("MOZ_CRASHREPORTER_DISABLE", Some("1".to_string())),
        ("MOZ_ALLOW_DOWNGRADE", Some("1".to_string())),
        // Inherited switches that would change how the browser presents itself.
        ("MOZ_HEADLESS", None),
        ("MOZ_REMOTE_SETTINGS_DEVTOOLS", None),
        ("MOZ_AUTOMATION", None),
        ("MOZ_MARIONETTE", None),
        ("XRE_PROFILE_PATH", None),
        ("XRE_PROFILE_LOCAL_PATH", None),
    ];
    env.push(("TZ", if spec.timezone.is_empty() { None } else { Some(spec.timezone.clone()) }));
    env
}

pub fn spawn(spec: &LaunchSpec) -> std::io::Result<Child> {
    let mut cmd = Command::new(&spec.exe);
    cmd.args(build_args(spec)).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    if let Some(dir) = spec.exe.parent() {
        cmd.current_dir(dir);
    }
    for (name, value) in build_env(spec) {
        match value {
            Some(v) => cmd.env(name, v),
            None if name == "TZ" => &mut cmd,
            None => cmd.env_remove(name),
        };
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Own process group, so the whole browser can be signalled at once.
        cmd.process_group(0);
    }
    log::info!("starting {} {}", spec.exe.display(), build_args(spec).join(" "));
    cmd.spawn()
}

/// True while a Firefox instance holds the profile's lock.
pub fn profile_in_use(profile_dir: &Path) -> bool {
    #[cfg(windows)]
    {
        // Firefox keeps `parent.lock` open without sharing while it runs.
        let lock = profile_dir.join("parent.lock");
        if !lock.exists() {
            return false;
        }
        match std::fs::OpenOptions::new().write(true).open(&lock) {
            Ok(_) => false,
            Err(e) => matches!(e.raw_os_error(), Some(32) | Some(33)) || e.kind() == std::io::ErrorKind::PermissionDenied,
        }
    }
    #[cfg(unix)]
    {
        // `lock` is a symlink to "<ip>:+<pid>" of the owning process.
        match std::fs::read_link(profile_dir.join("lock")) {
            Ok(target) => target.to_string_lossy().rsplit('+').next().and_then(|p| p.parse::<u32>().ok()).is_some_and(mesaved::process::process_alive),
            Err(_) => false,
        }
    }
}

/// Pid recorded in a profile's lock (Unix), for a browser that restarted itself.
pub fn lock_owner(profile_dir: &Path) -> Option<u32> {
    #[cfg(unix)]
    {
        std::fs::read_link(profile_dir.join("lock")).ok()?.to_string_lossy().rsplit('+').next()?.parse().ok()
    }
    #[cfg(not(unix))]
    {
        let _ = profile_dir;
        None
    }
}

/// `<profile>/.mesaved-session.json`: lets a second start of MeSaved hand
/// over to the running supervisor instead of opening the profile twice.
pub fn session_file(profile_dir: &Path) -> PathBuf {
    profile_dir.join(".mesaved-session.json")
}

pub fn write_session_file(profile_dir: &Path, port: u16, token: &str) -> std::io::Result<()> {
    std::fs::create_dir_all(profile_dir)?;
    std::fs::write(session_file(profile_dir), json!({ "pid": std::process::id(), "port": port, "token": token }).to_string())
}

/// `(pid, port, token)` of a supervisor that claims this profile.
pub fn read_session_file(profile_dir: &Path) -> Option<(u32, u16, String)> {
    let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(session_file(profile_dir)).ok()?).ok()?;
    Some((v["pid"].as_u64()? as u32, v["port"].as_u64()? as u16, v["token"].as_str()?.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> LaunchSpec {
        LaunchSpec {
            exe: PathBuf::from("C:/MeSaved/runtime/gecko/firefox.exe"),
            profile_dir: PathBuf::from("C:/MeSaved/profiles-gecko/default"),
            timezone: "Europe/Istanbul".into(),
            urls: vec!["https://example.com/tr".into(), "file:///etc/passwd".into(), "-marionette".into(), "about:config".into()],
            headless: false,
        }
    }

    #[test]
    fn args_isolate_the_instance_and_expose_no_automation() {
        let a = build_args(&spec());
        assert_eq!(&a[..4], ["-no-remote", "-new-instance", "-profile", "C:/MeSaved/profiles-gecko/default"]);
        assert_eq!(a.last().unwrap(), "https://example.com/tr");
        for bad in FORBIDDEN_ARGS {
            assert!(!a.iter().any(|x| x.eq_ignore_ascii_case(bad) || x.starts_with(&format!("{bad}="))), "{bad}");
        }
        assert!(!a.iter().any(|x| x.contains("headless") || x.starts_with("file:") || x.starts_with("about:")));
        assert_eq!(a.iter().any(|x| x == "--wait-for-browser"), cfg!(windows));
    }

    #[test]
    fn env_pins_the_profile_and_syncs_tz() {
        let e = build_env(&spec());
        let get = |k: &str| e.iter().find(|(n, _)| *n == k).map(|(_, v)| v.clone());
        assert_eq!(get("MOZ_NO_REMOTE"), Some(Some("1".into())));
        assert_eq!(get("MOZ_LEGACY_PROFILES"), Some(Some("1".into())));
        assert_eq!(get("MOZ_CRASHREPORTER_DISABLE"), Some(Some("1".into())));
        assert_eq!(get("TZ"), Some(Some("Europe/Istanbul".into())));
        assert_eq!(get("MOZ_HEADLESS"), Some(None));
        let mut direct = spec();
        direct.timezone.clear();
        assert_eq!(build_env(&direct).iter().find(|(n, _)| *n == "TZ").unwrap().1, None);
    }

    #[test]
    fn session_file_round_trips() {
        let dir = std::env::temp_dir().join(format!("mesaved-sess-{}", mesaved::config::new_id()));
        assert!(read_session_file(&dir).is_none());
        write_session_file(&dir, 40001, "tok").unwrap();
        assert_eq!(read_session_file(&dir), Some((std::process::id(), 40001, "tok".into())));
        assert!(!profile_in_use(&dir));
        assert_eq!(lock_owner(&dir), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
