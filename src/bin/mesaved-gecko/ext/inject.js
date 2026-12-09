// MeSaved — MAIN-world content script (document_start, all frames).
//
// Installs the shared environment shim with the region this session was
// launched with, then listens on a per-session private event channel so the
// toolbar extension can re-point already-open pages when the proxy location
// is switched live. The placeholders are filled in when MeSaved builds the
// package for a launch.
(() => {
  "use strict";
  const CFG = /*__MESAVED_CONFIG__*/ null;
  if (!CFG) return;
  const EVT = /*__MESAVED_EVENT__*/ null;
  // Natives are captured before any page script can replace them.
  const addListener = EventTarget.prototype.addEventListener;
  const dispatch = EventTarget.prototype.dispatchEvent;
  const NativeEvent = Event;
  const parse = JSON.parse;

  const mesavedEnv = /*__MESAVED_SHIM__*/ null;
  const api = mesavedEnv(CFG, null);
  if (!api || typeof EVT !== "string") return;

  Reflect.apply(addListener, window, [
    EVT,
    (e) => {
      try {
        e.stopImmediatePropagation();
        if (typeof e.detail === "string") api.update(parse(e.detail));
      } catch (_) {
        /* ignore malformed updates */
      }
    },
    true,
  ]);
  try {
    // Ask the isolated bridge for the current region (it may differ from the
    // launch region after a live switch).
    Reflect.apply(dispatch, window, [new NativeEvent(EVT + ":ready")]);
  } catch (_) {
    /* the bridge also pushes on its own */
  }
})();
