//! Portable Firefox ESR runtime in `./runtime/gecko/`.
//!
//! Mozilla's Windows installer (`Firefox Setup <ver>esr.exe`) is a 7-Zip
//! self-extractor: a small PE stub followed by a regular 7z archive whose
//! `core/` folder is the complete application. MeSaved downloads it from
//! Mozilla, verifies it against the release's published `SHA512SUMS`, and
//! unpacks `core/` in pure Rust. The installer is **never executed**: nothing
//! is written to Program Files, AppData or the registry, and no admin rights
//! are needed.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sha2::{Digest, Sha512};

use mesaved::config::runtime_dir;

/// Official "latest ESR" redirect for 64-bit Windows, en-US.
pub const DOWNLOAD_URL: &str = "https://download.mozilla.org/?product=firefox-esr-latest-ssl&os=win64&lang=en-US";
/// Release mirror that publishes checksums for every build.
const RELEASES_BASE: &str = "https://ftp.mozilla.org/pub/firefox/releases";
const SEVENZ_SIGNATURE: [u8; 6] = [b'7', b'z', 0xBC, 0xAF, 0x27, 0x1C];

/// Name of the browser executable inside the runtime folder.
pub fn exe_name() -> &'static str {
    if cfg!(windows) {
        "firefox.exe"
    } else {
        "firefox"
    }
}

pub fn gecko_dir() -> PathBuf {
    runtime_dir().join("gecko")
}

/// An unpacked runtime.
#[derive(Debug, Clone, PartialEq)]
pub struct Runtime {
    pub dir: PathBuf,
    pub exe: PathBuf,
    /// e.g. `153.9.0` (from `application.ini`), empty when unknown.
    pub version: String,
}

impl Runtime {
    /// The runtime in `dir`, if a browser executable is there.
    pub fn at(dir: &Path) -> Option<Runtime> {
        let exe = dir.join(exe_name());
        if !exe.is_file() {
            return None;
        }
        Some(Runtime { dir: dir.to_path_buf(), exe, version: read_version(dir) })
    }

    /// `./runtime/gecko/`, or the folder named by `MESAVED_GECKO_DIR`
    /// (used by tests to point at an existing Firefox).
    pub fn locate() -> Option<Runtime> {
        if let Some(dir) = std::env::var_os("MESAVED_GECKO_DIR") {
            return Runtime::at(Path::new(&dir));
        }
        Runtime::at(&gecko_dir())
    }

    pub fn describe(&self) -> String {
        if self.version.is_empty() {
            "Firefox ESR".into()
        } else {
            format!("Firefox ESR {}", self.version)
        }
    }
}

/// `Version=` from the `[App]` section of `application.ini`.
fn read_version(dir: &Path) -> String {
    let Ok(text) = fs::read_to_string(dir.join("application.ini")) else { return String::new() };
    let mut in_app = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_app = line.eq_ignore_ascii_case("[App]");
        } else if in_app {
            if let Some(v) = line.strip_prefix("Version=") {
                return v.trim().to_string();
            }
        }
    }
    String::new()
}

/// Progress shared with the splash window.
#[derive(Debug, Default)]
pub struct Progress {
    pub downloaded: AtomicU64,
    pub total: AtomicU64,
    pub extracted_files: AtomicU64,
    pub total_files: AtomicU64,
    stage: Mutex<String>,
}

impl Progress {
    pub fn stage(&self) -> String {
        self.stage.lock().map(|s| s.clone()).unwrap_or_default()
    }

    pub fn set_stage(&self, s: &str) {
        if let Ok(mut g) = self.stage.lock() {
            *g = s.to_string();
        }
        log::info!("gecko runtime: {s}");
    }

    /// 0.0 ..= 1.0 across download (80 %) and extraction (20 %).
    pub fn fraction(&self) -> f32 {
        let total = self.total.load(Ordering::Relaxed);
        let dl = if total > 0 { self.downloaded.load(Ordering::Relaxed) as f32 / total as f32 } else { 0.0 };
        let files = self.total_files.load(Ordering::Relaxed);
        let ex = if files > 0 { self.extracted_files.load(Ordering::Relaxed) as f32 / files as f32 } else { 0.0 };
        (dl.min(1.0) * 0.8 + ex.min(1.0) * 0.2).clamp(0.0, 1.0)
    }
}

/// `…/releases/153.9.0esr/win64/en-US/Firefox%20Setup%20153.9.0esr.exe`
/// → (`153.9.0esr`, `win64/en-US/Firefox Setup 153.9.0esr.exe`).
pub fn release_from_url(url: &str) -> Option<(String, String)> {
    let rest = url.split("/releases/").nth(1)?;
    let rest = rest.split(['?', '#']).next()?;
    let (version, file) = rest.split_once('/')?;
    let file = percent_decode(file);
    let version_ok = version.as_bytes().first().is_some_and(u8::is_ascii_digit) && !version.contains("..") && version.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.');
    if !version_ok || file.is_empty() || file.split('/').any(|part| part.is_empty() || part == "." || part == "..") {
        return None;
    }
    // Only Mozilla's own hosts are accepted as the origin of a runtime.
    let host = url.strip_prefix("https://")?.split('/').next()?.to_ascii_lowercase();
    if !(host.ends_with(".mozilla.net") || host.ends_with(".mozilla.org")) {
        return None;
    }
    Some((version.to_string(), file))
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Expected SHA-512 of `file` from the text of a release's `SHA512SUMS`.
pub fn checksum_for(sums: &str, file: &str) -> Option<String> {
    sums.lines().find_map(|line| {
        let (hash, name) = line.split_once(char::is_whitespace)?;
        let name = name.trim().trim_start_matches('*');
        (name == file && hash.len() == 128).then(|| hash.to_ascii_lowercase())
    })
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Offset of the embedded 7z archive inside a self-extractor.
pub fn find_archive(data: &[u8]) -> Option<usize> {
    // The stub is a PE file; the archive starts after it. Skip matches whose
    // header does not look like a real 7z start header (version 0.x).
    let mut from = 0;
    while let Some(pos) = data[from..].windows(SEVENZ_SIGNATURE.len()).position(|w| w == SEVENZ_SIGNATURE) {
        let at = from + pos;
        if data.len() >= at + 32 && data[at + 6] == 0 && data[at + 7] <= 9 {
            return Some(at);
        }
        from = at + 1;
    }
    None
}

/// Map an archive entry to its path inside the runtime folder: only entries
/// below `core/` are kept, and anything trying to escape is rejected.
pub fn core_relative(entry: &str) -> Option<PathBuf> {
    let name = entry.replace('\\', "/");
    let rest = name.strip_prefix("core/")?;
    if rest.is_empty() {
        return None;
    }
    let mut out = PathBuf::new();
    for part in rest.split('/') {
        if part.is_empty() || part == "." || part == ".." || part.contains(':') {
            return None;
        }
        out.push(part);
    }
    Some(out)
}

/// Unpack `core/` of an installer image into `dest` (created fresh).
pub fn extract_installer(installer: &[u8], dest: &Path, progress: &Progress) -> Result<usize, String> {
    let offset = find_archive(installer).ok_or("the download is not a 7-Zip self-extracting installer")?;
    let cursor = io::Cursor::new(&installer[offset..]);
    let mut reader = sevenz_rust2::ArchiveReader::new(cursor, sevenz_rust2::Password::empty()).map_err(|e| format!("cannot read the 7z archive: {e}"))?;
    let wanted = reader.archive().files.iter().filter(|f| core_relative(f.name()).is_some()).count();
    if wanted == 0 {
        return Err("the installer has no core/ folder".into());
    }
    progress.total_files.store(wanted as u64, Ordering::Relaxed);
    progress.extracted_files.store(0, Ordering::Relaxed);
    if dest.exists() {
        fs::remove_dir_all(dest).map_err(|e| format!("cannot clear {}: {e}", dest.display()))?;
    }
    fs::create_dir_all(dest).map_err(|e| format!("cannot create {}: {e}", dest.display()))?;

    let mut written = 0usize;
    let mut failure: Option<String> = None;
    let result = reader.for_each_entries(|entry, data| {
        let Some(rel) = core_relative(entry.name()) else {
            // Solid archives must still be read through (setup.exe etc. are skipped).
            io::copy(data, &mut io::sink())?;
            return Ok(true);
        };
        let path = dest.join(rel);
        let step = (|| -> io::Result<()> {
            if entry.is_directory() {
                return fs::create_dir_all(&path);
            }
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            let mut out = io::BufWriter::new(fs::File::create(&path)?);
            io::copy(data, &mut out)?;
            out.flush()
        })();
        if let Err(e) = step {
            failure = Some(format!("cannot write {}: {e}", path.display()));
            return Ok(false);
        }
        written += 1;
        progress.extracted_files.fetch_add(1, Ordering::Relaxed);
        Ok(true)
    });
    if let Some(f) = failure {
        return Err(f);
    }
    result.map_err(|e| format!("7z extraction failed: {e}"))?;
    Ok(written)
}

fn http_client() -> Result<reqwest::Client, String> {
    mesaved::install_crypto_provider();
    reqwest::Client::builder()
        .user_agent(concat!("MeSaved/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(20))
        .build()
        .map_err(|e| format!("cannot build HTTP client: {e}"))
}

/// Download the latest Firefox ESR, verify it and unpack it into
/// `./runtime/gecko/`. Uses the system network settings (the runtime comes
/// from Mozilla's CDN, not through a session proxy).
pub async fn install(progress: Arc<Progress>) -> Result<Runtime, String> {
    install_into(&gecko_dir(), progress).await
}

pub async fn install_into(dest: &Path, progress: Arc<Progress>) -> Result<Runtime, String> {
    let client = http_client()?;
    progress.set_stage("Contacting Mozilla…");
    let mut resp = client.get(DOWNLOAD_URL).send().await.map_err(|e| format!("cannot reach download.mozilla.org: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("Mozilla download returned HTTP {}", resp.status()));
    }
    let final_url = resp.url().to_string();
    let release = release_from_url(&final_url);
    progress.total.store(resp.content_length().unwrap_or(0), Ordering::Relaxed);
    let label = release.as_ref().map(|(v, _)| format!("Firefox ESR {}", v.trim_end_matches("esr"))).unwrap_or_else(|| "Firefox ESR".into());
    progress.set_stage(&format!("Downloading {label}…"));

    let mut data: Vec<u8> = Vec::with_capacity(resp.content_length().unwrap_or(96 << 20) as usize);
    let mut hasher = Sha512::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| format!("download interrupted: {e}"))? {
        hasher.update(&chunk);
        data.extend_from_slice(&chunk);
        progress.downloaded.store(data.len() as u64, Ordering::Relaxed);
    }
    let digest = hex(&hasher.finalize());

    // Integrity: compare with the checksum Mozilla publishes for this release.
    progress.set_stage("Verifying download…");
    match &release {
        Some((version, file)) => {
            let sums_url = format!("{RELEASES_BASE}/{version}/SHA512SUMS");
            let sums = client
                .get(&sums_url)
                .send()
                .await
                .map_err(|e| format!("cannot fetch checksums: {e}"))?
                .error_for_status()
                .map_err(|e| format!("cannot fetch checksums: {e}"))?
                .text()
                .await
                .map_err(|e| format!("cannot read checksums: {e}"))?;
            let expected = checksum_for(&sums, file).ok_or_else(|| format!("no checksum published for {file}"))?;
            if expected != digest {
                return Err("the downloaded installer does not match Mozilla's published SHA-512 checksum".into());
            }
            log::info!("gecko runtime: SHA-512 verified against {sums_url}");
        }
        None => return Err(format!("unexpected download location ({final_url}); refusing an unverifiable installer")),
    }

    progress.set_stage(&format!("Unpacking {label}…"));
    let dest = dest.to_path_buf();
    let staging = dest.with_extension("partial");
    let p2 = progress.clone();
    let st2 = staging.clone();
    let count = tokio::task::spawn_blocking(move || extract_installer(&data, &st2, &p2)).await.map_err(|e| e.to_string())??;
    if !staging.join(exe_name()).is_file() && !staging.join("firefox.exe").is_file() {
        let _ = fs::remove_dir_all(&staging);
        return Err("the unpacked installer contains no firefox.exe".into());
    }
    if dest.exists() {
        fs::remove_dir_all(&dest).map_err(|e| format!("cannot replace {}: {e} (is MeSaved's browser still running?)", dest.display()))?;
    }
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    fs::rename(&staging, &dest).map_err(|e| format!("cannot move the runtime into place: {e}"))?;
    progress.set_stage("Ready");
    log::info!("gecko runtime: {count} files unpacked into {}", dest.display());
    // On non-Windows hosts the Windows build is unpacked but cannot run.
    Runtime::at(&dest)
        .or_else(|| dest.join("firefox.exe").is_file().then(|| Runtime { dir: dest.clone(), exe: dest.join("firefox.exe"), version: read_version(&dest) }))
        .ok_or_else(|| "runtime folder is incomplete after unpacking".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_is_parsed_from_the_cdn_redirect() {
        let (v, f) = release_from_url("https://download-installer.cdn.mozilla.net/pub/firefox/releases/153.9.0esr/win64/en-US/Firefox%20Setup%20153.9.0esr.exe").unwrap();
        assert_eq!(v, "153.9.0esr");
        assert_eq!(f, "win64/en-US/Firefox Setup 153.9.0esr.exe");
        assert!(release_from_url("https://example.com/firefox.exe").is_none());
        assert!(release_from_url("https://ftp.mozilla.org/pub/firefox/releases/../../evil/a.exe").is_none());
        assert!(release_from_url("https://ftp.mozilla.org/pub/firefox/releases/153.9.0esr/win64/../x.exe").is_none());
        assert!(release_from_url("https://evil.example/pub/firefox/releases/153.9.0esr/win64/en-US/a.exe").is_none());
        assert!(release_from_url("http://ftp.mozilla.org/pub/firefox/releases/153.9.0esr/win64/en-US/a.exe").is_none());
    }

    #[test]
    fn checksum_lookup_matches_exact_file_only() {
        let h1 = "a".repeat(128);
        let h2 = "B".repeat(128);
        let sums = format!("{h1}  win64/en-US/Firefox Setup 153.9.0esr.exe\n{h2}  win64/en-US/Firefox Setup 153.9.0esr.msi\nshort  x\n");
        assert_eq!(checksum_for(&sums, "win64/en-US/Firefox Setup 153.9.0esr.exe").unwrap(), h1);
        assert_eq!(checksum_for(&sums, "win64/en-US/Firefox Setup 153.9.0esr.msi").unwrap(), "b".repeat(128));
        assert!(checksum_for(&sums, "win64/de/Firefox Setup 153.9.0esr.exe").is_none());
        assert!(checksum_for(&sums, "x").is_none());
    }

    #[test]
    fn only_core_entries_are_unpacked_and_traversal_is_refused() {
        assert_eq!(core_relative("core/firefox.exe").unwrap(), PathBuf::from("firefox.exe"));
        assert_eq!(core_relative("core\\browser\\omni.ja").unwrap(), PathBuf::from("browser").join("omni.ja"));
        for bad in ["setup.exe", "core/", "core/../evil.dll", "core/a/../../b", "core/C:/x", "../core/x", "core//x"] {
            assert!(core_relative(bad).is_none(), "{bad} must be rejected");
        }
    }

    #[test]
    fn archive_signature_is_found_after_the_stub() {
        let mut data = vec![b'M', b'Z'];
        data.extend_from_slice(&[0u8; 100]);
        // A stray signature without a plausible version must be skipped.
        data.extend_from_slice(&SEVENZ_SIGNATURE);
        data.extend_from_slice(&[9, 99]);
        data.extend_from_slice(&[0u8; 40]);
        let real = data.len();
        data.extend_from_slice(&SEVENZ_SIGNATURE);
        data.extend_from_slice(&[0, 4]);
        data.extend_from_slice(&[0u8; 40]);
        assert_eq!(find_archive(&data), Some(real));
        assert_eq!(find_archive(b"not an archive at all, just some bytes....."), None);
    }

    #[test]
    fn version_comes_from_application_ini() {
        let dir = std::env::temp_dir().join(format!("mesaved-gecko-{}", mesaved::config::new_id()));
        fs::create_dir_all(&dir).unwrap();
        assert!(Runtime::at(&dir).is_none());
        fs::write(dir.join(exe_name()), b"x").unwrap();
        fs::write(dir.join("application.ini"), "[App]\nVendor=Mozilla\nName=Firefox\nVersion=153.9.0\n[Gecko]\nMinVersion=153.9.0\n").unwrap();
        let rt = Runtime::at(&dir).unwrap();
        assert_eq!(rt.version, "153.9.0");
        assert_eq!(rt.describe(), "Firefox ESR 153.9.0");
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Unpacks a real Mozilla installer (set `MESAVED_TEST_FF_INSTALLER` to a
    /// downloaded `Firefox Setup …esr.exe`).
    #[test]
    #[ignore = "needs a downloaded Firefox ESR installer"]
    fn real_installer_unpacks_core_without_running_it() {
        let Some(path) = std::env::var_os("MESAVED_TEST_FF_INSTALLER") else { return };
        let data = fs::read(path).unwrap();
        let dest = std::env::temp_dir().join(format!("mesaved-gecko-real-{}", mesaved::config::new_id()));
        let progress = Progress::default();
        let n = extract_installer(&data, &dest, &progress).unwrap();
        println!("unpacked {n} files");
        assert!(n > 50);
        for f in ["firefox.exe", "xul.dll", "application.ini", "omni.ja", "browser/omni.ja"] {
            assert!(dest.join(f).is_file(), "{f} missing");
        }
        assert!(!dest.join("setup.exe").exists(), "the installer program must not be unpacked");
        let ver = read_version(&dest);
        println!("version {ver}");
        assert!(!ver.is_empty());
        assert_eq!(progress.extracted_files.load(Ordering::Relaxed), n as u64);
        fs::remove_dir_all(&dest).unwrap();
    }
}
