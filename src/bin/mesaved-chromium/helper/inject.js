// MeSaved environment helper — MAIN-world content script (document_start).
//
// Aligns the page-visible environment with the proxy region chosen for this
// profile so localized storefronts render exactly as they would for a local
// visitor:
//   * timezone: Intl.DateTimeFormat defaults, Date local-time getters/setters,
//     Date#getTimezoneOffset, Date#toString family, Date.parse / new Date(...)
//     for local-time inputs and Temporal.Now (when available);
//   * language: navigator.language / navigator.languages (only if they differ);
//   * geolocation: navigator.geolocation returns the region's coordinates;
//   * workers: Worker / SharedWorker scripts are started through a tiny Blob
//     bootstrap that applies this same shim first, so background threads see
//     the same timezone and languages as the page (Chromium on Windows ignores
//     the TZ variable, so without this workers would report the host zone).
//
// The configuration below is injected by MeSaved when the profile launches.
(() => {
  "use strict";
  const CFG = /*__MESAVED_CONFIG__*/ null;
  if (!CFG) return;

  const mesavedEnv = /*__MESAVED_SHIM__*/ null;
  mesavedEnv(CFG, null);
})();
