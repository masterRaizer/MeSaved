# MeSaved

**MeSaved** is a Windows 11 desktop app for localization and geo QA. It opens isolated Chromium sessions that route through a proxy, then sets each session's timezone, language and geolocation to match the proxy's exit region. Use it to test regional storefronts, localized UIs and proxy-routed web flows in a consistent environment.

It is written in Rust (`eframe`/`egui`, `tokio`, `reqwest`) and ships as a single `MeSaved.exe` with no runtime dependencies.

## Features

- **Isolated profiles.** Each profile has its own Chromium `--user-data-dir` under `profiles\`. Cookies, cache and storage never mix with your normal browser or with other profiles.
- **Any Chromium.** MeSaved auto-detects Chrome, Chromium, Ungoogled-Chromium (Stable, Beta, Dev and Canary channels included) and its own `runtime\` folder. You can also browse to a `chrome.exe`, or download a portable Chromium snapshot with one click. The snapshot is about 500 MB and is unpacked into `runtime\`.
- **Proxy manager.** Supports HTTP, HTTPS (TLS to the proxy) and SOCKS5, with or without username and password. Accepted input formats:
  - `host:port`
  - `host:port:user:pass` (the password may contain `:` and `@`)
  - `user:pass@host:port`
  - `http://…`, `https://…`, `socks5://…` or `socks5h://…` URLs (percent-encoded credentials)
  - IPv6 in brackets, e.g. `[2001:db8::1]:1080`

  Credentials are stored encrypted with Windows DPAPI.
- **Local proxy bridge.** Chromium only ever talks to `127.0.0.1:<random port>`. A built-in async relay forwards that traffic to the real upstream proxy and adds authentication, so Chromium never shows a proxy-login prompt. SOCKS5 with credentials works too, which Chromium cannot do on its own.
- **Leak protection:**
  - **DNS:** `--host-resolver-rules="MAP * ~NOTFOUND , EXCLUDE 127.0.0.1"`. Every hostname is resolved by the proxy (SOCKS5 uses remote DNS).
  - **WebRTC:** `--force-webrtc-ip-handling-policy=disable_non_proxied_udp`, plus a bundled Manifest V3 helper extension that pins `chrome.privacy.network.webRTCIPHandlingPolicy`.
  - **QUIC:** disabled, so all traffic stays on the TCP proxy path.
- **Automatic region sync.** Before launch, MeSaved looks up the proxy's exit IP *through the proxy*. It tries `ipwho.is` first, then `ip-api.com`, then `ipapi.co`, and applies the result to the browser:
  - **Timezone:** sets the `TZ` variable. The helper extension also overrides `Intl.DateTimeFormat`, `Date` and `getTimezoneOffset` at `document_start` in every frame. This is needed because Chromium on Windows ignores `TZ`.
  - **Language:** `--lang`, `--accept-lang`, `intl.accept_languages` and the `Accept-Language` header, e.g. `tr-TR,tr;q=0.9,en-US;q=0.8,en;q=0.7`.
  - **Geolocation:** `navigator.geolocation` returns the proxy city's coordinates, and the permission is pre-granted for the profile.

  You can switch auto-sync off for any profile and enter the timezone, locale and coordinates by hand.
- **Extensions:**
  - Install from the Chrome Web Store by URL or ID. MeSaved downloads the CRX, verifies it, unpacks it and keeps the store extension ID.
  - Add your own unpacked extension folders with a folder picker.
  - Turn each extension on per profile. All of them load through `--load-extension`.
- **Clean launch.** MeSaved never passes `--enable-automation`, never attaches DevTools or `--remote-debugging-*`, never runs headless and never adds webdriver switches. Sites see a normal desktop Chromium.

## Building

Prerequisites (Windows 10/11, x64):

1. Rust stable from <https://rustup.rs>, with the default `x86_64-pc-windows-msvc` toolchain.
2. Visual Studio 2022 Build Tools with the **Desktop development with C++** workload. This provides the MSVC linker and the Windows 10/11 SDK, whose `rc.exe` embeds the icon and manifest.

Then run:

```bat
build.bat
```

`build.bat` performs these steps:

1. runs `cargo test`;
2. builds `cargo build --release`;
3. copies `target\release\mesaved.exe` to `dist\MeSaved.exe`;
4. runs `dist\MeSaved.exe --self-test`.

It stops with a non-zero exit code at the first step that fails.

`build.rs` draws the app icon in code: a dark-slate shield with a globe grid, a cyan-to-emerald rim and an "MS" monogram. It writes `assets\mesaved.ico` and `assets\mesaved.png`, embeds the icon (resource #1), the version info and the application manifest (PerMonitorV2 DPI, Windows 10/11, long paths) into the executable. The same image is used as the window icon.

To cross-compile from Linux, install MinGW-w64 and run:

```bash
cargo build --release --target x86_64-pc-windows-gnu
```

## Usage

1. Start `MeSaved.exe`.
2. Open **Browser** and check that a browser was detected. If none was found, click **⬇ Download portable Chromium**.
3. On **Profiles**, click **+ New**, paste a proxy and click **🔎 Test proxy & detect region**. The status chip shows the exit IP, country, timezone and locale.
4. Click **▶ Launch Browser**. The session card shows progress (relay, GeoIP, launch), the relay address and live traffic. **■ Stop browser** closes the whole browser process tree.
5. Optional: on **Extensions**, install Web Store or unpacked extensions, then tick them in a profile's Extensions card.

A profile with a proxy is never launched unprotected. If the proxy check fails, the launch is cancelled.

### Command line

```
MeSaved.exe                        start the desktop application
MeSaved.exe --self-test            verify icon embedding, helper extension and proxy relay; exit 0 on success
MeSaved.exe --launch "<profile>"   launch one profile (name or id) without the GUI and wait until it closes
MeSaved.exe --version
```

`--self-test` prints its report to the console and also writes `MeSaved-selftest.log` next to the executable.

### Data layout

MeSaved stores its data next to `MeSaved.exe` when that folder is writable, otherwise in `%LOCALAPPDATA%\MeSaved`. Set `MESAVED_HOME` to choose another location.

```
data\config.json      profiles, settings, extension library (proxy credentials DPAPI-encrypted)
data\mesaved.log      application log (rotated at 4 MB)
profiles\<id>\        isolated Chromium user-data-dir per profile (+ MeSavedHelper\ extension)
extensions\<id>\      unpacked Web Store / copied extension files
runtime\chromium\     portable Chromium (when downloaded)
```

## Testing

```bash
cargo test
```

This runs the offline tests:

- proxy string parsing;
- Manifest V3 helper generation;
- relay binding;
- end-to-end relay forwarding through SOCKS5 and HTTP proxies, with auth and remote hostname resolution;
- CRX parsing;
- GeoIP response parsing;
- launch-argument hygiene.

The live tests need network access and are ignored by default:

```bash
cargo test -- --ignored
```

Set `MESAVED_TEST_PROXY=<proxy>` to run the live GeoIP test through a real proxy.

## Known limitations

- **Branded Google Chrome 137+ ignores `--load-extension`.** MeSaved adds `--disable-features=DisableLoadExtensionCommandLineSwitch` and shows a warning, but Chromium, Ungoogled-Chromium or the portable download is the reliable choice. Without the helper extension, Chrome still applies the language, WebRTC and proxy settings, but not the timezone or geolocation overrides.
- **Web Workers use the system timezone on Windows.** Content scripts do not run in Worker contexts, and Chromium on Windows reads the timezone from the OS rather than from `TZ`. On Linux and macOS, `TZ` covers workers too.
- **One window per profile.** If a profile is already open, launching it again hands off to the existing window. MeSaved reports this in the session card.
