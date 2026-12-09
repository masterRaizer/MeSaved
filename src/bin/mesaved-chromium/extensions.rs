//! Extension library: Chrome Web Store installs and custom unpacked folders.
//!
//! Web Store extensions are downloaded as CRX packages, verified to belong
//! to the requested id, unpacked into `extensions/<id>/` and given their
//! public `key` in `manifest.json` so the unpacked copy keeps the original
//! store id (storage, messaging and OAuth flows keep working). All enabled
//! extensions are loaded with `--load-extension`.

use std::fs;
use std::io::{self, Cursor};
use std::path::{Path, PathBuf};

use serde_json::Value;
use sha2::{Digest, Sha256};

use mesaved::config::{b64, extensions_dir, new_id, now_unix, ExtensionEntry, ExtensionSource};

/// Extract a 32-character store id from a raw id or any Web Store URL.
pub fn parse_store_id(input: &str) -> Option<String> {
    let s = input.trim();
    let bytes = s.as_bytes();
    if bytes.len() < 32 {
        return None;
    }
    // Last run of exactly 32 [a-p] chars bounded by non-[a-z] characters.
    let mut found = None;
    let mut i = 0;
    while i + 32 <= bytes.len() {
        let window = &bytes[i..i + 32];
        let before_ok = i == 0 || !bytes[i - 1].is_ascii_lowercase();
        let after_ok = i + 32 == bytes.len() || !bytes[i + 32].is_ascii_lowercase();
        if before_ok && after_ok && window.iter().all(|c| (b'a'..=b'p').contains(c)) {
            found = Some(String::from_utf8_lossy(window).to_string());
            i += 32;
        } else {
            i += 1;
        }
    }
    found
}

/// Official update-service URL that redirects to the CRX download.
pub fn crx_download_url(id: &str, prodversion: &str) -> String {
    format!(
        "https://clients2.google.com/service/update2/crx?response=redirect&prodversion={prodversion}&acceptformat=crx2,crx3&x=id%3D{id}%26installsource%3Dondemand%26uc"
    )
}

/// Chromium extension id for a DER public key.
pub fn id_from_public_key(der: &[u8]) -> String {
    let hash = Sha256::digest(der);
    hash[..16].iter().flat_map(|b| [b >> 4, b & 0x0f]).map(|n| (b'a' + n) as char).collect()
}

/// Parsed CRX package.
#[derive(Debug)]
pub struct Crx {
    pub zip: Vec<u8>,
    /// DER public key matching the CRX id (when determinable).
    pub public_key: Option<Vec<u8>>,
    pub crx_id: Option<String>,
}

fn read_u32(b: &[u8], at: usize) -> Option<u32> {
    b.get(at..at + 4).map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn read_varint(b: &[u8], pos: &mut usize) -> Option<u64> {
    let mut v = 0u64;
    for shift in (0..64).step_by(7) {
        let byte = *b.get(*pos)?;
        *pos += 1;
        v |= ((byte & 0x7f) as u64) << shift;
        if byte & 0x80 == 0 {
            return Some(v);
        }
    }
    None
}

/// Iterate `(field_number, length-delimited bytes)` of a protobuf message,
/// skipping other wire types.
fn proto_fields(b: &[u8]) -> Option<Vec<(u64, &[u8])>> {
    let mut out = Vec::new();
    let mut pos = 0;
    while pos < b.len() {
        let key = read_varint(b, &mut pos)?;
        let (field, wire) = (key >> 3, key & 7);
        match wire {
            0 => {
                read_varint(b, &mut pos)?;
            }
            1 => pos += 8,
            2 => {
                let len = read_varint(b, &mut pos)? as usize;
                let end = pos.checked_add(len)?;
                out.push((field, b.get(pos..end)?));
                pos = end;
            }
            5 => pos += 4,
            _ => return None,
        }
    }
    Some(out)
}

pub fn parse_crx(data: &[u8]) -> Result<Crx, String> {
    if data.len() < 16 || &data[0..4] != b"Cr24" {
        if data.starts_with(b"PK\x03\x04") {
            return Ok(Crx { zip: data.to_vec(), public_key: None, crx_id: None });
        }
        return Err("not a CRX package".into());
    }
    match read_u32(data, 4) {
        Some(2) => {
            let klen = read_u32(data, 8).ok_or("truncated CRX2")? as usize;
            let slen = read_u32(data, 12).ok_or("truncated CRX2")? as usize;
            let key = data.get(16..16 + klen).ok_or("truncated CRX2 key")?.to_vec();
            let zip_start = 16 + klen + slen;
            let zip = data.get(zip_start..).ok_or("truncated CRX2 payload")?.to_vec();
            let id = id_from_public_key(&key);
            Ok(Crx { zip, public_key: Some(key), crx_id: Some(id) })
        }
        Some(3) => {
            let hlen = read_u32(data, 8).ok_or("truncated CRX3")? as usize;
            let header = data.get(12..12 + hlen).ok_or("truncated CRX3 header")?;
            let zip = data.get(12 + hlen..).ok_or("truncated CRX3 payload")?.to_vec();
            let fields = proto_fields(header).ok_or("malformed CRX3 header")?;
            let crx_id = fields
                .iter()
                .find(|(f, _)| *f == 10000)
                .and_then(|(_, signed)| proto_fields(signed))
                .and_then(|sf| sf.into_iter().find(|(f, _)| *f == 1).map(|(_, v)| v.to_vec()))
                .filter(|v| v.len() == 16)
                .map(|raw| raw.iter().flat_map(|b| [b >> 4, b & 0x0f]).map(|n| (b'a' + n) as char).collect::<String>());
            let mut public_key = None;
            for (f, proof) in &fields {
                if *f != 2 && *f != 3 {
                    continue;
                }
                if let Some(key) = proto_fields(proof).and_then(|pf| pf.into_iter().find(|(n, _)| *n == 1).map(|(_, v)| v.to_vec())) {
                    if crx_id.as_deref().is_none_or(|id| id == id_from_public_key(&key)) {
                        public_key = Some(key);
                        break;
                    }
                }
            }
            Ok(Crx { zip, public_key, crx_id })
        }
        Some(v) => Err(format!("unsupported CRX version {v}")),
        None => Err("truncated CRX".into()),
    }
}

/// Unpack a CRX into `dest`, inject the `key` and drop `_metadata`.
pub fn unpack_crx(data: &[u8], dest: &Path, expected_id: Option<&str>) -> Result<Crx, String> {
    let crx = parse_crx(data)?;
    if let (Some(want), Some(got)) = (expected_id, crx.crx_id.as_deref()) {
        if want != got {
            return Err(format!("package id {got} does not match requested id {want}"));
        }
    }
    let staging = dest.with_extension(format!("staging-{}", new_id()));
    let mut archive = zip::ZipArchive::new(Cursor::new(&crx.zip)).map_err(|e| format!("bad extension archive: {e}"))?;
    archive.extract(&staging).map_err(|e| format!("cannot extract extension: {e}"))?;
    let _ = fs::remove_dir_all(staging.join("_metadata"));

    let manifest_path = staging.join("manifest.json");
    let text = fs::read_to_string(&manifest_path).map_err(|_| "package has no manifest.json".to_string())?;
    let mut manifest: Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).map_err(|e| format!("invalid manifest.json: {e}"))?;
    if let (Some(key), Some(obj)) = (crx.public_key.as_ref(), manifest.as_object_mut()) {
        obj.insert("key".into(), Value::String(b64(key)));
    }
    fs::write(&manifest_path, serde_json::to_vec_pretty(&manifest).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;

    if dest.exists() {
        fs::remove_dir_all(dest).map_err(|e| format!("cannot replace previous version: {e}"))?;
    }
    fs::rename(&staging, dest).map_err(|e| format!("cannot install extension: {e}"))?;
    Ok(crx)
}

/// `(name, version)` from an unpacked extension, resolving `__MSG_*__` names.
pub fn read_manifest_info(dir: &Path) -> Result<(String, String), String> {
    let text = fs::read_to_string(dir.join("manifest.json")).map_err(|_| format!("{} has no manifest.json", dir.display()))?;
    let m: Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).map_err(|e| format!("invalid manifest.json: {e}"))?;
    let mv = m["manifest_version"].as_u64().unwrap_or(0);
    if mv != 2 && mv != 3 {
        return Err("manifest.json has no valid manifest_version".into());
    }
    let version = m["version"].as_str().unwrap_or("0").to_string();
    let mut name = m["name"].as_str().unwrap_or("Unnamed extension").to_string();
    if let Some(key) = name.strip_prefix("__MSG_").and_then(|s| s.strip_suffix("__")) {
        let mut locales = vec![m["default_locale"].as_str().unwrap_or("en").to_string(), "en".into(), "en_US".into()];
        locales.dedup();
        'outer: for loc in locales {
            if let Ok(t) = fs::read_to_string(dir.join("_locales").join(&loc).join("messages.json")) {
                if let Ok(msgs) = serde_json::from_str::<Value>(t.trim_start_matches('\u{feff}')) {
                    if let Some(obj) = msgs.as_object() {
                        for (k, v) in obj {
                            if k.eq_ignore_ascii_case(key) {
                                if let Some(msg) = v["message"].as_str() {
                                    name = msg.to_string();
                                    break 'outer;
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    Ok((name, version))
}

/// Register a custom unpacked extension folder (referenced in place so the
/// developer can keep editing it).
pub fn add_unpacked(dir: &Path) -> Result<ExtensionEntry, String> {
    let dir = fs::canonicalize(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let dir = strip_verbatim(dir);
    let (name, version) = read_manifest_info(&dir)?;
    Ok(ExtensionEntry { id: new_id(), name, version, path: dir, source: ExtensionSource::Unpacked, store_id: None, added_at: now_unix() })
}

/// `\\?\C:\x` → `C:\x` (Chromium's --load-extension does not accept verbatim paths).
fn strip_verbatim(p: PathBuf) -> PathBuf {
    let s = p.to_string_lossy();
    match s.strip_prefix(r"\\?\") {
        Some(rest) if !rest.starts_with("UNC") => PathBuf::from(rest),
        _ => p,
    }
}

/// Download and install an extension from the Chrome Web Store.
pub async fn install_from_store(input: &str, prodversion: &str) -> Result<ExtensionEntry, String> {
    let id = parse_store_id(input).ok_or("enter a Chrome Web Store URL or 32-character extension id")?;
    mesaved::install_crypto_provider();
    let client = reqwest::Client::builder()
        .user_agent(format!(
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/{prodversion} Safari/537.36"
        ))
        .timeout(std::time::Duration::from_secs(120))
        .build()
        .map_err(|e| e.to_string())?;
    let url = crx_download_url(&id, prodversion);
    log::info!("downloading Web Store extension {id}");
    let resp = client.get(&url).send().await.map_err(|e| format!("download failed: {e}"))?;
    let status = resp.status();
    if status.as_u16() == 204 {
        return Err(format!("extension {id} is not available for download (removed, paid or region-locked)"));
    }
    if !status.is_success() {
        return Err(format!("Web Store returned HTTP {status}"));
    }
    let bytes = resp.bytes().await.map_err(|e| format!("download interrupted: {e}"))?;
    let dest = extensions_dir().join(&id);
    fs::create_dir_all(extensions_dir()).map_err(|e| e.to_string())?;
    let data = bytes.to_vec();
    let d = dest.clone();
    let idc = id.clone();
    tokio::task::spawn_blocking(move || unpack_crx(&data, &d, Some(&idc))).await.map_err(|e| e.to_string())??;
    let (name, version) = read_manifest_info(&dest)?;
    log::info!("installed {name} {version} ({id})");
    Ok(ExtensionEntry {
        id: new_id(),
        name,
        version,
        path: dest,
        source: ExtensionSource::WebStore,
        store_id: Some(id),
        added_at: now_unix(),
    })
}

/// Remove an extension from disk if MeSaved owns its folder.
pub fn remove_files(entry: &ExtensionEntry) -> io::Result<()> {
    if entry.source == ExtensionSource::WebStore && entry.path.starts_with(extensions_dir()) && entry.path.exists() {
        fs::remove_dir_all(&entry.path)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn varint(mut v: u64, out: &mut Vec<u8>) {
        loop {
            let b = (v & 0x7f) as u8;
            v >>= 7;
            if v == 0 {
                out.push(b);
                break;
            }
            out.push(b | 0x80);
        }
    }
    fn field(n: u64, data: &[u8], out: &mut Vec<u8>) {
        varint((n << 3) | 2, out);
        varint(data.len() as u64, out);
        out.extend_from_slice(data);
    }

    fn make_zip() -> Vec<u8> {
        let mut buf = Cursor::new(Vec::new());
        {
            let mut w = zip::ZipWriter::new(&mut buf);
            let o = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
            w.start_file("manifest.json", o).unwrap();
            w.write_all(br#"{"manifest_version":3,"name":"__MSG_appName__","version":"1.2.3","default_locale":"en"}"#).unwrap();
            w.start_file("_locales/en/messages.json", o).unwrap();
            w.write_all(br#"{"appName":{"message":"Geo Tester"}}"#).unwrap();
            w.start_file("_metadata/verified_contents.json", o).unwrap();
            w.write_all(b"[]").unwrap();
            w.finish().unwrap();
        }
        buf.into_inner()
    }

    fn make_crx3(key: &[u8]) -> (Vec<u8>, String) {
        let id = id_from_public_key(key);
        let raw_id: Vec<u8> = id.as_bytes().chunks(2).map(|c| ((c[0] - b'a') << 4) | (c[1] - b'a')).collect();
        let mut proof = Vec::new();
        field(1, key, &mut proof);
        field(2, b"signature", &mut proof);
        let mut signed = Vec::new();
        field(1, &raw_id, &mut signed);
        let mut header = Vec::new();
        let mut decoy = Vec::new();
        field(1, b"other-key", &mut decoy);
        field(2, &decoy, &mut header); // a proof for another key comes first
        field(2, &proof, &mut header);
        field(10000, &signed, &mut header);
        let mut crx = b"Cr24".to_vec();
        crx.extend_from_slice(&3u32.to_le_bytes());
        crx.extend_from_slice(&(header.len() as u32).to_le_bytes());
        crx.extend_from_slice(&header);
        crx.extend_from_slice(&make_zip());
        (crx, id)
    }

    #[test]
    fn parses_store_ids() {
        let id = "cjpalhdlnbpafiamejdnhcphjbkeiagm";
        assert_eq!(parse_store_id(id).as_deref(), Some(id));
        assert_eq!(parse_store_id(&format!("https://chromewebstore.google.com/detail/ublock-origin/{id}?hl=tr")).as_deref(), Some(id));
        assert_eq!(parse_store_id(&format!("https://chrome.google.com/webstore/detail/{id}")).as_deref(), Some(id));
        assert!(parse_store_id("https://example.com/not-an-extension").is_none());
        assert!(parse_store_id("zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz").is_none());
    }

    #[test]
    fn id_mapping_matches_chromium_alphabet() {
        let id = id_from_public_key(b"any key");
        assert_eq!(id.len(), 32);
        assert!(id.chars().all(|c| ('a'..='p').contains(&c)));
    }

    #[test]
    fn crx3_roundtrip_injects_key_and_strips_metadata() {
        let key = b"0\x82\x01\x22fake-der-public-key".to_vec();
        let (crx, id) = make_crx3(&key);
        let parsed = parse_crx(&crx).unwrap();
        assert_eq!(parsed.crx_id.as_deref(), Some(id.as_str()));
        assert_eq!(parsed.public_key.as_deref(), Some(key.as_slice()));

        let dest = std::env::temp_dir().join(format!("mesaved-crx-{}", new_id()));
        unpack_crx(&crx, &dest, Some(&id)).unwrap();
        assert!(!dest.join("_metadata").exists());
        let m: Value = serde_json::from_str(&fs::read_to_string(dest.join("manifest.json")).unwrap()).unwrap();
        assert_eq!(m["key"], b64(&key));
        assert_eq!(read_manifest_info(&dest).unwrap(), ("Geo Tester".to_string(), "1.2.3".to_string()));
        assert!(unpack_crx(&crx, &dest, Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")).is_err());
        fs::remove_dir_all(&dest).unwrap();
    }

    #[test]
    fn rejects_non_crx() {
        assert!(parse_crx(b"hello world, definitely not a crx").is_err());
    }

    /// Live check against the real Chrome Web Store (network required):
    /// `cargo test -- --ignored live_web_store_install`
    #[tokio::test]
    #[ignore]
    async fn live_web_store_install() {
        let home = std::env::temp_dir().join(format!("mesaved-live-{}", new_id()));
        std::env::set_var("MESAVED_HOME", &home);
        // uBlock Origin Lite (MV3)
        let e = install_from_store("https://chromewebstore.google.com/detail/ublock-origin-lite/ddkjiahejlhfcafbddmgiahcphecmpfh", "131.0.6778.86")
            .await
            .unwrap();
        assert_eq!(e.store_id.as_deref(), Some("ddkjiahejlhfcafbddmgiahcphecmpfh"));
        let m: Value = serde_json::from_str(&fs::read_to_string(e.path.join("manifest.json")).unwrap()).unwrap();
        let key = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, m["key"].as_str().unwrap()).unwrap();
        assert_eq!(id_from_public_key(&key), "ddkjiahejlhfcafbddmgiahcphecmpfh");
        assert!(!e.path.join("_metadata").exists());
        println!("installed {} {} -> {}", e.name, e.version, e.path.display());
        let _ = fs::remove_dir_all(home);
    }

    #[test]
    fn add_unpacked_reads_manifest() {
        let dir = std::env::temp_dir().join(format!("mesaved-unpacked-{}", new_id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("manifest.json"), r#"{"manifest_version":3,"name":"QA Tools","version":"0.9"}"#).unwrap();
        let e = add_unpacked(&dir).unwrap();
        assert_eq!(e.name, "QA Tools");
        assert_eq!(e.source, ExtensionSource::Unpacked);
        fs::remove_dir_all(&dir).unwrap();
        assert!(add_unpacked(&dir).is_err());
    }
}
