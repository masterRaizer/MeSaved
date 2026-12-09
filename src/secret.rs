//! Protection of proxy credentials at rest.
//!
//! On Windows the proxy string is encrypted with DPAPI (`CryptProtectData`,
//! bound to the current Windows user account). On other platforms (used only
//! for development) a reversible base64 encoding is used. Values carry a
//! prefix so the format is self-describing.

use base64::Engine as _;

const B64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;
#[cfg(windows)]
const ENTROPY: &[u8] = b"MeSaved/proxy-credentials/v1";

/// Protect a secret string for storage.
pub fn protect(plain: &str) -> String {
    #[cfg(windows)]
    {
        if let Some(enc) = dpapi::protect(plain.as_bytes()) {
            return format!("dpapi:{}", B64.encode(enc));
        }
    }
    format!("b64:{}", B64.encode(plain.as_bytes()))
}

/// Recover a secret stored with [`protect`]. Plain strings without a known
/// prefix are returned unchanged (hand-edited config files).
pub fn unprotect(stored: &str) -> Option<String> {
    if stored.is_empty() {
        return Some(String::new());
    }
    if let Some(rest) = stored.strip_prefix("b64:") {
        return B64.decode(rest).ok().and_then(|b| String::from_utf8(b).ok());
    }
    if let Some(rest) = stored.strip_prefix("dpapi:") {
        #[cfg(windows)]
        {
            let raw = B64.decode(rest).ok()?;
            return dpapi::unprotect(&raw).and_then(|b| String::from_utf8(b).ok());
        }
        #[cfg(not(windows))]
        {
            let _ = rest;
            log::error!("DPAPI-protected secret cannot be decrypted on this platform");
            return None;
        }
    }
    Some(stored.to_string())
}

#[cfg(windows)]
mod dpapi {
    use super::ENTROPY;
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };

    fn blob(data: &[u8]) -> CRYPT_INTEGER_BLOB {
        CRYPT_INTEGER_BLOB { cbData: data.len() as u32, pbData: data.as_ptr() as *mut u8 }
    }

    unsafe fn take(out: CRYPT_INTEGER_BLOB) -> Vec<u8> {
        let v = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
        LocalFree(out.pbData as _);
        v
    }

    pub fn protect(data: &[u8]) -> Option<Vec<u8>> {
        let input = blob(data);
        let entropy = blob(ENTROPY);
        let mut out = CRYPT_INTEGER_BLOB { cbData: 0, pbData: std::ptr::null_mut() };
        // SAFETY: all pointers reference live buffers for the duration of the call;
        // the output buffer is allocated by the OS and released with LocalFree.
        unsafe {
            let ok = CryptProtectData(&input, std::ptr::null(), &entropy, std::ptr::null(), std::ptr::null(), CRYPTPROTECT_UI_FORBIDDEN, &mut out);
            if ok == 0 {
                return None;
            }
            Some(take(out))
        }
    }

    pub fn unprotect(data: &[u8]) -> Option<Vec<u8>> {
        let input = blob(data);
        let entropy = blob(ENTROPY);
        let mut out = CRYPT_INTEGER_BLOB { cbData: 0, pbData: std::ptr::null_mut() };
        // SAFETY: see `protect`.
        unsafe {
            let ok = CryptUnprotectData(&input, std::ptr::null_mut(), &entropy, std::ptr::null(), std::ptr::null(), CRYPTPROTECT_UI_FORBIDDEN, &mut out);
            if ok == 0 {
                return None;
            }
            Some(take(out))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        for s in ["", "h:1:user:pa:ss", "socks5://ü:p@h:1"] {
            let p = protect(s);
            assert_ne!(p, s.to_string() + "x");
            assert_eq!(unprotect(&p).as_deref(), Some(s));
        }
    }

    #[test]
    fn plain_passthrough() {
        assert_eq!(unprotect("1.2.3.4:80").as_deref(), Some("1.2.3.4:80"));
    }
}
