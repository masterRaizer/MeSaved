// MeSaved toolbar panel. Renders the supervisor's state and sends the
// user's choices back over the loopback control API (bearer token from
// session.json; proxy passwords never reach this page).
"use strict";

const $ = (id) => document.getElementById(id);
const el = (tag, cls, text) => {
  const n = document.createElement(tag);
  if (cls) n.className = cls;
  if (text !== undefined) n.textContent = text;
  return n;
};
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

let SESSION = null;
let STATE = null;
let query = "";
const expanded = new Set();
let scheme = null;
let busy = false;

async function api(method, path, body) {
  const res = await fetch(`http://127.0.0.1:${SESSION.port}${path}`, {
    method,
    cache: "no-store",
    credentials: "omit",
    headers: Object.assign(
      { Authorization: `Bearer ${SESSION.token}`, "X-MeSaved-Client": "popup" },
      body === undefined ? {} : { "Content-Type": "application/json" },
    ),
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  const data = await res.json().catch(() => ({}));
  if (!res.ok) throw new Error(data.error || `HTTP ${res.status}`);
  return data;
}

// Run an action, then show the state it returns.
async function act(fn) {
  if (busy) return;
  busy = true;
  try {
    const st = await fn();
    if (st && typeof st.rev === "number") render(st);
  } catch (e) {
    showMessage(String(e.message || e));
  } finally {
    busy = false;
  }
}

function showMessage(text) {
  const m = $("status-msg");
  m.textContent = text;
  m.hidden = !text;
}

const flag = (code) => {
  if (!/^[A-Za-z]{2}$/.test(code || "")) return "";
  return String.fromCodePoint(...[...code.toUpperCase()].map((c) => 0x1f1e6 + c.charCodeAt(0) - 65));
};
const ms = (v) => (typeof v === "number" ? `${v} ms` : "");

// ------------------------------------------------------------------ status
function renderStatus(st) {
  const c = st.connection;
  const card = $("status-card");
  card.dataset.status = c.status;
  const toggle = $("toggle");
  toggle.checked = c.status !== "direct";
  toggle.disabled = st.proxies.length === 0 && c.status === "direct";

  const title = $("status-title");
  const sub = $("status-sub");
  sub.textContent = "";
  const exit = st.exit;
  if (c.status === "connected" && exit) {
    title.textContent = "Connected";
    const f = flag(exit.country_code);
    if (f) sub.append(el("span", "flag", f), " ");
    sub.append([exit.city, exit.country].filter(Boolean).join(", ") || exit.country_code || "Unknown location");
  } else if (c.status === "connecting") {
    title.textContent = "Connecting…";
    sub.textContent = c.target ? c.target.label : "";
  } else if (c.status === "blocked") {
    title.textContent = "Traffic blocked";
    sub.textContent = "No working proxy for this location";
  } else {
    title.textContent = "Off";
    sub.textContent = st.proxies.length ? "Direct connection, your own IP" : "Add a proxy below to get started";
  }

  const facts = $("exit");
  facts.hidden = !(c.status === "connected" && exit);
  if (!facts.hidden) {
    $("exit-ip").textContent = exit.ip;
    $("exit-tz").textContent = exit.timezone || "unknown";
    const who = exit.isp || exit.org || "Unknown network";
    $("exit-net").textContent = [who, exit.asn].filter(Boolean).join(" · ");
    $("exit-net").title = [exit.isp, exit.org, exit.asn].filter(Boolean).join(" · ");
    const badge = $("exit-class");
    badge.className = `badge ${exit.class}`;
    badge.textContent = exit.class_label;
    $("exit-class-note").textContent = exit.heuristic ? "judged by network name" : "";
  }
  showMessage(c.status === "blocked" || c.message ? c.message || "" : "");

  // A switch after launch: pages opened earlier keep their cookies and may
  // have cached regional content.
  const key = (e) => JSON.stringify([e.timezone, e.languages]);
  $("reload-hint").hidden = !(c.status !== "connecting" && key(st.env) !== key(st.launch_env));
}

// ------------------------------------------------------------------ locations
function matches(text) {
  return !query || text.toLowerCase().includes(query);
}

function iconButton(symbol, title, onClick, extra) {
  const b = el("button", `icon-btn${extra ? " " + extra : ""}`, symbol);
  b.type = "button";
  b.title = title;
  b.setAttribute("aria-label", title);
  b.addEventListener("click", (e) => {
    e.stopPropagation();
    onClick(e);
  });
  return b;
}

function row({ selected, child, name, meta, metaErr, lead, onPick, actions }) {
  const r = el("div", `row${child ? " child" : ""}`);
  r.setAttribute("role", "option");
  r.setAttribute("aria-selected", selected ? "true" : "false");
  r.tabIndex = 0;
  r.append(el("span", "mark"));
  if (lead) r.append(lead);
  const label = el("div", "label");
  label.append(el("div", "name", name));
  if (meta) label.append(el("div", `meta${metaErr ? " err" : ""}`, meta));
  r.append(label);
  for (const a of actions || []) r.append(a);
  r.addEventListener("click", onPick);
  r.addEventListener("keydown", (e) => {
    if (e.target === r && (e.key === "Enter" || e.key === " ")) {
      e.preventDefault();
      onPick();
    }
  });
  return r;
}

function proxyRow(p, st, child) {
  const t = st.connection.target;
  const selected = st.connection.status !== "direct" && !!t && t.kind === "proxy" && t.value === p.id;
  const down = !!p.error && !p.checking;
  const lead = el("span", `dot ${down ? "down" : p.class || "unknown"}`);
  lead.title = down ? "Not reachable" : p.class_label || "Not checked yet";
  const place = [p.city, p.country].filter(Boolean).join(", ");
  let meta;
  if (p.checking) meta = "Checking…";
  else if (p.error) meta = p.error;
  else if (p.healthy) meta = [place, ms(p.latency_ms), p.class_label].filter(Boolean).join(" · ");
  else meta = "Not checked yet";
  const name = p.label + (p.active ? "  •  in use" : "");
  const actions = [
    iconButton(p.checking ? "◌" : "↻", "Check this proxy", () => act(() => api("POST", `/api/proxies/${encodeURIComponent(p.id)}/check`)), p.checking ? "spin" : ""),
    iconButton("✕", "Remove this proxy", () => act(() => api("DELETE", `/api/proxies/${encodeURIComponent(p.id)}`))),
  ];
  return row({
    selected,
    child,
    name,
    meta,
    metaErr: !!p.error && !p.checking,
    lead,
    actions,
    onPick: () => act(() => api("POST", "/api/connect", { kind: "proxy", value: p.id })),
  });
}

function renderLocations(st) {
  const list = $("locations");
  const scroll = list.scrollTop;
  list.textContent = "";
  if (st.proxies.length === 0) {
    list.append(el("div", "empty", "No proxies yet. Open “Add proxies” and paste one or more."));
    return;
  }
  const t = st.connection.target;
  const on = st.connection.status !== "direct";
  let shown = 0;

  if (matches("recommended fastest")) {
    const lead = el("span", "flag", "⚡");
    list.append(
      row({
        selected: on && !!t && t.kind === "recommended",
        name: "Recommended",
        meta: "Fastest working proxy, clean exits first",
        lead,
        onPick: () => act(() => api("POST", "/api/connect", { kind: "recommended" })),
      }),
    );
    shown++;
  }

  const healthy = st.proxies.filter((p) => p.healthy && p.country_code);
  for (const c of st.countries) {
    const members = healthy.filter((p) => p.country_code === c.code);
    const countryHit = matches(`${c.name} ${c.code}`);
    const memberHits = members.filter((p) => matches(`${p.label} ${p.city} ${p.isp} ${p.asn}`));
    if (!countryHit && memberHits.length === 0) continue;
    shown++;
    const open = expanded.has(c.code) || (!!query && !countryHit);
    const chev = iconButton("›", open ? "Hide proxies" : "Show proxies", () => {
      if (expanded.has(c.code)) expanded.delete(c.code);
      else expanded.add(c.code);
      renderLocations(STATE);
    }, "chev");
    chev.setAttribute("aria-expanded", open ? "true" : "false");
    const count = `${c.count} ${c.count === 1 ? "proxy" : "proxies"}`;
    const meta = [count, ms(c.best_latency_ms), c.has_clean ? "" : "datacenter / flagged exits only"].filter(Boolean).join(" · ");
    list.append(
      row({
        selected: on && !!t && t.kind === "country" && t.value === c.code,
        name: c.name,
        meta,
        lead: el("span", "flag", flag(c.code) || "🌐"),
        actions: [chev],
        onPick: () => act(() => api("POST", "/api/connect", { kind: "country", value: c.code })),
      }),
    );
    if (open) for (const p of countryHit ? members : memberHits) list.append(proxyRow(p, st, true));
  }

  const others = st.proxies.filter((p) => !(p.healthy && p.country_code) && matches(`${p.label} ${p.error || ""} unchecked failing`));
  if (others.length) {
    const g = el("div", "group");
    g.append(el("div", "group-title", "Not available"));
    for (const p of others) g.append(proxyRow(p, st, false));
    list.append(g);
    shown++;
  }
  if (shown === 0) list.append(el("div", "empty", "Nothing matches your search."));
  list.scrollTop = scroll;
}

// ------------------------------------------------------------------ settings
function renderSettings(st) {
  $("profile-name").textContent = st.profile;
  const sel = $("profile-select");
  if (document.activeElement !== sel) {
    sel.textContent = "";
    for (const name of st.profiles) {
      const o = el("option", "", name);
      o.value = name;
      o.selected = name === st.profile;
      sel.append(o);
    }
  }
  $("opt-strict").checked = st.settings.strict_proxy_only !== false;
  $("opt-workers").checked = !!st.settings.sync_workers;
  $("opt-webrtc").checked = !!st.settings.webrtc_disabled;
  if (scheme === null) scheme = st.settings.default_scheme || "http";
  for (const b of document.querySelectorAll(".seg")) {
    b.setAttribute("aria-checked", b.dataset.scheme === scheme ? "true" : "false");
    b.setAttribute("role", "radio");
  }
  const checking = st.proxies.filter((p) => p.checking).length;
  const all = $("check-all");
  all.textContent = checking ? `Checking ${checking}…` : "Check all";
  all.disabled = checking > 0 || st.proxies.length === 0;
  $("about").textContent = `${st.app.name} ${st.app.version} · ${st.app.runtime}`;
}

function render(st) {
  if (STATE && st.rev < STATE.rev) return;
  STATE = st;
  $("offline").hidden = true;
  $("main").hidden = false;
  renderStatus(st);
  renderLocations(st);
  renderSettings(st);
}

// ------------------------------------------------------------------ events
function wire() {
  const folds = [$("add-panel"), $("profile-panel")];
  const syncFolds = () => document.body.classList.toggle("folded", folds.some((f) => f.open));
  folds.forEach((fold) =>
    fold.addEventListener("toggle", () => {
      if (fold.open) folds.forEach((other) => other !== fold && (other.open = false));
      syncFolds();
    })
  );
  $("loc-head").addEventListener("click", () => {
    folds.forEach((f) => (f.open = false));
    syncFolds();
  });
  $("toggle").addEventListener("change", (e) => {
    const on = e.target.checked;
    act(() => {
      if (!on) return api("POST", "/api/disconnect");
      const t = STATE && STATE.connection.target;
      return api("POST", "/api/connect", t ? { kind: t.kind, value: t.value } : { kind: "recommended" });
    });
  });
  $("search").addEventListener("input", (e) => {
    query = e.target.value.trim().toLowerCase();
    if (STATE) renderLocations(STATE);
  });
  $("check-all").addEventListener("click", () => act(() => api("POST", "/api/check")));
  for (const b of document.querySelectorAll(".seg")) {
    b.addEventListener("click", () => {
      scheme = b.dataset.scheme;
      if (STATE) renderSettings(STATE);
    });
  }
  $("add-btn").addEventListener("click", async () => {
    const box = $("add-text");
    const text = box.value;
    if (!text.trim()) return;
    const out = $("add-result");
    try {
      const r = await api("POST", "/api/proxies", { text, scheme: scheme || "http" });
      const parts = [`${r.added} added`];
      if (r.duplicates) parts.push(`${r.duplicates} already saved`);
      if (r.errors.length) parts.push(`${r.errors.length} not understood: ${r.errors.join("; ")}`);
      out.textContent = parts.join(" · ");
      // Pasted passwords must not linger; keep the text only while a line needs fixing.
      if (!r.errors.length) box.value = "";
      if (r.state) render(r.state);
    } catch (e) {
      out.textContent = String(e.message || e);
    }
    out.hidden = false;
  });
  $("profile-chip").addEventListener("click", () => {
    const p = $("profile-panel");
    p.open = true;
    p.scrollIntoView({ block: "nearest" });
    $("profile-select").focus();
  });
  const profileMsg = (t) => {
    $("profile-msg").textContent = t;
    $("profile-msg").hidden = !t;
  };
  $("profile-select").addEventListener("change", async (e) => {
    const name = e.target.value;
    if (!STATE || name === STATE.profile) return;
    profileMsg(`Switching to “${name}”. The browser restarts with that profile…`);
    try {
      await api("POST", "/api/profiles/switch", { name });
    } catch (err) {
      profileMsg(String(err.message || err));
    }
  });
  $("profile-create").addEventListener("click", async () => {
    const name = $("profile-new").value.trim();
    if (!name) return;
    try {
      const st = await api("POST", "/api/profiles", { name });
      $("profile-new").value = "";
      profileMsg(`Profile “${name}” created. Choose it above to switch.`);
      render(st);
    } catch (err) {
      profileMsg(String(err.message || err));
    }
  });
  $("opt-strict").addEventListener("change", (e) => act(() => api("POST", "/api/settings", { strict_proxy_only: e.target.checked })));
  $("opt-workers").addEventListener("change", (e) => act(() => api("POST", "/api/settings", { sync_workers: e.target.checked })));
  $("opt-webrtc").addEventListener("change", (e) => act(() => api("POST", "/api/settings", { webrtc_disabled: e.target.checked })));
  $("open-addons").addEventListener("click", async () => {
    await browser.runtime.sendMessage({ mesavedOpenAddons: true }).catch(() => {});
    window.close();
  });
  $("open-amo").addEventListener("click", async () => {
    await browser.tabs.create({ url: "https://addons.mozilla.org/firefox/extensions/" });
    window.close();
  });
  $("reload-tab").addEventListener("click", async () => {
    const [tab] = await browser.tabs.query({ active: true, currentWindow: true });
    if (tab) await browser.tabs.reload(tab.id, { bypassCache: true });
    window.close();
  });
}

async function loop() {
  let rev = 0;
  let failures = 0;
  for (;;) {
    try {
      const st = await api("GET", `/api/state?since=${rev}&wait=20`);
      failures = 0;
      rev = st.rev;
      render(st);
    } catch (_) {
      failures += 1;
      if (failures >= 2) {
        $("main").hidden = true;
        $("offline").hidden = false;
      }
      rev = 0;
      await sleep(800);
    }
  }
}

(async () => {
  wire();
  try {
    SESSION = await (await fetch(browser.runtime.getURL("session.json"))).json();
  } catch (_) {
    $("offline").hidden = false;
    return;
  }
  loop();
})();
