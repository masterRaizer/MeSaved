# MeSaved

**MeSaved** is a Windows 11 tool for localization and geo QA. It opens isolated browser sessions that route through a proxy, then makes each session's time zone, language and geolocation match the proxy's exit region. Use it to test regional storefronts, localized UIs and proxy-routed web flows in a consistent environment.

It is written in Rust and comes in two editions, built from one Cargo package:

| | `MeSaved-Chromium.exe` | `MeSaved-Gecko.exe` |
|---|---|---|
| Engine | Any Chromium you have, or a portable download | Portable Firefox ESR, downloaded on first start |
| Interface | A dark `egui` manager window that launches browsers | The browser itself; MeSaved lives in its toolbar |
| Switching proxy | Pick a location, then launch | One click in the toolbar popup, no restart |
| Extensions | Chrome Web Store and unpacked folders | Mozilla Add-ons and local `.xpi` files |

Both are single executables with no runtime dependencies. They share the proxy relay, the GeoIP lookup, the proxy parser and the credential store (`src/lib.rs`), and they can be used side by side.

## What both editions do

- **Isolated profiles.** Every profile has its own browser data folder. Cookies, cache and storage never mix with your everyday browser or with other profiles.
- **Proxy formats.** HTTP, HTTPS (TLS to the proxy) and SOCKS5, with or without credentials:
  - `host:port`
  - `host:port:user:pass` (the password may contain `:` and `@`)
  - `user:pass@host:port`
  - `http://…`, `https://…`, `socks5://…` or `socks5h://…` URLs
  - IPv6 in brackets, e.g. `[2001:db8::1]:1080`

  Passwords are stored encrypted with Windows DPAPI.
- **Local proxy relay.** The browser only ever talks to `127.0.0.1:<random port>`. An async relay forwards that traffic to the real proxy and adds the credentials, so the browser never shows a proxy-login prompt. The relay's upstream can be swapped while the browser is running.
- **Location picker.** Saved proxies are checked through themselves and grouped by the country they exit in. Pick a country, a single proxy or "Recommended" (fastest working proxy, clean exits first).
- **Exit-node diagnostics.** For every proxy MeSaved shows the exit IP, city, time zone, ISP / organisation, ASN and a classification badge: **Residential / Clean** (green), **Mobile** (cyan), **Datacenter** (amber) or **Flagged proxy** (red). The data comes from `ipwho.is`, with `ip-api.com` and `ipapi.co` as fallbacks, always queried through the proxy.
- **Region sync.** Time zone (`Intl`, `Date`, offsets), `navigator.language(s)`, the `Accept-Language` header and geolocation follow the proxy's region, in pages, frames and (optionally) Web Workers and Shared Workers.
- **Leak protection.** DNS is resolved by the proxy, WebRTC cannot use non-proxied UDP or reveal local addresses, and QUIC / HTTP/3 is off so everything stays on the proxy path.
- **Clean session.** No automation switches, no remote debugging port, no WebDriver or Marionette, never headless. Sites see an ordinary desktop browser.

## MeSaved-Chromium

1. Start `MeSaved-Chromium.exe`.
2. Open **Browser** and check that a browser was detected (Chrome, Chromium and Ungoogled-Chromium are found automatically). If none was, click **⬇ Download portable Chromium** (about 500 MB, unpacked into `runtime\chromium\`).
3. On **Profiles**, click **+ New**, paste a proxy or choose a location, and click **🔎 Test proxy & detect region**.
4. Click **▶ Launch Browser**. **■ Stop browser** closes the whole browser process tree.
5. Optional: on **Extensions**, install from the Chrome Web Store by URL or ID, or add unpacked folders, then tick them per profile.

A profile with a proxy is never launched unprotected: if the proxy check fails, the launch is cancelled.

Details:

- DNS: `--host-resolver-rules="MAP * ~NOTFOUND , EXCLUDE 127.0.0.1"`. WebRTC: `--force-webrtc-ip-handling-policy=disable_non_proxied_udp` plus a bundled Manifest V3 helper extension that pins `chrome.privacy.network.webRTCIPHandlingPolicy`.
- The helper applies the region at `document_start` in every frame. Chromium on Windows ignores the `TZ` variable, so the helper does the real work there.
- **Sync timezone in Web Workers** (per profile, on by default) starts workers through a small bootstrap so they report the same region. Sites whose `worker-src` policy forbids `blob:` workers fall back to the native worker automatically; switch the option off for such sites if you prefer.
- Chromium can load the very first page before a command-line extension is ready. The helper checks the open tabs once per session and reloads a page that missed the region settings.

```
MeSaved-Chromium.exe                        start the manager
MeSaved-Chromium.exe --launch "<profile>"   launch one profile without the window and wait until it closes
MeSaved-Chromium.exe --self-test            verify the build; exit code 0 on success
MeSaved-Chromium.exe --version
```

## MeSaved-Gecko

Double-click `MeSaved-Gecko.exe` and the browser opens. There is no launcher window.

On the first start a small progress window downloads the official Firefox ESR installer for 64-bit Windows from Mozilla, verifies it against Mozilla's published SHA-512 list and unpacks its `core\` folder into `runtime\gecko\`. The installer is never run: no administrator rights, nothing in `Program Files` or `AppData`.

The browser is real Firefox with its dark Proton interface, a subtle MeSaved accent and the MeSaved button next to the address bar. The button's popup has:

- **Status card:** on/off switch, exit IP, flag and city, time zone, ISP / ASN and the exit-node badge.
- **Location:** a searchable list of your proxies grouped by country. Click one and the relay switches to it while the browser keeps running. Open pages pick up the new time zone, languages and geolocation immediately; a **Reload tab** hint appears because a reload makes the page re-read everything.
- **Add proxies:** paste one or many lines in any of the formats above.
- **Profile & sync:** create or switch isolated profiles (the browser restarts into the other profile), **Sync timezone in Web Workers**, **Disable WebRTC completely**, and buttons for the Add-ons Manager and addons.mozilla.org. Any Firefox extension or local `.xpi` can be installed as usual.

While a proxy is being connected, and whenever the chosen location has no working proxy, the relay blocks all traffic instead of falling back to your own connection. Switching the toggle off is the only way to browse directly.

How it stays out of the way of your other browsers:

- Firefox is started with `MOZ_NO_REMOTE=1`, `MOZ_LEGACY_PROFILES=1` and `-no-remote -new-instance -profile "<folder>"`, so it never joins a running Firefox or Firefox Nightly and never reads `%APPDATA%\Mozilla`. Profiles live in `profiles-gecko\<name>\`.
- MeSaved writes nothing to the registry. Instead of native messaging, the toolbar extension talks to MeSaved over `127.0.0.1:<random port>` with a random token that is created for each session. Requests without the token, from web pages or for another host name are refused.
- On Windows, every MeSaved browser window gets its own taskbar identity (`MeSaved.GeckoBrowser`), relaunch command and the MeSaved icon, so it shows as a separate taskbar button and does not group with Firefox Nightly.
- When the last browser window closes, MeSaved stops the relay and the control port and exits. Nothing keeps running.

Network settings written to the profile on every start: `network.proxy.type = 1` with HTTP, HTTPS and SOCKS5 all pointing at the relay, `network.proxy.socks_remote_dns = true`, `network.dns.disablePrefetch = true`, `network.trr.mode = 5`, `media.peerconnection.ice.proxy_only_if_behind_proxy`, `default_address_only` and `no_host` all `true`, `dom.webdriver.enabled = false`, and `geo.provider.network.url` set to the region's coordinates. `distribution\policies.json` switches off telemetry, studies, Pocket, Firefox Account prompts, sponsored content and Firefox's own updater.

```
MeSaved-Gecko.exe [URL…]              open the browser
MeSaved-Gecko.exe --profile <name>    open (or create) an isolated profile
MeSaved-Gecko.exe --manager           optional window: runtime download/update, profiles, folders
MeSaved-Gecko.exe --update-runtime    replace the runtime with the latest Firefox ESR
MeSaved-Gecko.exe --self-test         verify the build without starting a browser; exit code 0 on success
MeSaved-Gecko.exe --version
```

Your own interface tweaks go in `profiles-gecko\<name>\chrome\userChrome-custom.css`; MeSaved does not overwrite that file.

## Data layout

Data is stored next to the executable when that folder is writable, otherwise in `%LOCALAPPDATA%\MeSaved`. Set `MESAVED_HOME` to choose another place.

```
data\config.json            Chromium edition: profiles, proxies, extension library
data\gecko-config.json      Gecko edition: profiles, proxies, settings
data\mesaved.log            Chromium edition log
data\mesaved-gecko.log      Gecko edition log
profiles\<id>\              Chromium profiles
profiles-gecko\<name>\      Gecko profiles
extensions\<id>\            unpacked Chrome extensions
runtime\chromium\           portable Chromium (when downloaded)
runtime\gecko\              portable Firefox ESR
```

## Building

Ready-made executables are in [`dist/`](dist) and on the Releases page.

To build on Windows 10/11 (x64) you need:

1. Rust stable from <https://rustup.rs> with the default `x86_64-pc-windows-msvc` toolchain.
2. Visual Studio 2022 Build Tools with the **Desktop development with C++** workload (MSVC linker and the Windows SDK, whose `rc.exe` embeds the icon and manifest).

Then run:

```bat
build.bat
```

It runs `cargo test`, builds `cargo build --release --bins`, copies the results to `dist\MeSaved-Chromium.exe` and `dist\MeSaved-Gecko.exe`, and runs `--self-test` on both. It stops with a non-zero exit code at the first step that fails.

`build.rs` draws the icon in code (a dark-slate shield with a globe grid, a cyan-to-emerald rim and an "MS" monogram), writes `assets\mesaved.ico` and `assets\mesaved.png`, and embeds the icon, version information and application manifest into both executables.

To cross-compile from Linux, install MinGW-w64 and run:

```bash
cargo build --release --bins --target x86_64-pc-windows-gnu
```

`.github/workflows/release.yml` builds both executables on `windows-latest` with MSVC, self-tests them and attaches them to a GitHub Release whenever a `v*` tag is pushed. It can also be started by hand.

## Testing

```bash
cargo test
```

runs the offline tests of the shared core and both editions: proxy parsing, relay forwarding through SOCKS5 and HTTP proxies with authentication, switching the relay's upstream while connections are open, GeoIP parsing and exit-node classification, launch arguments, helper-extension and `.xpi` generation, `user.js` and `policies.json`, the control port's token checks, and unpacking of the Firefox installer format.

Tests that need a browser or the network are ignored by default:

```bash
MESAVED_TEST_CHROME=/path/to/chrome cargo test --bin mesaved-chromium -- --ignored e2e_ --test-threads=1
```

```bash
MESAVED_TEST_FIREFOX=/path/to/firefox-folder cargo test --bin mesaved-gecko -- --ignored e2e_ --test-threads=1
```

They start the real browser the way MeSaved does (no automation channel) against a local test site and local test proxies, and check the region in pages and workers, DNS and WebRTC behaviour, the toolbar extension, live switching and profile isolation. `MESAVED_TEST_PROXY=<proxy>` with `cargo test -- --ignored live_lookup` runs the GeoIP lookup through a real proxy.

## Known limitations

- **Branded Google Chrome 137+ ignores `--load-extension`.** The Chromium edition warns about it; use Chromium, Ungoogled-Chromium or the portable download. Without the helper, Chrome still gets the proxy, language and WebRTC settings but not the time zone or geolocation.
- **Strict `worker-src` policies.** On sites that forbid `blob:` workers, workers start natively and report the machine's own time zone. Pages and frames are not affected.
- **A brand-new `about:blank` frame** created and read by a page in the same task can be read before the region settings reach it.
- **Gecko: Firefox's own wording stays.** MeSaved does not modify Mozilla's files, so window titles and a few dialogs still say "Mozilla Firefox", and the settings page shows the "managed by your organization" note because of `policies.json`.
- **Gecko: the interface language is English.** Sites see the region's languages, but `Intl` formatting without an explicit locale uses the browser build's `en-US`.
- **Gecko: registry.** MeSaved itself writes nothing to the registry. Firefox may keep a small per-installation note of its own under `HKCU\Software\Mozilla`, keyed to the `runtime\gecko` path; it does not change the entries of an installed Firefox or Firefox Nightly.
- **Gecko: updates** are not automatic. Run `MeSaved-Gecko.exe --update-runtime` (or use `--manager`) to move to the latest Firefox ESR.
- **One window group per profile.** Starting a profile that is already open hands the request to the running instance.
