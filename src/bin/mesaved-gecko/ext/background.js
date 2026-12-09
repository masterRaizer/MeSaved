// MeSaved — background script of the toolbar extension.
//
// Talks to the MeSaved supervisor (MeSaved-Gecko.exe) over its loopback
// control API using the per-session bearer token from session.json, and
// keeps the browser in step with the selected location:
//   * pushes the region (timezone / languages / geolocation / worker sync)
//     to every open page and to pages opened later;
//   * rewrites Accept-Language when the region changed after launch;
//   * applies the WebRTC policy and the optional full WebRTC switch;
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
