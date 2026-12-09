// MeSaved environment helper — service worker.
//
// Enforces WebRTC leak protection at the browser-settings level:
// chrome.privacy.network.webRTCIPHandlingPolicy = "disable_non_proxied_udp"
// so WebRTC never sends UDP outside the proxy and never exposes local or
// public interface addresses that bypass the proxy.
"use strict";

const POLICY = "disable_non_proxied_udp";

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
