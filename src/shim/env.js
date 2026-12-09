// MeSaved environment shim (shared by the Chromium helper extension and the
// Gecko toolbar extension). One self-contained function with no free
// variables, so it can be serialised into Web Worker bootstraps.
//
//   CFG  = { timezone, locale, languages, geolocation, workers, live }
//   BOOT = null on pages, { url, module, alive } inside a bootstrapped worker
//
// Returns { update(cfg) } so a host can re-point the already-installed shim
// at a new region without reloading the page (used for live proxy switching).
function mesavedEnv(CFG, BOOT) {
  "use strict";
  if (globalThis.__mesavedEnvApplied) return;
  const SHIM_SOURCE = Function.prototype.toString.call(mesavedEnv);
  try {
    Object.defineProperty(globalThis, "__mesavedEnvApplied", { value: true, enumerable: false });
  } catch (_) {
    /* frozen global: still apply */
  }

  const defineMethod = (obj, name, fn) => {
    try {
      Object.defineProperty(obj, name, { value: fn, writable: true, configurable: true, enumerable: false });
    } catch (_) {
      /* ignore non-configurable */
    }
  };

  // ------------------------------------------------------------------ timezone
  // Current settings. They are variables (not constants) so `update()` can
  // re-point an installed shim at another region.
  let CUR = CFG;
  let TZ = typeof CFG.timezone === "string" ? CFG.timezone : "";
  let LOCALE = typeof CFG.locale === "string" && CFG.locale ? CFG.locale : undefined;
  const NDate = Date;
  const NDTF = Intl.DateTimeFormat;
  const zoneOk = (tz) => {
    try {
      new NDTF("en-US", { timeZone: tz });
      return typeof tz === "string" && tz.length > 0;
    } catch (_) {
      return false;
    }
  };
  // Zone the engine itself reports (the host zone, or TZ where honoured).
  let NATIVE_TZ = "";
  try {
    NATIVE_TZ = new NDTF().resolvedOptions().timeZone;
  } catch (_) {
    /* keep empty */
  }
  // `live` hosts (the Gecko edition switches proxies while pages are open)
  // install the wrapper even without a region, pointed at the native zone,
  // so a later update() can move already-open pages to the new region.
  if (!zoneOk(TZ) && CFG.live === true && zoneOk(NATIVE_TZ)) TZ = NATIVE_TZ;
  const tzValid = zoneOk(TZ);
  let setZone = null;

  if (tzValid) {
    const P = NDate.prototype;
    const nat = {};
    for (const k of Object.getOwnPropertyNames(P)) {
      const d = Object.getOwnPropertyDescriptor(P, k);
      if (d && typeof d.value === "function") nat[k] = d.value;
    }
    const nativeParse = NDate.parse;
    const call = (fn, self, ...a) => Reflect.apply(fn, self, a);
    const tv = (d) => call(nat.getTime, d);

    const makePartsFmt = () =>
      new NDTF("en-US", {
        timeZone: TZ,
        hourCycle: "h23",
        era: "short",
        year: "numeric",
        month: "numeric",
        day: "numeric",
        hour: "numeric",
        minute: "numeric",
        second: "numeric",
      });
    let partsFmt = makePartsFmt();

    // Offset of TZ at instant `ms`, in minutes EAST of UTC (e.g. +180 for Istanbul).
    const cache = new Map();
    const offsetAt = (ms) => {
      const key = Math.floor(ms / 900000);
      const hit = cache.get(key);
      if (hit !== undefined) return hit;
      const f = {};
      for (const p of partsFmt.formatToParts(new NDate(ms))) f[p.type] = p.value;
      let year = parseInt(f.year, 10);
      if (f.era && /^(B|BC|BCE)$/i.test(f.era.replace(/\./g, ""))) year = 1 - year;
      const wall = new NDate(0);
      call(nat.setUTCFullYear, wall, year, parseInt(f.month, 10) - 1, parseInt(f.day, 10));
      call(nat.setUTCHours, wall, parseInt(f.hour, 10) % 24, parseInt(f.minute, 10), parseInt(f.second, 10), 0);
      const floorSec = ms - (((ms % 1000) + 1000) % 1000);
      const off = Math.round((tv(wall) - floorSec) / 60000);
      if (cache.size > 4096) cache.clear();
      cache.set(key, off);
      return off;
    };
    // Wall-clock milliseconds (as if UTC) for a real instant.
    const toWall = (ms) => ms + offsetAt(ms) * 60000;
    // Real instant for a wall-clock time in TZ (DST gaps resolve forward, overlaps to the earlier offset).
    const fromWall = (wallMs) => {
      if (!Number.isFinite(wallMs)) return NaN;
      const before = offsetAt(wallMs - 86400000);
      const after = offsetAt(wallMs + 86400000);
      let best = NaN;
      for (const o of before === after ? [before] : [before, after]) {
        const c = wallMs - o * 60000;
        if (offsetAt(c) === o && !(c >= best)) best = c;
      }
      // Wall time inside a DST gap: use the offset in effect before the transition.
      return Number.isNaN(best) ? wallMs - before * 60000 : best;
    };
    const wallDate = (self) => new NDate(toWall(tv(self)));
    const clip = (t) => (Number.isFinite(t) && Math.abs(t) <= 8.64e15 ? Math.trunc(t) + 0 : NaN);

    // --- local getters
    const getters = {
      getFullYear: "getUTCFullYear",
      getMonth: "getUTCMonth",
      getDate: "getUTCDate",
      getDay: "getUTCDay",
      getHours: "getUTCHours",
      getMinutes: "getUTCMinutes",
      getSeconds: "getUTCSeconds",
      getMilliseconds: "getUTCMilliseconds",
    };
    for (const [local, utc] of Object.entries(getters)) {
      const u = nat[utc];
      defineMethod(P, local, {
        [local]() {
          const t = tv(this);
          if (Number.isNaN(t)) return NaN;
          return call(u, new NDate(toWall(t)));
        },
      }[local]);
    }
    if (nat.getYear) {
      defineMethod(P, "getYear", function getYear() {
        const y = call(P.getFullYear, this);
        return Number.isNaN(y) ? NaN : y - 1900;
      });
    }
    defineMethod(P, "getTimezoneOffset", function getTimezoneOffset() {
      const t = tv(this);
      if (Number.isNaN(t)) return NaN;
      return -offsetAt(t) + 0;
    });

    // --- local setters
    const setters = {
      setFullYear: "setUTCFullYear",
      setMonth: "setUTCMonth",
      setDate: "setUTCDate",
      setHours: "setUTCHours",
      setMinutes: "setUTCMinutes",
      setSeconds: "setUTCSeconds",
      setMilliseconds: "setUTCMilliseconds",
    };
    for (const [local, utc] of Object.entries(setters)) {
      const u = nat[utc];
      defineMethod(P, local, {
        [local](...args) {
          const t = tv(this);
          if (Number.isNaN(t) && local !== "setFullYear") {
            // Spec: still coerce arguments, result stays NaN.
            for (const a of args) Number(a);
            return NaN;
          }
          const w = new NDate(Number.isNaN(t) ? 0 : toWall(t));
          const wallResult = Reflect.apply(u, w, args);
          const result = clip(fromWall(wallResult));
          call(nat.setTime, this, result);
          return result;
        },
      }[local]);
    }
    if (nat.setYear) {
      defineMethod(P, "setYear", function setYear(y) {
        let yr = Number(y);
        if (Number.isNaN(yr)) {
          call(nat.setTime, this, NaN);
          return NaN;
        }
        yr = Math.trunc(yr);
        if (yr >= 0 && yr <= 99) yr += 1900;
        return call(P.setFullYear, this, yr);
      });
    }

    // --- string conversions
    const DAYS = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const MONTHS = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    const pad = (n, w = 2) => String(n).padStart(w, "0");
    const yearStr = (y) => (y < 0 ? "-" + pad(-y, 6) : pad(y, 4));
    const makeLongNameFmt = () => {
      try {
        return new NDTF(LOCALE, { timeZone: TZ, timeZoneName: "long" });
      } catch (_) {
        return new NDTF("en-US", { timeZone: TZ, timeZoneName: "long" });
      }
    };
    let longNameFmt = makeLongNameFmt();
    setZone = (tz, locale) => {
      if (!zoneOk(tz)) return;
      TZ = tz;
      LOCALE = typeof locale === "string" && locale ? locale : undefined;
      partsFmt = makePartsFmt();
      longNameFmt = makeLongNameFmt();
      cache.clear();
    };
    const tzLongName = (t) => {
      const p = longNameFmt.formatToParts(new NDate(t)).find((x) => x.type === "timeZoneName");
      return p ? p.value : TZ;
    };
    const gmt = (offMin) => {
      const sign = offMin >= 0 ? "+" : "-";
      const a = Math.abs(offMin);
      return "GMT" + sign + pad(Math.floor(a / 60)) + pad(a % 60);
    };
    const dateString = (t) => {
      const w = new NDate(toWall(t));
      return DAYS[call(nat.getUTCDay, w)] + " " + MONTHS[call(nat.getUTCMonth, w)] + " " + pad(call(nat.getUTCDate, w)) + " " + yearStr(call(nat.getUTCFullYear, w));
    };
    const timeString = (t) => {
      const w = new NDate(toWall(t));
      return pad(call(nat.getUTCHours, w)) + ":" + pad(call(nat.getUTCMinutes, w)) + ":" + pad(call(nat.getUTCSeconds, w)) + " " + gmt(offsetAt(t)) + " (" + tzLongName(t) + ")";
    };
    defineMethod(P, "toString", function toString() {
      const t = tv(this);
      return Number.isNaN(t) ? "Invalid Date" : dateString(t) + " " + timeString(t);
    });
    defineMethod(P, "toDateString", function toDateString() {
      const t = tv(this);
      return Number.isNaN(t) ? "Invalid Date" : dateString(t);
    });
    defineMethod(P, "toTimeString", function toTimeString() {
      const t = tv(this);
      return Number.isNaN(t) ? "Invalid Date" : timeString(t);
    });

    // Options object that inherits everything from the caller's options but
    // defaults timeZone to the region's zone.
    const withZone = (options) => {
      if (options === undefined) return { timeZone: TZ };
      if (options === null) return options; // native code throws the proper TypeError
      const o = Object(options);
      if (o.timeZone !== undefined) return options;
      return Object.create(o, { timeZone: { value: TZ, enumerable: true } });
    };
    for (const k of ["toLocaleString", "toLocaleDateString", "toLocaleTimeString"]) {
      const n = nat[k];
      defineMethod(P, k, {
        [k](locales, options) {
          return call(n, this, locales, withZone(options));
        },
      }[k]);
    }

    // --- Intl.DateTimeFormat default zone
    const DTF = new Proxy(NDTF, {
      construct(target, args, newTarget) {
        const a = [args[0], withZone(args[1])];
        return Reflect.construct(target, a, newTarget === DTF ? target : newTarget);
      },
      apply(target, thisArg, args) {
        return Reflect.apply(target, thisArg, [args[0], withZone(args[1])]);
      },
    });
    defineMethod(NDTF.prototype, "constructor", DTF);
    defineMethod(Intl, "DateTimeFormat", DTF);

    // --- Date constructor / Date.parse for local-time inputs
    const hasExplicitZone = (s) =>
      /(\dZ\b|\d\s*[+-]\d{2}:?\d{2}\s*(\(.*\))?\s*$|\b(UTC|GMT|UT|[ECMP][SD]T)\b|\bZ$)/i.test(s);
    const isoDateOnly = (s) => /^\s*([+-]\d{6}|\d{4})(-\d{2}(-\d{2})?)?\s*$/.test(s);
    const parseLocal = (str) => {
      const s = String(str);
      const n = call(nativeParse, NDate, s);
      if (Number.isNaN(n) || hasExplicitZone(s) || isoDateOnly(s)) return n;
      // The engine interpreted the string in the host zone: re-read its wall
      // clock with the native local getters and re-interpret it in TZ.
      const h = new NDate(n);
      const wall = new NDate(0);
      call(nat.setUTCFullYear, wall, call(nat.getFullYear, h), call(nat.getMonth, h), call(nat.getDate, h));
      call(nat.setUTCHours, wall, call(nat.getHours, h), call(nat.getMinutes, h), call(nat.getSeconds, h), call(nat.getMilliseconds, h));
      return clip(fromWall(tv(wall)));
    };
    const fromComponents = (args) => {
      const n = args.map(Number);
      for (let i = 0; i < n.length && i < 7; i++) if (!Number.isFinite(n[i])) return NaN;
      let [y, m, d = 1, hh = 0, mi = 0, ss = 0, ms = 0] = n;
      y = Math.trunc(y);
      if (y >= 0 && y <= 99) y += 1900;
      const wall = new NDate(0);
      call(nat.setUTCFullYear, wall, y, m, d);
      call(nat.setUTCHours, wall, hh, mi, ss, ms);
      return clip(fromWall(tv(wall)));
    };
    const DateProxy = new Proxy(NDate, {
      apply() {
        return call(P.toString, new NDate());
      },
      construct(target, args, newTarget) {
        const nt = newTarget === DateProxy ? target : newTarget;
        if (args.length >= 2) return Reflect.construct(target, [fromComponents(args)], nt);
        if (args.length === 1 && typeof args[0] === "string") return Reflect.construct(target, [parseLocal(args[0])], nt);
        return Reflect.construct(target, args, nt);
      },
    });
    defineMethod(NDate, "parse", function parse(s) {
      return parseLocal(s);
    });
    defineMethod(P, "constructor", DateProxy);
    defineMethod(globalThis, "Date", DateProxy);

    // --- Temporal (if shipped by this Chromium)
    const T = globalThis.Temporal;
    if (T && T.Now) {
      const N = T.Now;
      defineMethod(N, "timeZoneId", function timeZoneId() {
        return TZ;
      });
      for (const k of ["zonedDateTimeISO", "plainDateTimeISO", "plainDateISO", "plainTimeISO"]) {
        const orig = N[k];
        if (typeof orig === "function") {
          defineMethod(N, k, {
            [k](tz) {
              return Reflect.apply(orig, N, [tz === undefined ? TZ : tz]);
            },
          }[k]);
        }
      }
    }
  }

  // ------------------------------------------------------------------ language
  // navigator.language(s) normally already match (--lang / intl.accept_languages);
  // the getters are only installed when they do not, e.g. after a live switch.
  let LANGS = null;
  let frozenLangs = null;
  const langHooked = { language: false, languages: false };
  const setLangs = (list, locale) => {
    const next = Array.isArray(list) && list.length ? list.map(String) : typeof locale === "string" && locale ? [locale] : null;
    if (!next || !globalThis.navigator) return;
    LANGS = next;
    frozenLangs = Object.freeze(next.slice());
    const NavProto = Object.getPrototypeOf(navigator);
    const hook = (name, fn) => {
      try {
        Object.defineProperty(NavProto, name, { get: fn, configurable: true, enumerable: true });
        langHooked[name] = true;
      } catch (_) {
        /* ignore */
      }
    };
    try {
      if (!langHooked.language && navigator.language !== LANGS[0]) {
        hook("language", { language: function () { return LANGS[0]; } }.language);
      }
      const cur = navigator.languages;
      if (!langHooked.languages && (!cur || Array.prototype.join.call(cur, ",") !== LANGS.join(","))) {
        hook("languages", { languages: function () { return frozenLangs; } }.languages);
      }
    } catch (_) {
      /* ignore */
    }
  };
  setLangs(CFG.languages, LOCALE);

  // --------------------------------------------------------------- geolocation
  // `null` leaves the browser's own provider alone (Gecko gets its position
  // from geo.provider.network.url); a point installs the override.
  let G = null;
  let geoInstalled = false;
  const validPoint = (g) => !!g && Number.isFinite(g.latitude) && Number.isFinite(g.longitude);
  const installGeo = () => {
    if (geoInstalled || !globalThis.navigator || !navigator.geolocation) return;
    geoInstalled = true;
    const geo = navigator.geolocation;
    const GeoProto = Object.getPrototypeOf(geo);
    // Natives are kept for `G === null` (back on the direct connection).
    const natGet = GeoProto.getCurrentPosition;
    const natWatch = GeoProto.watchPosition;
    const natClear = GeoProto.clearWatch;
    const CoordsProto = globalThis.GeolocationCoordinates ? GeolocationCoordinates.prototype : Object.prototype;
    const PosProto = globalThis.GeolocationPosition ? GeolocationPosition.prototype : Object.prototype;
    const ro = (v) => ({ value: v, enumerable: true });
    const makePosition = () => {
      // Tiny jitter (< 3 m) like a real fix, stable within a session.
      const coords = Object.create(CoordsProto, {
        latitude: ro(G.latitude),
        longitude: ro(G.longitude),
        accuracy: ro(Number.isFinite(G.accuracy) ? G.accuracy : 50),
        altitude: ro(null),
        altitudeAccuracy: ro(null),
        heading: ro(null),
        speed: ro(null),
      });
      defineMethod(coords, "toJSON", function toJSON() {
        return {
          latitude: this.latitude,
          longitude: this.longitude,
          accuracy: this.accuracy,
          altitude: null,
          altitudeAccuracy: null,
          heading: null,
          speed: null,
        };
      });
      const pos = Object.create(PosProto, { coords: ro(coords), timestamp: ro(NDate.now()) });
      defineMethod(pos, "toJSON", function toJSON() {
        return { coords: coords.toJSON(), timestamp: this.timestamp };
      });
      return pos;
    };
    let nextWatch = 1;
    const watches = new Map();
    const deliver = (success) => {
      if (typeof success === "function") {
        setTimeout(() => {
          try {
            success(makePosition());
          } catch (e) {
            setTimeout(() => {
              throw e;
            });
          }
        }, 20 + Math.floor(Math.random() * 60));
      }
    };
    defineMethod(GeoProto, "getCurrentPosition", function getCurrentPosition(success, error, options) {
      if (!G) return Reflect.apply(natGet, this, arguments);
      if (typeof success !== "function") throw new TypeError("Failed to execute 'getCurrentPosition' on 'Geolocation': parameter 1 is not of type 'Function'.");
      void error;
      void options;
      deliver(success);
    });
    defineMethod(GeoProto, "watchPosition", function watchPosition(success, error, options) {
      if (!G) return Reflect.apply(natWatch, this, arguments);
      if (typeof success !== "function") throw new TypeError("Failed to execute 'watchPosition' on 'Geolocation': parameter 1 is not of type 'Function'.");
      void error;
      void options;
      const id = nextWatch++;
      watches.set(id, success);
      deliver(success);
      return id;
    });
    defineMethod(GeoProto, "clearWatch", function clearWatch(id) {
      if (!watches.delete(id)) return Reflect.apply(natClear, this, arguments);
    });
  };
  const setGeo = (g) => {
    if (!validPoint(g)) return;
    G = g;
    installGeo();
  };
  setGeo(CFG.geolocation);

  // ------------------------------------------------------------------- workers
  let workersInstalled = false;
  const installWorkers = () => {
    if (workersInstalled) return;
    workersInstalled = true;
    const GS = globalThis;
    const NURL = GS.URL;
    const NBlob = GS.Blob;
    const createURL = NURL && NURL.createObjectURL;
    const revokeURL = NURL && NURL.revokeObjectURL;
    const BASE = BOOT && typeof BOOT.url === "string" ? BOOT.url : null;
    const baseHref = () => {
      if (BASE) return BASE;
      try {
        return document.baseURI;
      } catch (_) {
        return GS.location.href;
      }
    };
    const json = (v) => JSON.stringify(v).replace(/</g, "\\u003c");
    // Workers are bootstrapped with the settings current at their creation;
    // a geolocation point is page-only, so it is left out.
    const cfgJson = () => json(Object.assign({}, CUR, { geolocation: null }));
    const blobURL = (source) => Reflect.apply(createURL, NURL, [new NBlob([source], { type: "text/javascript" })]);
    // Classic workers: shim, then importScripts(real script) — synchronous, so
    // the worker's message queue behaves exactly as without the bootstrap.
    // Module workers: two static imports (shim module first, then the real
    // module) so evaluation order is guaranteed without top-level await,
    // which would drop messages posted before the module finished loading.
    const bootstrap = (url, module, alive) => {
      const shim = "(" + SHIM_SOURCE + ")(" + cfgJson() + "," + json({ url, module, alive }) + ");\n";
      if (!module) return blobURL(shim + "importScripts(" + json(url) + ");\n");
      return blobURL("import " + json(blobURL(shim)) + ";\nimport " + json(url) + ";\n");
    };

    // Whether this document's Content-Security-Policy lets blob: workers
    // start. A refused worker fails asynchronously, so the first dedicated
    // worker is "guarded": messages are held until it proves it started and,
    // if the policy refused it, a native worker transparently takes over.
    const UNKNOWN = 0;
    const ALLOWED = 1;
    const BLOCKED = 2;
    let blobStatus = UNKNOWN;
    if (!BASE && GS.document && typeof document.addEventListener === "function") {
      document.addEventListener(
        "securitypolicyviolation",
        (e) => {
          if (String(e.blockedURI || "").startsWith("blob") && /^(worker|child|script|default)-src/.test(String(e.effectiveDirective || e.violatedDirective || ""))) {
            blobStatus = BLOCKED;
          }
        },
        true,
      );
    }
    const isLoadFailure = (e) => !(GS.ErrorEvent && e instanceof GS.ErrorEvent) || (!e.message && !e.filename);

    const guard = (w, token, makeNative) => {
      const WP = Object.getPrototypeOf(w);
      const post = WP.postMessage;
      const term = WP.terminate;
      const queue = [];
      let state = "pending";
      let native = null;
      let timer = 0;
      const own = (name, fn) => Object.defineProperty(w, name, { value: fn, writable: true, configurable: true, enumerable: false });
      const settle = () => {
        clearTimeout(timer);
        w.removeEventListener("message", onMessage);
        w.removeEventListener("error", onError);
      };
      const started = () => {
        if (state !== "pending") return;
        state = "blob";
        if (blobStatus === UNKNOWN) blobStatus = ALLOWED;
        settle();
        delete w.postMessage;
        delete w.terminate;
        for (const a of queue.splice(0)) Reflect.apply(post, w, a);
      };
      const onMessage = (e) => {
        if (e.data && e.data.__mesavedAlive === token) {
          e.stopImmediatePropagation();
          started();
        }
      };
      const onError = (e) => {
        if (state !== "pending" || !isLoadFailure(e)) return;
        // Refused by the page's CSP: hide the failure and run the real script natively.
        e.stopImmediatePropagation();
        e.preventDefault();
        blobStatus = BLOCKED;
        settle();
        try {
          native = makeNative();
        } catch (err) {
          state = "dead";
          w.dispatchEvent(new Event("error"));
          return;
        }
        state = "native";
        native.addEventListener("message", (m) => {
          w.dispatchEvent(new MessageEvent("message", { data: m.data, origin: m.origin, lastEventId: m.lastEventId, source: m.source, ports: Array.from(m.ports || []) }));
        });
        native.addEventListener("messageerror", (m) => {
          w.dispatchEvent(new MessageEvent("messageerror", { data: m.data, origin: m.origin }));
        });
        native.addEventListener("error", (x) => {
          const init = { message: x.message, filename: x.filename, lineno: x.lineno, colno: x.colno, error: x.error, cancelable: true };
          const copy = GS.ErrorEvent ? new GS.ErrorEvent("error", init) : new Event("error", { cancelable: true });
          if (!w.dispatchEvent(copy)) x.preventDefault();
        });
        for (const a of queue.splice(0)) Reflect.apply(post, native, a);
      };
      // Registered before the page can add its own listeners, so the page
      // never observes the handshake or the refused bootstrap.
      w.addEventListener("message", onMessage);
      w.addEventListener("error", onError);
      own("postMessage", function postMessage(...a) {
        if (state === "pending") queue.push(a);
        else if (state === "native") Reflect.apply(post, native, a);
        else if (state === "blob") Reflect.apply(post, w, a);
      });
      own("terminate", function terminate() {
        queue.length = 0;
        if (state === "native") Reflect.apply(term, native, []);
        Reflect.apply(term, w, []);
        if (state === "pending") {
          state = "dead";
          settle();
        }
      });
      // A worker that neither reports in nor fails (e.g. slow script fetch
      // before the handshake could run) is treated as started.
      timer = setTimeout(started, 4000);
    };

    // SharedWorker ports cannot be re-routed after the fact, so while the
    // policy is unknown a SharedWorker starts natively and a throw-away
    // dedicated worker settles the question for the next one.
    let probing = false;
    const probe = (NativeWorker) => {
      if (probing || blobStatus !== UNKNOWN || typeof NativeWorker !== "function") return;
      probing = true;
      try {
        const p = new NativeWorker(blobURL("postMessage(1);"));
        const done = (status) => {
          if (blobStatus === UNKNOWN) blobStatus = status;
          p.terminate();
        };
        p.addEventListener("message", () => done(ALLOWED));
        p.addEventListener("error", (e) => {
          e.preventDefault();
          done(BLOCKED);
        });
      } catch (_) {
        blobStatus = BLOCKED;
      }
    };

    const NativeWorker = GS.Worker;
    const wrapWorkerCtor = (name, shared) => {
      const Native = GS[name];
      if (typeof Native !== "function" || !createURL || typeof NBlob !== "function") return;
      const sharedCache = new Map();
      const W = new Proxy(Native, {
        construct(target, args, newTarget) {
          const nt = newTarget === W ? target : newTarget;
          const makeNative = () => Reflect.construct(target, args, nt);
          if (CUR.workers === false || blobStatus === BLOCKED || args.length < 1) return makeNative();
          let url = null;
          try {
            url = new NURL(String(args[0]), baseHref()).href;
          } catch (_) {
            url = null;
          }
          // data:, file: etc. keep their native (opaque-origin) semantics.
          if (!url || !/^(https?|blob):/i.test(url)) return makeNative();
          const opts = args[1];
          const module = opts !== null && typeof opts === "object" && opts.type === "module";
          const rest = Array.prototype.slice.call(args, 1);
          try {
            if (shared) {
              if (blobStatus !== ALLOWED) {
                probe(NativeWorker);
                return makeNative();
              }
              const key = url + (module ? "|module" : "|classic");
              let boot = sharedCache.get(key);
              if (!boot) {
                boot = bootstrap(url, module, null);
                sharedCache.set(key, boot);
              }
              return Reflect.construct(target, [boot].concat(rest), nt);
            }
            const guarded = blobStatus === UNKNOWN;
            const token = guarded ? Math.random().toString(36).slice(2) + Date.now().toString(36) : null;
            const boot = bootstrap(url, module, token);
            setTimeout(() => Reflect.apply(revokeURL, NURL, [boot]), 60000);
            const w = Reflect.construct(target, [boot].concat(rest), nt);
            if (guarded) guard(w, token, makeNative);
            return w;
          } catch (_) {
            // Refused synchronously (Trusted Types, some CSP implementations).
            blobStatus = BLOCKED;
            return makeNative();
          }
        },
      });
      defineMethod(Native.prototype, "constructor", W);
      defineMethod(GS, name, W);
    };
    wrapWorkerCtor("Worker", false);
    wrapWorkerCtor("SharedWorker", true);

    // Tell a guarding parent that this bootstrapped worker is running.
    if (BOOT && BOOT.alive && typeof GS.postMessage === "function") {
      try {
        GS.postMessage({ __mesavedAlive: BOOT.alive });
      } catch (_) {
        /* ignore */
      }
    }

    // Inside a bootstrapped worker the global's URL is the blob: bootstrap;
    // make relative URLs and `location` behave as for the real script URL.
    if (BASE) {
      const res = (u) => {
        try {
          return new NURL(String(u), BASE).href;
        } catch (_) {
          return u;
        }
      };
      if (typeof GS.importScripts === "function") {
        const nativeImport = GS.importScripts;
        defineMethod(GS, "importScripts", function importScripts(...urls) {
          return Reflect.apply(nativeImport, this, urls.map(res));
        });
      }
      if (typeof GS.fetch === "function") {
        const nativeFetch = GS.fetch;
        defineMethod(GS, "fetch", function fetch(input, ...rest) {
          const i = typeof input === "string" || input instanceof NURL ? res(input) : input;
          return Reflect.apply(nativeFetch, this, [i].concat(rest));
        });
      }
      if (GS.XMLHttpRequest && GS.XMLHttpRequest.prototype.open) {
        const XP = GS.XMLHttpRequest.prototype;
        const nativeOpen = XP.open;
        defineMethod(XP, "open", function open(method, url, ...rest) {
          return Reflect.apply(nativeOpen, this, [method, res(url)].concat(rest));
        });
      }
      try {
        const u = new NURL(BASE);
        const loc = Object.create(GS.WorkerLocation ? GS.WorkerLocation.prototype : Object.prototype);
        for (const k of ["href", "origin", "protocol", "host", "hostname", "port", "pathname", "search", "hash"]) {
          Object.defineProperty(loc, k, { get: () => u[k], enumerable: true, configurable: true });
        }
        defineMethod(loc, "toString", function toString() {
          return u.href;
        });
        Object.defineProperty(GS, "location", { get: { location: function () { return loc; } }.location, configurable: true, enumerable: true });
      } catch (_) {
        /* keep the native location */
      }
    }
  };
  if (CFG.workers !== false) installWorkers();

  return {
    // Re-point the installed shim (live proxy switch). Fields that are absent
    // keep their current value.
    update(next) {
      if (!next || typeof next !== "object") return;
      CUR = Object.assign({}, CUR, next);
      // An empty zone means "back to the direct connection": the native zone.
      if (setZone && typeof next.timezone === "string") setZone(next.timezone || NATIVE_TZ, CUR.locale);
      if (next.languages || next.locale) setLangs(CUR.languages, CUR.locale);
      if (next.geolocation) setGeo(next.geolocation);
      else if (next.geolocation === null && geoInstalled) G = null;
      if (CUR.workers !== false) installWorkers();
    },
  };
}
