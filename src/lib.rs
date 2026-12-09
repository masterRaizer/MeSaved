//! MeSaved shared core.
//!
//! Used by both editions:
//!
//! * `mesaved-chromium` — egui manager that launches isolated Chromium profiles;
//! * `mesaved-gecko` — supervisor for a portable, isolated Firefox ESR runtime
//!   with the location picker in the browser toolbar.
//!
//! The core holds everything that is browser-independent: configuration and
//! proxy parsing, DPAPI secret storage, the hot-swappable loopback relay,
//! GeoIP + exit-node diagnostics, the location pool, logging, the icon and
//! the in-page environment shim.

pub mod config;
pub mod geoip;
pub mod icon;
pub mod locale;
pub mod locations;
pub mod logging;
pub mod process;
pub mod proxy;
pub mod secret;

/// In-page environment shim (timezone / languages / geolocation / workers).
pub mod shim {
    /// Source of `function mesavedEnv(CFG, BOOT) { … }` (an expression).
    pub const ENV_JS: &str = include_str!("shim/env.js");

    /// The function expression without its leading comment block.
    pub fn function_source() -> &'static str {
        let start = ENV_JS.find("function mesavedEnv(").expect("shim defines mesavedEnv");
        ENV_JS[start..].trim_end()
    }
}

/// Install the `ring` rustls crypto provider once (used by reqwest and the
/// relay's TLS connections to HTTPS proxies).
pub fn install_crypto_provider() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        // `ring` builds with plain cc on MSVC and MinGW (aws-lc-rs would need
        // CMake/NASM); it is deprecated only for lacking post-quantum key exchange.
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

/// Fill `buf` from the operating system's cryptographic random generator
/// (session tokens, private event-channel names).
pub fn random_bytes(buf: &mut [u8]) {
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    provider.secure_random.fill(buf).expect("the OS random generator is available");
}

/// GUI-subsystem executables have no console: attach to the parent's (cmd /
/// PowerShell) so `--self-test`, `--help` and friends can print.
pub fn attach_parent_console() {
    #[cfg(windows)]
    unsafe {
        windows_sys::Win32::System::Console::AttachConsole(windows_sys::Win32::System::Console::ATTACH_PARENT_PROCESS);
    }
}
