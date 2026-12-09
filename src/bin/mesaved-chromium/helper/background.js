// MeSaved environment helper — service worker.
//
// Enforces WebRTC leak protection at the browser-settings level:
// chrome.privacy.network.webRTCIPHandlingPolicy = "disable_non_proxied_udp"
// so WebRTC never sends UDP outside the proxy and never exposes local or
// public interface addresses that bypass the proxy.
//
// It also closes a start-up race: Chromium can commit the very first page
// before a command-line extension is ready, and that page would then show the
// machine's own time zone. Once per browser session the worker looks at the
// tabs that are already open and reloads the ones that missed the shim.
"use strict";

const POLICY = "disable_non_proxied_udp";
const EXPECTED_TZ = /*__MESAVED_TZ__*/ "";
const reloaded = new Set();

function healEarlyTabs() {
  if (!EXPECTED_TZ || !chrome.scripting || !chrome.tabs) return;
  chrome.tabs.query({}, (tabs) => {
    void chrome.runtime.lastError;
    for (const tab of tabs || []) {
      if (reloaded.has(tab.id)) continue;
      chrome.scripting.executeScript(
        { target: { tabId: tab.id }, world: "MAIN", func: () => Intl.DateTimeFormat().resolvedOptions().timeZone },
        (res) => {
          // Internal pages (new tab, settings) refuse scripts: nothing to fix there.
          if (chrome.runtime.lastError || !res || !res[0] || typeof res[0].result !== "string") return;
          if (res[0].result !== EXPECTED_TZ && !reloaded.has(tab.id)) {
            reloaded.add(tab.id);
            chrome.tabs.reload(tab.id, () => void chrome.runtime.lastError);
          }
        }
      );
    }
  });
}

function healOncePerSession() {
  const session = chrome.storage && chrome.storage.session;
  const run = () => {
    healEarlyTabs();
    setTimeout(healEarlyTabs, 1500);
  };
  if (!session) return run();
  session.get("healed", (v) => {
    if (chrome.runtime.lastError || (v && v.healed)) return;
    session.set({ healed: true }, () => void chrome.runtime.lastError);
    run();
  });
}

function enforce() {
  try {
    const setting = chrome.privacy && chrome.privacy.network && chrome.privacy.network.webRTCIPHandlingPolicy;
    if (!setting) return;
    setting.get({}, (details) => {
      if (!details || details.value !== POLICY || details.levelOfControl !== "controlled_by_this_extension") {
        setting.set({ value: POLICY, scope: "regular" }, () => void chrome.runtime.lastError);
      }
    });
  } catch (_) {
    /* privacy API unavailable */
  }
}

chrome.runtime.onInstalled.addListener(enforce);
chrome.runtime.onStartup.addListener(enforce);
if (chrome.privacy && chrome.privacy.network && chrome.privacy.network.webRTCIPHandlingPolicy) {
  chrome.privacy.network.webRTCIPHandlingPolicy.onChange.addListener((d) => {
    if (d.value !== POLICY) enforce();
  });
}
enforce();
healOncePerSession();
