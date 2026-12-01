"use strict";

// The access token lives in the URL fragment, which browsers never send to
// servers or leak via Referer. Keep it in this tab's sessionStorage (so reloads
// work) and scrub it from the address bar.
const TOKEN = (() => {
  let t = location.hash.slice(1);
  try {
    if (t) sessionStorage.setItem("imhp-token", t);
    else t = sessionStorage.getItem("imhp-token") || "";
  } catch {}
  history.replaceState(null, "", location.pathname);
  return t;
})();

const $ = (id) => document.getElementById(id);
const setStatus = (msg, isError = false) => {
  $("status").textContent = msg;
  $("status").className = isError ? "error" : "";
};
const fail = (e) => setStatus(e.message || String(e), true);

/** In-page replacement for confirm(), which app webviews don't all support. */
function ask(message) {
  const dlg = $("ask");
  $("ask-message").textContent = message;
  return new Promise((resolve) => {
    dlg.addEventListener("close", () => resolve(dlg.returnValue === "ok"), { once: true });
    dlg.returnValue = "cancel"; // Esc also cancels
    dlg.showModal();
    $("ask-ok").focus();
  });
}
$("ask-ok").onclick = () => $("ask").close("ok");
$("ask-cancel").onclick = () => $("ask").close("cancel");
const store = {
  get(k) {
    try {
      return localStorage.getItem(k);
    } catch {
      return null;
    }
  },
  set(k, v) {
    try {
      localStorage.setItem(k, v);
    } catch {}
  },
};

// Bumped by every state-changing request, so a device poll that was already in
// flight can tell its snapshot is stale and must not overwrite local state.
let epoch = 0;

async function api(path, { method = "GET", json, body } = {}) {
  if (method !== "GET") epoch++;
  const headers = { "x-imhp-token": TOKEN };
  if (json !== undefined) {
    headers["content-type"] = "application/json";
    body = JSON.stringify(json);
  }
  const res = await fetch("/api" + path, { method, headers, body });
  if (!res.ok) {
    const data = await res.json().catch(() => ({}));
    throw new Error(data.error || res.statusText);
  }
  return res.headers.get("content-type")?.includes("json") ? res.json() : res.blob();
}

// ---------------------------------------------------------------------------
// Geometry (mirrors src/geo.rs)
// ---------------------------------------------------------------------------
const R_EARTH = 6371008.8;
const RAD = Math.PI / 180;

function distanceM(a, b) {
  const dLat = (b.lat - a.lat) * RAD;
  const dLon = (b.lon - a.lon) * RAD;
  const h = Math.sin(dLat / 2) ** 2 + Math.cos(a.lat * RAD) * Math.cos(b.lat * RAD) * Math.sin(dLon / 2) ** 2;
  return 2 * R_EARTH * Math.asin(Math.sqrt(h));
}

function bearingDeg(a, b) {
  const p1 = a.lat * RAD;
  const p2 = b.lat * RAD;
  const dl = (b.lon - a.lon) * RAD;
  const y = Math.sin(dl) * Math.cos(p2);
  const x = Math.cos(p1) * Math.sin(p2) - Math.sin(p1) * Math.cos(p2) * Math.cos(dl);
  return ((Math.atan2(y, x) / RAD) % 360 + 360) % 360;
}

function destination(c, bearing, dist) {
  const d = dist / R_EARTH;
  const b = bearing * RAD;
  const p1 = c.lat * RAD;
  const p2 = Math.asin(Math.sin(p1) * Math.cos(d) + Math.cos(p1) * Math.sin(d) * Math.cos(b));
  const l2 = c.lon * RAD + Math.atan2(Math.sin(b) * Math.sin(d) * Math.cos(p1), Math.cos(d) - Math.sin(p1) * Math.sin(p2));
  return { lat: p2 / RAD, lon: (((l2 / RAD + 540) % 360) + 360) % 360 - 180 };
}

const lerp = (a, b, t) => ({ lat: a.lat + (b.lat - a.lat) * t, lon: a.lon + (b.lon - a.lon) * t });
const fmtCoord = (c) => `${c.lat.toFixed(6)}, ${c.lon.toFixed(6)}`;
const fromLatLng = (ll) => ({ lat: ll.lat, lon: L.Util.wrapNum(ll.lng, [-180, 180], true) });
const fmtDuration = (s) => {
  s = Math.max(0, Math.round(s));
  const h = Math.floor(s / 3600);
  const m = Math.floor((s % 3600) / 60);
  const sec = String(s % 60).padStart(2, "0");
  return h ? `${h}.${String(m).padStart(2, "0")}:${sec}` : `${m}:${sec}`;
};
const compass = (deg) => ["N", "NE", "E", "SE", "S", "SW", "W", "NW"][Math.round(deg / 45) % 8];

// ---------------------------------------------------------------------------
// Map
// ---------------------------------------------------------------------------
// Start where the viewer left off last time (per-browser convenience only).
const VIEW_KEY = "imhp-view";
const savedView = (() => {
  try {
    const v = JSON.parse(store.get(VIEW_KEY));
    if (v && [v.lat, v.lon, v.z].every(Number.isFinite)) return v;
  } catch {}
  return null;
})();
const map = L.map("map").setView(
  savedView ? [savedView.lat, savedView.lon] : [51.5074, -0.1278],
  savedView ? savedView.z : 13,
);
/**
 * Tiles come from our own backend (`/tiles/...`), which fetches them from the
 * provider with the API key and User-Agent, so neither ever reaches the page.
 * Under `imhp serve`, <img> requests can't send headers, so the token rides
 * along as `?t=`.
 */
function addTiles(info) {
  const auth = TOKEN ? `?t=${encodeURIComponent(TOKEN)}` : "";
  L.tileLayer(`/tiles/{z}/{x}/{y}${auth}`, {
    maxZoom: info.max_zoom,
    attribution: info.attribution,
  }).addTo(map);
}

map.on("moveend", () => {
  const c = map.getCenter();
  store.set(VIEW_KEY, JSON.stringify({ lat: c.lat, lon: c.lng, z: map.getZoom() }));
});

// Once the user pans/zooms, never yank the map away from them.
let userMoved = false;
map.on("dragstart", () => (userMoved = true));
map.getContainer().addEventListener("wheel", () => (userMoved = true), { passive: true });

const cssVar = (name) => getComputedStyle(document.documentElement).getPropertyValue(name).trim();
const udid = () => $("device").value || undefined;

// ---------------------------------------------------------------------------
// Mode (Point / Route / Potter about)
// ---------------------------------------------------------------------------
const MODES = ["point", "route", "potter"];
let mode = MODES.includes(store.get("imhp-mode")) ? store.get("imhp-mode") : "point";

function setMode(m) {
  mode = m;
  store.set("imhp-mode", m);
  document.querySelector(`input[name=mode][value=${m}]`).checked = true;
  document.querySelectorAll("[data-modes]").forEach((el) => {
    el.hidden = !el.dataset.modes.split(" ").includes(m);
  });
  $("pin-heading").textContent = m === "potter" ? "Start point" : "Pin";
  if (m !== "route" && route.planning) stopPlanning();
  // Only show what belongs to the current mode.
  showLayer(pin, m !== "route");
  showLayer(route.line, m === "route");
  route.markers.forEach((mk) => showLayer(mk, m === "route"));
  showLayer(live.trail, m === "potter");
  renderSpoof();
  renderRouteUi();
  renderIntervalWarning();
}

function showLayer(layer, on) {
  if (!layer) return;
  if (on && !map.hasLayer(layer)) layer.addTo(map);
  if (!on && map.hasLayer(layer)) layer.remove();
}

document.querySelectorAll("input[name=mode]").forEach((r) => r.addEventListener("change", () => setMode(r.value)));

// ---------------------------------------------------------------------------
// Pin
// ---------------------------------------------------------------------------
let pin = null; // L.Marker

function pinCoord() {
  return pin ? fromLatLng(pin.getLatLng()) : null;
}

/** Moves (or creates) the pin. In Point mode with spoofing on, the device follows. */
function placePin(c, { pan = false, push = true } = {}) {
  if (!pin) {
    pin = L.marker([c.lat, c.lon], { draggable: true, title: "Drag to adjust" });
    pin.on("dragend", () => {
      const p = pinCoord();
      $("coords").value = fmtCoord(p);
      if (spoofing && mode === "point") void pushLocation(p);
    });
  } else {
    pin.setLatLng([c.lat, c.lon]);
  }
  showLayer(pin, mode !== "route");
  $("coords").value = fmtCoord(c);
  if (pan) map.panTo([c.lat, c.lon]);
  renderSpoof();
  if (push && spoofing && mode === "point") void pushLocation(c);
}

// Latest-wins: rapid pin moves never queue up stale requests.
let inflight = false;
let pending = null;
async function pushLocation(c) {
  pending = c;
  if (inflight) return;
  inflight = true;
  try {
    while (pending) {
      const next = pending;
      pending = null;
      await api("/location", { method: "POST", json: { udid: udid(), ...next } });
      setStatus(`Device at ${fmtCoord(next)}`);
    }
  } catch (e) {
    pending = null;
    setSpoofing(false);
    fail(e);
  } finally {
    inflight = false;
  }
}

$("drop").onclick = () => {
  const parts = $("coords").value.split(/[\s,]+/).filter(Boolean).map(Number);
  const [lat, lon] = parts;
  if (parts.length !== 2 || parts.some(Number.isNaN) || Math.abs(lat) > 90 || Math.abs(lon) > 180) {
    return fail(new Error("Enter coordinates as: lat, lon"));
  }
  placePin({ lat, lon }, { pan: true });
};
$("coords").addEventListener("keydown", (e) => e.key === "Enter" && $("drop").click());

// ---------------------------------------------------------------------------
// Spoof switch: the single on/off for whichever mode is selected
// ---------------------------------------------------------------------------
let spoofing = false;
let toggling = false;

function setSpoofing(on) {
  spoofing = on;
  renderSpoof();
}

function canStart() {
  if (mode === "route") return route.coords.length >= 2;
  return Boolean(pin);
}

function renderSpoof() {
  const t = $("spoof");
  t.checked = spoofing;
  t.disabled = toggling || (!spoofing && !canStart());
  const running = live.status?.running ? live.status.kind : null;
  const hints = {
    point: spoofing
      ? running
        ? "On - the device is still on a route/potter. Move the pin to take over, or switch off."
        : "On - moving the pin updates the device immediately."
      : pin
        ? "Off - the device is using its real GPS."
        : "Click the map to drop a pin first.",
    route: spoofing
      ? running === "route"
        ? "On - playing the route. Switch off to restore real GPS."
        : "On - holding the last position. Switch off to restore real GPS."
      : route.coords.length >= 2
        ? "Off - switch on to play the route."
        : "Plan a route (at least 2 points) first.",
    potter: spoofing
      ? running === "potter"
        ? "On - pottering about. Leave it running; switch off to restore real GPS."
        : "On - holding position. Switch off, then on again to potter from the pin."
      : pin
        ? "Off - switch on to start wandering from the pin."
        : "Click the map to choose a start point first.",
  };
  $("spoof-hint").textContent = hints[mode];
}

$("spoof").addEventListener("change", async (e) => {
  const want = e.target.checked;
  e.target.checked = spoofing; // reflect real state until the device confirms
  toggling = true;
  renderSpoof();
  try {
    if (want) {
      setStatus("Connecting to device...");
      await START[mode]();
      setSpoofing(true);
    } else {
      await api("/clear", { method: "POST", json: { udid: udid() } });
      setSpoofing(false);
      setStatus("Spoofing off - device is back on real GPS.");
    }
  } catch (err) {
    fail(err);
    if (String(err.message).includes("Developer Mode is off")) showDevmode(true);
  } finally {
    toggling = false;
    renderSpoof();
    // Pick up the new playback straight away rather than on the next poll.
    loadDevices().catch(() => {});
  }
});

const speedMps = () => Number($("speed").value);
const intervalS = () => Number($("interval").value);

/** Explains the consequences of extreme update intervals, using the actual jump size. */
function renderIntervalWarning() {
  const s = intervalS();
  const jump = speedMps() * s;
  let msg = "";
  if (!(s >= 0.1 && s <= 60)) {
    msg = "Use a value between 0.1 and 60 seconds.";
  } else if (s < 0.5) {
    msg =
      "Faster than real GPS. Apps may throttle or coalesce updates, so you won't necessarily see every one, " +
      "and it costs more USB/Wi-Fi traffic and app battery. Fine for smooth demos, but it isn't realistic.";
  } else if (jump > 100 || s > 10) {
    msg =
      `Each update jumps about ${jump < 1000 ? `${Math.round(jump)} m` : `${(jump / 1000).toFixed(1)} km`}. ` +
      "Gaps this big look like lost signal or teleporting: apps may discard the fixes, flag them as spoofed, " +
      "or trigger region/geofence events late. Useful for testing exactly that, but not as a normal journey.";
  }
  $("interval-warning").textContent = msg;
  $("interval-warning").hidden = !msg || !["route", "potter"].includes(mode);
}
$("interval").addEventListener("input", renderIntervalWarning);
$("speed").addEventListener("input", renderIntervalWarning);

const START = {
  async point() {
    const c = pinCoord();
    if (!c) throw new Error("Drop a pin first");
    await api("/location", { method: "POST", json: { udid: udid(), ...c } });
    setStatus(`Spoofing ${fmtCoord(c)}`);
  },
  async route() {
    if (route.planning) stopPlanning();
    await api("/route/play", {
      method: "POST",
      json: {
        udid: udid(),
        ...routeBody(),
        speed_mps: speedMps(),
        loop: $("loop").checked,
        interval_s: intervalS(),
      },
    });
    setStatus(`Playing route at ${speedMps()} m/s.`);
  },
  async potter() {
    const c = pinCoord();
    if (!c) throw new Error("Choose a start point first");
    clearTrail();
    await api("/potter/start", {
      method: "POST",
      json: {
        udid: udid(),
        ...c,
        speed_mps: speedMps(),
        interval_s: intervalS(),
        turn_every_s: Number($("turn-every").value),
        max_turn_deg: Number($("max-turn").value),
      },
    });
    setStatus(`Pottering about at ${speedMps()} m/s.`);
  },
};

$("speed").addEventListener("input", renderRouteUi);
$("speed-preset").addEventListener("change", (e) => {
  if (e.target.value) $("speed").value = e.target.value;
  e.target.value = "";
  renderRouteUi();
});

// ---------------------------------------------------------------------------
// Live position marker (route + potter): dead-reckoned between polls
// ---------------------------------------------------------------------------
const live = {
  status: null, // last PlayStatus from the server
  sampledAt: 0, // performance.now() at which status.position was true
  marker: null,
  path: null, // { id, coords, cum } for the running route
  pathLoading: null,
  trail: L.polyline([], { weight: 3, opacity: 0.6, dashArray: "4 6", interactive: false }),
  trailId: null,
  raf: 0,
};

const liveIcon = () =>
  L.divIcon({ className: "live", html: '<span class="live-arrow"></span>', iconSize: [24, 24] });

function setLiveStatus(status) {
  live.status = status;
  renderPlaybackControls(status);
  if (!status) {
    live.marker?.remove();
    live.marker = null;
    $("progress").hidden = true;
    cancelAnimationFrame(live.raf);
    live.raf = 0;
    return;
  }
  live.sampledAt = performance.now() - status.age_ms;

  if (status.kind === "route" && live.path?.id !== status.id && live.pathLoading !== status.id) {
    live.pathLoading = status.id;
    api(`/playback/path?${new URLSearchParams(udid() ? { udid: udid() } : {})}`)
      .then(({ id, path }) => {
        const cum = [0];
        for (let i = 1; i < path.length; i++) cum.push(cum[i - 1] + distanceM(path[i - 1], path[i]));
        live.path = { id, coords: path, cum };
      })
      .catch(() => {})
      .finally(() => (live.pathLoading = null));
  }

  if (status.kind === "potter") {
    if (live.trailId !== status.id) {
      live.trailId = status.id;
      live.trail.setLatLngs([]);
    }
    const pts = live.trail.getLatLngs();
    const last = pts[pts.length - 1];
    if (!last || distanceM(fromLatLng(last), status.position) > 0.5) {
      live.trail.addLatLng([status.position.lat, status.position.lon]);
      if (pts.length > 5000) live.trail.setLatLngs(pts.slice(-4000));
    }
  }

  if (!live.marker) {
    live.marker = L.marker([status.position.lat, status.position.lon], {
      icon: liveIcon(),
      interactive: false,
      keyboard: false,
      zIndexOffset: 1000,
    }).addTo(map);
  }
  if (!live.raf) live.raf = requestAnimationFrame(animateLive);
}

function clearTrail() {
  live.trail.setLatLngs([]);
}
$("trail-clear").onclick = clearTrail;

// ---------------------------------------------------------------------------
// Pause / step (route + potter): hold at a problem spot and inspect it
// ---------------------------------------------------------------------------
function renderPlaybackControls(s) {
  const active = Boolean(s?.running);
  $("playback-controls").hidden = !active;
  if (!active) return;
  $("pause").textContent = s.paused ? "▶ Resume" : "⏸ Pause";
  $("step").disabled = !s.paused;
  $("step").textContent = `Step +${s.interval_s} s`;
  $("paused-at").hidden = !s.paused;
  if (s.paused) $("paused-coords").textContent = fmtCoord(s.position);
}

async function setPaused(paused) {
  try {
    const res = await api("/playback/pause", { method: "POST", json: { udid: udid(), paused } });
    setStatus(paused ? `Paused at ${fmtCoord(res.position)} - the device is holding there.` : "Resumed.");
  } catch (e) {
    fail(e);
  }
  await loadDevices().catch(() => {});
}

$("pause").onclick = () => setPaused(!live.status?.paused);

$("step").onclick = async () => {
  try {
    await api("/playback/step", { method: "POST", json: { udid: udid() } });
    // The server applies the step immediately; refresh to show it.
    setTimeout(() => loadDevices().catch(() => {}), 250);
  } catch (e) {
    fail(e);
  }
};

$("copy-coords").onclick = async () => {
  const text = $("paused-coords").textContent;
  try {
    await navigator.clipboard.writeText(text);
    setStatus(`Copied ${text}`);
  } catch {
    // Clipboard blocked: select the text so ⌘C works.
    getSelection().selectAllChildren($("paused-coords"));
    setStatus("Press ⌘C / Ctrl+C to copy.");
  }
};

// "P" pauses/resumes from anywhere except text fields.
document.addEventListener("keydown", (e) => {
  if (e.key.toLowerCase() !== "p" || e.metaKey || e.ctrlKey || e.altKey) return;
  if (e.target.matches("input, select, textarea") || !live.status?.running) return;
  e.preventDefault();
  void setPaused(!live.status.paused);
});

/** Where the device should be right now, extrapolated from the last sample. */
function livePosition() {
  const s = live.status;
  // Extrapolate at most a few seconds; beyond that the sample is stale anyway.
  // Paused runs hold still, so the marker shows exactly where the device is.
  // With slow update intervals the phone really does sit still between fixes,
  // so the marker jumps with it rather than gliding ahead of what the app sees.
  const glide = s.running && !s.paused && s.interval_s <= 2;
  const dt = glide ? Math.min((performance.now() - live.sampledAt) / 1000, s.interval_s) : 0;
  if (s.kind === "route" && live.path?.id === s.id && s.lap_m > 0) {
    let d = s.travelled_m + s.speed_mps * dt;
    if (d >= s.lap_m) d = s.repeat ? d % s.lap_m : s.lap_m;
    return { ...pointAlong(live.path, d), d };
  }
  if (s.kind === "potter") {
    const heading = s.heading_deg + (s.turn_rate_deg_s * dt) / 2;
    return {
      pos: destination(s.position, heading, s.speed_mps * dt),
      heading: s.heading_deg + s.turn_rate_deg_s * dt,
      d: s.travelled_m + s.speed_mps * dt,
    };
  }
  return { pos: s.position, heading: s.heading_deg, d: s.travelled_m };
}

function pointAlong(path, d) {
  const { coords, cum } = path;
  // Binary search for the segment containing d.
  let lo = 0;
  let hi = cum.length - 1;
  while (lo < hi - 1) {
    const mid = (lo + hi) >> 1;
    if (cum[mid] <= d) lo = mid;
    else hi = mid;
  }
  const a = coords[lo];
  const b = coords[Math.min(lo + 1, coords.length - 1)];
  const len = cum[Math.min(lo + 1, cum.length - 1)] - cum[lo];
  return { pos: len > 0 ? lerp(a, b, (d - cum[lo]) / len) : a, heading: bearingDeg(a, b) };
}

function animateLive() {
  live.raf = 0;
  const s = live.status;
  if (!s || !live.marker) return;
  const { pos, heading, d } = livePosition();
  live.marker.setLatLng([pos.lat, pos.lon]);
  const arrow = live.marker.getElement()?.querySelector(".live-arrow");
  if (arrow) arrow.style.rotate = `${heading}deg`;
  live.marker.getElement()?.classList.toggle("stopped", !s.running || s.paused);
  renderProgress(s, d, heading);
  if (s.running && !s.paused) live.raf = requestAnimationFrame(animateLive);
}

function renderProgress(s, d, heading) {
  const p = $("progress");
  p.hidden = false;
  if (s.kind === "route") {
    const lapS = s.lap_m / s.speed_mps;
    const pct = s.lap_m > 0 ? Math.min(100, (d / s.lap_m) * 100) : 100;
    const lap = (s.paused ? "Paused ◦ " : "") + (s.repeat ? `Lap ${s.laps_done + 1} ◦ ` : "");
    p.textContent = s.running
      ? `${lap}${pct.toFixed(0)}% ◦ ${fmtDuration((d / s.lap_m) * lapS)} / ${fmtDuration(lapS)} ◦ ${(d / 1000).toFixed(2)} of ${(s.lap_m / 1000).toFixed(2)} km`
      : `Route finished ◦ ${(s.lap_m / 1000).toFixed(2)} km in ${fmtDuration(s.elapsed_s)}`;
  } else if (s.kind === "potter") {
    let state = "Pottering";
    if (!s.running) state = "Stopped";
    else if (s.paused) state = "Paused";
    p.textContent = `${state} ◦ ${(d / 1000).toFixed(2)} km in ${fmtDuration(s.elapsed_s)} ◦ heading ${compass(((heading % 360) + 360) % 360)}`;
  }
}

matchMedia("(prefers-color-scheme: dark)").addEventListener("change", () => {
  route.line.setStyle({ color: cssVar("--theme-route") });
  live.trail.setStyle({ color: cssVar("--theme-trail") });
});

// ---------------------------------------------------------------------------
// Route planner
// ---------------------------------------------------------------------------
// Large imported tracks are shown as a line only; per-point markers would be slow.
const MAX_EDITABLE_POINTS = 400;

const route = {
  coords: [], // [{lat, lon}]
  markers: [], // parallel to coords, or empty when not editable
  closed: false,
  planning: false,
  line: L.polyline([], { color: cssVar("--theme-route") || "#3a56b3", weight: 4, opacity: 0.9 }),
};
live.trail.setStyle({ color: cssVar("--theme-trail") || "#46351d" });

const wpIcon = (first) => L.divIcon({ className: first ? "wp first" : "wp", iconSize: first ? [16, 16] : [12, 12] });

function routePath() {
  const p = route.coords.slice();
  if (route.closed && p.length > 1) p.push(p[0]);
  return p;
}

function routeLengthM() {
  const p = routePath();
  let d = 0;
  for (let i = 1; i < p.length; i++) d += distanceM(p[i - 1], p[i]);
  return d;
}

function redraw() {
  route.line.setLatLngs(routePath().map((c) => [c.lat, c.lon]));
  route.markers.forEach((m, i) => {
    m.setIcon(wpIcon(i === 0));
    if (i === 0) m.getElement()?.classList.toggle("closable", route.planning && route.coords.length >= 2);
  });
  renderRouteUi();
  renderSpoof();
}

function makeMarker(c) {
  const m = L.marker([c.lat, c.lon], { draggable: true, icon: wpIcon(route.markers.length === 0), keyboard: false });
  m.on("drag", () => {
    const i = route.markers.indexOf(m);
    route.coords[i] = fromLatLng(m.getLatLng());
    route.line.setLatLngs(routePath().map((p) => [p.lat, p.lon]));
  });
  m.on("dragend", () => redraw());
  m.on("click", () => {
    if (route.planning && route.markers.indexOf(m) === 0 && route.coords.length >= 2) {
      route.closed = true;
      stopPlanning();
      setStatus("Loop closed.");
    }
  });
  m.on("contextmenu", (e) => {
    L.DomEvent.preventDefault(e.originalEvent);
    removePoint(route.markers.indexOf(m));
  });
  if (mode === "route") m.addTo(map);
  return m;
}

function addPoint(c) {
  if (route.closed) return;
  // Planning always starts from an empty (therefore editable) route.
  route.markers.push(makeMarker(c));
  route.coords.push(c);
  redraw();
}

function removePoint(i) {
  if (i < 0) return;
  route.coords.splice(i, 1);
  route.markers.splice(i, 1)[0]?.remove();
  if (route.coords.length < 3) route.closed = false;
  redraw();
}

function setRoute(coords, closed) {
  route.markers.forEach((m) => m.remove());
  route.markers = [];
  route.coords = [];
  route.closed = false;
  if (coords.length <= MAX_EDITABLE_POINTS) {
    coords.forEach((c) => {
      route.coords.push(c);
      route.markers.push(makeMarker(c));
    });
  } else {
    route.coords = coords.slice();
  }
  route.closed = closed && coords.length >= 2;
  redraw();
  if (coords.length) map.fitBounds(L.latLngBounds(coords.map((c) => [c.lat, c.lon])), { padding: [30, 30], maxZoom: 17 });
}

async function startPlanning() {
  if (route.coords.length && !(await ask("Discard the current route and plan a new one?"))) return;
  setRoute([], false);
  route.planning = true;
  $("map").classList.add("planning");
  setStatus("Planning: click the map to add points.");
  redraw();
}

function stopPlanning() {
  route.planning = false;
  $("map").classList.remove("planning");
  redraw();
}

function renderRouteUi() {
  const n = route.coords.length;
  const planning = route.planning;
  $("plan").hidden = planning;
  $("finish").hidden = !planning;
  $("undo").hidden = !planning;
  $("plan-help").hidden = !planning;
  $("undo").disabled = n === 0;
  for (const id of ["route-save", "export"]) $(id).disabled = n < 2;
  $("route-clear").disabled = n === 0;

  if (!n) {
    $("route-stats").textContent = planning ? "Click the map to add the first point." : "No route yet.";
    return;
  }
  const metres = routeLengthM();
  const speed = speedMps() || 0;
  const time = speed > 0 ? fmtDuration(metres / speed) : "-";
  const editable = route.markers.length ? "" : " ◦ too many points to edit individually";
  $("route-stats").textContent =
    `${n} point${n === 1 ? "" : "s"} ◦ ${(metres / 1000).toFixed(2)} km ◦ ${time} at ${speed} m/s` +
    (route.closed ? " ◦ loop" : "") +
    editable;
}

function routeBody() {
  return { points: route.coords, closed: route.closed };
}

$("plan").onclick = startPlanning;
$("finish").onclick = () => {
  stopPlanning();
  setStatus(route.coords.length >= 2 ? "Route ready." : "");
};
$("undo").onclick = () => removePoint(route.coords.length - 1);
$("route-clear").onclick = async () => {
  if (route.coords.length && !(await ask("Discard the current route?"))) return;
  stopPlanning();
  setRoute([], false);
};
document.addEventListener("keydown", (e) => {
  if (!route.planning || e.target.matches("input, select, textarea")) return;
  if (e.key === "Escape") $("finish").click();
  if ((e.key === "z" && (e.metaKey || e.ctrlKey)) || e.key === "Backspace") {
    e.preventDefault();
    $("undo").click();
  }
});

$("route-save").onclick = async () => {
  try {
    const name = $("route-name").value.trim();
    if (!name) throw new Error("Give the route a name");
    renderLibrary(await api(`/routes/${encodeURIComponent(name)}`, { method: "PUT", json: routeBody() }));
    setStatus(`Saved route “${name}”.`);
  } catch (e) {
    fail(e);
  }
};

$("gpx").addEventListener("change", async (e) => {
  const file = e.target.files[0];
  e.target.value = "";
  if (!file) return;
  try {
    stopPlanning();
    const { points, closed } = await api("/gpx/import", { method: "POST", body: await file.arrayBuffer() });
    setRoute(points, closed);
    $("route-name").value = file.name.replace(/\.gpx$/i, "").replace(/[^A-Za-z0-9_-]+/g, "-").slice(0, 64);
    setStatus(`Imported ${points.length} points from ${file.name}.`);
  } catch (err) {
    fail(err);
  }
});

$("export").onclick = async () => {
  try {
    const name = $("route-name").value.trim() || "route";
    if (env.can_save) {
      // Desktop app: native Save dialog.
      const { saved } = await api("/gpx/save", { method: "POST", json: { name, ...routeBody() } });
      setStatus(saved ? `Saved ${saved}` : "Export cancelled.");
      return;
    }
    const blob = await api("/gpx/export", { method: "POST", json: { name, ...routeBody() } });
    const a = document.createElement("a");
    a.href = URL.createObjectURL(blob);
    a.download = `${name}.gpx`;
    a.click();
    setTimeout(() => URL.revokeObjectURL(a.href), 1000);
  } catch (e) {
    fail(e);
  }
};

// ---------------------------------------------------------------------------
// Library (presets + saved routes)
// ---------------------------------------------------------------------------
function listItem(label, meta, title, onOpen, onDelete) {
  const li = document.createElement("li");
  const open = document.createElement("button");
  open.textContent = label;
  open.title = title;
  if (meta) {
    const s = document.createElement("span");
    s.className = "meta";
    s.textContent = meta;
    open.append(s);
  }
  open.onclick = onOpen;
  const del = document.createElement("button");
  del.textContent = "✕";
  del.title = `Delete ${label}`;
  del.onclick = onDelete;
  li.append(open, del);
  return li;
}

async function mutateLibrary(path, opts) {
  try {
    renderLibrary(await api(path, opts));
  } catch (e) {
    fail(e);
  }
}

function renderLibrary({ presets = {}, routes = {} }) {
  $("presets").replaceChildren(
    ...Object.entries(presets).map(([name, c]) =>
      listItem(
        name,
        "",
        `Move pin to ${fmtCoord(c)}`,
        () => placePin(c, { pan: true }),
        () => mutateLibrary(`/presets/${encodeURIComponent(name)}`, { method: "DELETE" }),
      ),
    ),
  );
  $("routes").replaceChildren(
    ...Object.entries(routes).map(([name, r]) =>
      listItem(
        name,
        `${r.points.length} pts${r.closed ? " ◦ loop" : ""}`,
        "Load into the planner",
        async () => {
          if (route.coords.length && !(await ask(`Replace the current route with “${name}”?`))) return;
          stopPlanning();
          setRoute(r.points, r.closed);
          $("route-name").value = name;
        },
        async () => {
          if (await ask(`Delete saved route “${name}”?`)) {
            void mutateLibrary(`/routes/${encodeURIComponent(name)}`, { method: "DELETE" });
          }
        },
      ),
    ),
  );
}

$("preset-save").onclick = async () => {
  try {
    const c = pinCoord();
    if (!c) throw new Error("Drop a pin first");
    const name = $("preset-name").value.trim();
    if (!name) throw new Error("Give the preset a name");
    renderLibrary(await api(`/presets/${encodeURIComponent(name)}`, { method: "PUT", json: c }));
    $("preset-name").value = "";
    setStatus(`Saved preset “${name}”.`);
  } catch (e) {
    fail(e);
  }
};

// ---------------------------------------------------------------------------
// Map clicks
// ---------------------------------------------------------------------------
map.on("click", (e) => {
  const c = fromLatLng(e.latlng);
  if (mode === "route") {
    if (route.planning) addPoint(c);
  } else {
    placePin(c);
  }
});

// ---------------------------------------------------------------------------
// Devices (polled so the switch, progress and live marker reflect the device)
// ---------------------------------------------------------------------------
let firstSync = true;

async function loadDevices() {
  const prev = $("device").value;
  const startEpoch = epoch;
  const devices = await api("/devices");
  const sel = $("device");
  sel.replaceChildren(
    ...devices.map((d) => {
      const o = document.createElement("option");
      o.value = d.udid;
      o.textContent = `${d.name || d.udid.slice(0, 12) + "..."} (${d.transport})`;
      return o;
    }),
  );
  if (devices.some((d) => d.udid === prev)) sel.value = prev;
  const cur = devices.find((d) => d.udid === sel.value);

  let meta = "No devices found. Plug in via USB or enable Wi-Fi sync.";
  if (cur && cur.connected) {
    const pb = cur.playback;
    const state = pb?.running ? (pb.kind === "route" ? "playing route" : "pottering about") : cur.location ? "spoofing" : "idle";
    meta = `iOS ${cur.ios_version || "?"} ◦ ${state}`;
  } else if (cur) {
    meta = "Not connected yet - turning spoofing on will connect.";
  }
  $("device-meta").textContent = meta;

  // Check Developer Mode once per phone (read-only) so we can explain up front.
  if (cur && !devmodeChecked.has(cur.udid)) {
    devmodeChecked.add(cur.udid);
    void checkDevmode(cur.udid);
  }

  if (!inflight && !toggling && epoch === startEpoch && cur) {
    setLiveStatus(cur.location ? cur.playback : null);
    setSpoofing(Boolean(cur.location));
    if (firstSync) {
      // Reopening the page mid-run: jump to the matching mode.
      if (cur.playback?.running) setMode(cur.playback.kind);
      else if (cur.location) placePin(cur.location, { push: false });
    }
  }
  firstSync = false;
}

$("refresh").onclick = () => loadDevices().then(() => setStatus("")).catch(fail);
$("device").onchange = () => {
  firstSync = true;
  showDevmode(false);
  loadDevices().catch(fail);
};

// ---------------------------------------------------------------------------
// Developer Mode helper (status + reveal; the user turns it on, on the phone)
// ---------------------------------------------------------------------------
const devmodeChecked = new Set();

function showDevmode(off) {
  $("devmode").hidden = !off;
}

/** Reads Developer Mode status. Quiet unless `announce`, since a locked phone can't answer. */
async function checkDevmode(id, { announce = false } = {}) {
  try {
    const q = new URLSearchParams(id ? { udid: id } : {});
    const { enabled } = await api(`/devmode?${q}`);
    if (id && id !== udid()) return; // selection changed meanwhile
    showDevmode(!enabled);
    if (announce) setStatus(enabled ? "Developer Mode is on - you're ready to spoof." : "Developer Mode is still off.");
  } catch (e) {
    if (announce) fail(e);
  }
}

$("devmode-reveal").onclick = async () => {
  try {
    await api("/devmode/reveal", { method: "POST", json: { udid: udid() } });
    setStatus("Done - on the phone, open Settings -> Privacy & Security -> Developer Mode.");
  } catch (e) {
    fail(e);
  }
};

$("devmode-check").onclick = () => checkDevmode(udid(), { announce: true });

setInterval(() => {
  if (document.visibilityState === "visible") loadDevices().catch(() => {});
}, 1500);

// ---------------------------------------------------------------------------
// Start-up
// ---------------------------------------------------------------------------

/**
 * Centres the map on first open. iOS doesn't expose the phone's real GPS to a
 * computer, so: where the device is (spoofed) if anywhere, else this
 * computer's location (the phone is tethered or on the same network, so it's
 * normally nearby), else wherever the map was last left.
 */
function centreOnStart() {
  const here = live.status?.position || pinCoord();
  if (here) {
    map.setView([here.lat, here.lon], Math.max(map.getZoom(), 15));
    return;
  }
  if (!("geolocation" in navigator)) return;
  navigator.geolocation.getCurrentPosition(
    (p) => {
      if (userMoved || pin) return;
      map.setView([p.coords.latitude, p.coords.longitude], 16);
      setStatus("Centred on this computer's location (the phone's real GPS can't be read over USB/Wi-Fi).");
    },
    () => {}, // denied/unavailable: keep the last view
    { enableHighAccuracy: false, timeout: 10000, maximumAge: 10 * 60 * 1000 },
  );
}

/** Where we're running: `imhp serve` in a browser, or the desktop app. */
let env = { desktop: false, can_save: false };

setMode(mode);
(async () => {
  try {
    env = await api("/env");
  } catch {
    // Under `imhp serve` this fails without the token from the printed URL.
    setStatus("Missing access token - open the exact URL printed by `imhp serve`.", true);
    return;
  }
  document.documentElement.classList.toggle("desktop", env.desktop);
  addTiles(env.tiles);
  // Centre after the first device poll, so a phone that's already spoofing wins.
  loadDevices().catch(fail).finally(centreOnStart);
  api("/library").then(renderLibrary).catch(fail);
})();
