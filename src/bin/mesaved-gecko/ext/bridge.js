// MeSaved — isolated content script (document_start, all frames).
// Forwards region updates from the background script to the MAIN-world shim
// over the session's private event channel. Carries no secrets.
(() => {
  "use strict";
  const EVT = /*__MESAVED_EVENT__*/ null;
  if (typeof EVT !== "string") return;
  let last = null;
  const send = () => {
    if (!last) return;
    try {
      window.dispatchEvent(new CustomEvent(EVT, { detail: JSON.stringify(last) }));
    } catch (_) {
      /* page is going away */
    }
  };
  window.addEventListener(EVT + ":ready", send, true);
  browser.runtime.onMessage.addListener((msg) => {
    if (msg && msg.mesavedEnv && typeof msg.mesavedEnv === "object") {
      last = msg.mesavedEnv;
      send();
    }
  });
})();
