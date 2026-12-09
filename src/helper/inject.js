// MeSaved environment helper — MAIN-world content script (document_start).
//
// Aligns the page-visible environment with the proxy region chosen for this
// profile so localized storefronts render exactly as they would for a local
// visitor:
//   * timezone: Intl.DateTimeFormat defaults, Date local-time getters/setters,
//     Date#getTimezoneOffset, Date#toString family, Date.parse / new Date(...)
//     for local-time inputs and Temporal.Now (when available);
//   * geolocation: navigator.geolocation returns the region's coordinates.
//
// The configuration below is injected by MeSaved when the profile launches.
(() => {
  "use strict";
  const CFG = /*__MESAVED_CONFIG__*/ null;
  if (!CFG || globalThis.__mesavedEnvApplied) return;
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
  const TZ = typeof CFG.timezone === "string" ? CFG.timezone : "";
  const LOCALE = typeof CFG.locale === "string" && CFG.locale ? CFG.locale : undefined;
  const NDate = Date;
  const NDTF = Intl.DateTimeFormat;
  let tzValid = false;
  try {
    new NDTF("en-US", { timeZone: TZ });
    tzValid = TZ.length > 0;
  } catch (_) {
    tzValid = false;
  }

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

    const partsFmt = new NDTF("en-US", {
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
    let longNameFmt;
    try {
      longNameFmt = new NDTF(LOCALE, { timeZone: TZ, timeZoneName: "long" });
    } catch (_) {
      longNameFmt = new NDTF("en-US", { timeZone: TZ, timeZoneName: "long" });
    }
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

  // --------------------------------------------------------------- geolocation
  const G = CFG.geolocation;
  if (G && Number.isFinite(G.latitude) && Number.isFinite(G.longitude) && globalThis.navigator && navigator.geolocation) {
    const geo = navigator.geolocation;
    const GeoProto = Object.getPrototypeOf(geo);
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
      if (typeof success !== "function") throw new TypeError("Failed to execute 'getCurrentPosition' on 'Geolocation': parameter 1 is not of type 'Function'.");
      void error;
      void options;
      deliver(success);
    });
    defineMethod(GeoProto, "watchPosition", function watchPosition(success, error, options) {
      if (typeof success !== "function") throw new TypeError("Failed to execute 'watchPosition' on 'Geolocation': parameter 1 is not of type 'Function'.");
      void error;
      void options;
      const id = nextWatch++;
      watches.set(id, success);
      deliver(success);
      return id;
    });
    defineMethod(GeoProto, "clearWatch", function clearWatch(id) {
      watches.delete(id);
    });
  }
})();
