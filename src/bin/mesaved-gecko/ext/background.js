// MeSaved — background script of the toolbar extension.
//
// Talks to the MeSaved supervisor (MeSaved-Gecko.exe) over its loopback
// control API using the per-session bearer token from session.json, and
// keeps the browser in step with the selected location:
//   * pushes the region (timezone / languages / geolocation / worker sync)
//     to every open page and to pages opened later;
//   * rewrites Accept-Language when the region changed after launch;
//   * applies the WebRTC policy and the optional full WebRTC switch;
//   * keeps pages away from this computer and the local network while a
//     proxy is active, and away from the control API at all times;
//   * shows the exit country on the toolbar button.
"use strict";

let SESSION = null;
let STATE = null;
let launchEnv = null;
let currentEnv = null;
let registered = null;
let registeredKey = "";
let headerHook = false;
let windowRequests = null;
let failures = 0;

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

// ------------------------------------------------------- local-network guard
// Registered before anything else so no early request slips past it.
//
// Loopback, private (RFC 1918), link-local and unique-local destinations are
// cancelled for every page, frame, worker and subresource while a proxy
// carries the traffic (and while the route is still unknown). The relay
// refuses the same destinations; this rule stops them one step earlier and
// covers the one loopback address the browser does not send to the relay:
// the supervisor's control API, which only this extension may talk to, on any
// route.
const OWN_ORIGIN = browser.runtime.getURL("");

function privateV4(a, b) {
  return a === 0 || a === 10 || a === 127 || (a === 172 && b >= 16 && b <= 31) || (a === 192 && b === 168) || (a === 169 && b === 254) || a === 255;
}

// `host` is URL.hostname: lower case, IPv4 already in dotted decimal (the URL
// parser normalises 2130706433, 0x7f.1 and friends), IPv6 in brackets.
function isPrivateHost(host) {
  if (!host) return true;
  let h = host.endsWith(".") ? host.slice(0, -1) : host;
  if (h === "localhost" || h.endsWith(".localhost") || h === "localhost.localdomain" || h === "ip6-localhost" || h === "ip6-loopback") return true;
  if (h.startsWith("[")) {
    h = h.slice(1, -1).split("%")[0];
    if (h === "::1" || h === "::") return true;
    const first = parseInt(h.split(":")[0] || "0", 16);
    if ((first & 0xfe00) === 0xfc00 || (first & 0xffc0) === 0xfe80) return true;
    // IPv4 carried inside IPv6: mapped (::ffff:a.b.c.d), compatible (::a.b.c.d), NAT64 (64:ff9b::/96).
    const m = /^(?:::ffff:|::|64:ff9b::)([0-9a-f]{1,4}):([0-9a-f]{1,4})$/.exec(h);
    if (m) {
      const hi = parseInt(m[1], 16);
      return privateV4(hi >> 8, hi & 0xff);
    }
    const d = /^(?:::ffff:|::|64:ff9b::)(\d+)\.(\d+)\.\d+\.\d+$/.exec(h);
    return !!d && privateV4(Number(d[1]), Number(d[2]));
  }
  const v4 = /^(\d{1,3})\.(\d{1,3})\.(\d{1,3})\.(\d{1,3})$/.exec(h);
  return !!v4 && privateV4(Number(v4[1]), Number(v4[2]));
}

const isLoopbackHost = (host) => {
  const h = host.endsWith(".") ? host.slice(0, -1) : host;
  return h === "localhost" || h.endsWith(".localhost") || h === "[::1]" || /^127\./.test(h) || /^\[::ffff:7f[0-9a-f]{2}:/.test(h) || h === "0.0.0.0" || h === "[::]";
};

// True while requests may leave through a proxy (or the route is not known yet).
function proxyActive() {
  if (STATE) return STATE.connection.status !== "direct";
  if (SESSION) return SESSION.proxied !== false;
  return true;
}

function guardLocalNetwork(details) {
  let url;
  try {
    url = new URL(details.url);
  } catch (_) {
    return {};
  }
  const host = url.hostname;
  if (!isPrivateHost(host)) return {};
  const from = details.documentUrl || details.originUrl || "";
  if (isLoopbackHost(host)) {
    const port = Number(url.port || (url.protocol === "https:" || url.protocol === "wss:" ? 443 : 80));
    // The control API: this extension's own pages only, whatever the route.
    if (!SESSION || port === SESSION.port) {
      return from.startsWith(OWN_ORIGIN) ? {} : { cancel: true };
    }
  }
  if (!proxyActive()) return {};
  // A local address typed into the address bar goes on to the relay, which
  // answers with a page that explains the block (nothing is contacted).
  if (details.type === "main_frame") return {};
  return { cancel: true };
}

browser.webRequest.onBeforeRequest.addListener(guardLocalNetwork, { urls: ["<all_urls>", "ws://*/*", "wss://*/*"] }, ["blocking"]);

async function loadSession() {
  const res = await fetch(browser.runtime.getURL("session.json"));
  SESSION = await res.json();
  launchEnv = SESSION.env;
  currentEnv = SESSION.env;
}

async function api(method, path, body) {
  const res = await fetch(`http://127.0.0.1:${SESSION.port}${path}`, {
    method,
    cache: "no-store",
    credentials: "omit",
    headers: Object.assign(
      { Authorization: `Bearer ${SESSION.token}`, "X-MeSaved-Client": "background" },
      body === undefined ? {} : { "Content-Type": "application/json" },
    ),
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  const data = await res.json().catch(() => ({}));
  if (!res.ok) throw new Error(data.error || `HTTP ${res.status}`);
  return data;
}

// ------------------------------------------------------------------ region
const envKey = (env) => JSON.stringify([env.timezone, env.locale, env.languages, env.geolocation, env.workers]);

function pageScript(env) {
  const evt = JSON.stringify(SESSION.event);
  return `(() => { const send = () => { try { window.dispatchEvent(new CustomEvent(${evt}, { detail: ${JSON.stringify(JSON.stringify(env))} })); } catch (_) {} }; send(); window.addEventListener(${evt} + ":ready", send, { capture: true, once: true }); })();`;
}

async function applyEnv(env) {
  const key = envKey(env);
  if (key === registeredKey) return;
  registeredKey = key;
  currentEnv = env;
  // Pages opened from now on: deliver the region at document_start.
  const old = registered;
  registered = null;
  if (key !== envKey(launchEnv)) {
    try {
      registered = await browser.contentScripts.register({
        matches: ["<all_urls>"],
        js: [{ code: pageScript(env) }],
        runAt: "document_start",
        allFrames: true,
        matchAboutBlank: true,
      });
    } catch (e) {
      console.error("MeSaved: cannot register region script", e);
    }
  }
  if (old) {
    try {
      await old.unregister();
    } catch (_) {
      /* already gone */
    }
  }
  // Pages that are already open.
  try {
    const tabs = await browser.tabs.query({});
    await Promise.all(tabs.map((t) => browser.tabs.sendMessage(t.id, { mesavedEnv: env }).catch(() => {})));
  } catch (_) {
    /* no tabs */
  }
  syncHeaderHook();
}

// Accept-Language comes from intl.accept_languages (set at launch). After a
// live switch to another region the header is rewritten to match.
function onBeforeSendHeaders(details) {
  if (!currentEnv || !launchEnv) return {};
  const want = currentEnv.accept_language;
  const base = launchEnv.accept_language;
  if (want === base) return {};
  let changed = false;
  for (const h of details.requestHeaders) {
    if (h.name.toLowerCase() === "accept-language" && h.value === base) {
      h.value = want;
      changed = true;
    }
  }
  return changed ? { requestHeaders: details.requestHeaders } : {};
}

function syncHeaderHook() {
  const need = !!currentEnv && !!launchEnv && currentEnv.accept_language !== launchEnv.accept_language;
  if (need && !headerHook) {
    browser.webRequest.onBeforeSendHeaders.addListener(onBeforeSendHeaders, { urls: ["<all_urls>"] }, ["blocking", "requestHeaders"]);
    headerHook = true;
  } else if (!need && headerHook) {
    browser.webRequest.onBeforeSendHeaders.removeListener(onBeforeSendHeaders);
    headerHook = false;
  }
}

// ------------------------------------------------------------------ WebRTC
let webrtcApplied = null;
async function applyWebrtc(disabled) {
  if (webrtcApplied === disabled) return;
  webrtcApplied = disabled;
  try {
    await browser.privacy.network.webRTCIPHandlingPolicy.set({ value: "disable_non_proxied_udp" });
    await browser.privacy.network.peerConnectionEnabled.set({ value: !disabled });
  } catch (e) {
    console.error("MeSaved: cannot apply WebRTC policy", e);
  }
}

// ------------------------------------------------------------------ toolbar
const CLASS_COLORS = {
  residential: "#22c55e",
  mobile: "#22d3ee",
  datacenter: "#f59e0b",
  flagged: "#ef4444",
  unknown: "#8f8f9d",
};

function updateButton(st) {
  const c = st ? st.connection : null;
  let text = "";
  let color = "#8f8f9d";
  let title = "MeSaved — location";
  if (!st) {
    text = "!";
    color = "#ef4444";
    title = "MeSaved — the supervisor is not running";
  } else if (c.status === "connected" && st.exit) {
    text = st.exit.country_code || "ON";
    color = CLASS_COLORS[st.exit.class] || CLASS_COLORS.unknown;
    const place = [st.exit.city, st.exit.country].filter(Boolean).join(", ");
    title = `MeSaved — ${place || "connected"} (${st.exit.ip})`;
  } else if (c.status === "connecting") {
    text = "…";
    title = "MeSaved — connecting…";
  } else if (c.status === "blocked") {
    text = "!";
    color = "#ef4444";
    title = `MeSaved — traffic blocked: ${c.message || "no working proxy"}`;
  } else {
    title = "MeSaved — direct connection (no proxy)";
  }
  browser.browserAction.setBadgeText({ text });
  browser.browserAction.setBadgeBackgroundColor({ color });
  if (browser.browserAction.setBadgeTextColor) browser.browserAction.setBadgeTextColor({ color: "#0b0b10" });
  browser.browserAction.setTitle({ title });
}

// ------------------------------------------------------------------ loop
async function apply(st) {
  STATE = st;
  updateButton(st);
  await applyWebrtc(!!st.settings.webrtc_disabled);
  await applyEnv(st.env);
  if (windowRequests !== null && st.window_requests > windowRequests) {
    browser.windows.create({}).catch(() => {});
  }
  windowRequests = st.window_requests;
}

async function loop() {
  let rev = 0;
  for (;;) {
    try {
      const st = await api("GET", `/api/state?since=${rev}&wait=25`);
      failures = 0;
      rev = st.rev;
      await apply(st);
    } catch (e) {
      failures += 1;
      if (failures === 3) {
        STATE = null;
        updateButton(null);
      }
      rev = 0;
      await sleep(Math.min(1000 * failures, 5000));
    }
  }
}

browser.runtime.onMessage.addListener((msg) => {
  if (msg && msg.mesavedOpenAddons) {
    // about:addons cannot be opened with tabs.create; the options page lives there.
    return browser.runtime.openOptionsPage();
  }
  return undefined;
});

loadSession()
  .then(loop)
  .catch((e) => console.error("MeSaved: cannot start", e));
