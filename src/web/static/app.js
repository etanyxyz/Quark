// TS6 Music Bot UI: state comes from SSE only (no polling); actions go
// through fetch/hx-post. Drag reorder uses plain HTML5 DnD.
"use strict";

const $ = (id) => document.getElementById(id);
let last = null;        // last rendered state (avoids reflow spam)
let dragging = false;   // suppress queue re-render mid-drag
let seeking = false;    // user is dragging the seek thumb

function api(path, body) {
  return fetch(path, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(body || {}),
  }).then(async (r) => {
    if (r.status === 401) { location = "/login"; throw new Error("unauthorized"); }
    const v = await r.json().catch(() => ({}));
    if (!r.ok) { toast(v.error || r.statusText); throw new Error(v.error || "api"); }
    return v;
  });
}

function toast(msg) {
  const t = $("toast");
  t.textContent = msg;
  t.hidden = false;
  clearTimeout(toast.h);
  toast.h = setTimeout(() => (t.hidden = true), 3000);
}

function fmt(secs) {
  if (!isFinite(secs) || secs < 0) secs = 0;
  const m = Math.floor(secs / 60), s = Math.floor(secs % 60);
  return m + ":" + String(s).padStart(2, "0");
}

// ---- render ----

function render(s) {
  if (!last || last.state !== s.state) {
    $("btn-play").textContent = s.state === "playing" ? "❚❚" : "▶";
  }
  if (!last || last.connection !== s.connection || last.presence !== s.presence) {
    const pill = $("conn-pill");
    const conn = s.connection, pres = s.presence;
    pill.textContent = conn === "connected"
      ? (pres === "occupied" ? "● live" : "● idle")
      : conn;
    pill.className = "pill " + (conn === "connected" ? "on" : "off");
    $("st-conn").textContent = conn;
    $("st-presence").textContent = pres;
  }
  $("st-state").textContent = s.state;
  if (s.error && (!last || last.error !== s.error)) toast("⚠ " + s.error);
  if (!last || last.override !== s.override) {
    if (s.override) $("st-override").textContent = s.override;
  }

  // now playing
  const cur = s.current && s.current.track;
  if (!last || (last.current && last.current.id) !== (s.current && s.current.id)) {
    $("np-title").textContent = cur ? cur.title : "Nothing playing";
    $("np-sub").textContent = cur ? [cur.artists.join(", "), cur.album].filter(Boolean).join(" — ") : "";
    const img = $("np-cover");
    if (cur && cur.cover) { img.src = "/api/cover/" + cur.cover; img.hidden = false; }
    else { img.hidden = true; }
    $("np-dur").textContent = cur ? fmt(cur.duration) : "0:00";
  }
  if (!seeking) {
    $("np-cur").textContent = fmt(s.position);
    const dur = cur ? cur.duration : 0;
    const el = $("seek");
    el.max = Math.max(dur, 1);
    el.value = Math.min(s.position, dur);
  }

  if (!last || last.volume !== s.volume) $("volume").value = s.volume;
  if (!last || last.shuffle !== s.shuffle) $("btn-shuffle").classList.toggle("act", s.shuffle);
  if (!last || last.repeat !== s.repeat) {
    $("btn-repeat").classList.toggle("act", s.repeat !== "off");
    $("btn-repeat").textContent = s.repeat === "one" ? "↻1" : "↻";
  }

  if (!dragging) renderQueue(s);
  last = s;
}

function renderQueue(s) {
  const ol = $("queue-list");
  const sig = s.queue.map((e) => e.id + ":" + e.track.title).join("|");
  if (ol.dataset.sig === sig) return;
  ol.dataset.sig = sig;
  ol.innerHTML = "";
  $("clear-queue").hidden = s.queue.length === 0;
  $("queue-empty").hidden = s.queue.length > 0;
  s.queue.forEach((e, i) => {
    const li = document.createElement("li");
    li.className = "qrow" + (s.current && s.current.id === e.id ? " cur" : "");
    li.draggable = true;
    li.dataset.i = i;
    const t = e.track;
    li.innerHTML =
      `<span class="qi">${i + 1}</span>` +
      `<span class="qt"><b></b><i></i></span>` +
      `<span class="qd">${fmt(t.duration)}</span>` +
      `<span class="qa">` +
      `<button class="mini" data-a="play" title="play now">▶</button>` +
      `<button class="mini" data-a="del" title="remove">✕</button></span>`;
    li.querySelector(".qt b").textContent = t.title;
    li.querySelector(".qt i").textContent = t.artists.join(", ");
    li.querySelector('[data-a="play"]').onclick = () =>
      api("/api/player/play", { ids: [t.id], start: i });
    li.querySelector('[data-a="del"]').onclick = () =>
      fetch("/api/queue/" + i, { method: "DELETE" }).then((r) => r.json());
    li.ondragstart = (ev) => { dragging = true; ev.dataTransfer.setData("text/plain", i); };
    li.ondragend = () => { dragging = false; };
    li.ondragover = (ev) => ev.preventDefault();
    li.ondrop = (ev) => {
      ev.preventDefault();
      const from = Number(ev.dataTransfer.getData("text/plain")), to = i;
      dragging = false;
      if (from !== to) api("/api/queue/move", { from, to });
    };
    ol.appendChild(li);
  });
}

// ---- controls ----

$("btn-play").onclick = () => api("/api/player/toggle");
$("seek").addEventListener("input", () => (seeking = true));
$("seek").addEventListener("change", (ev) => {
  seeking = false;
  api("/api/player/seek", { position_secs: Number(ev.target.value) });
});
$("volume").addEventListener("change", (ev) => api("/api/player/volume", { volume: Number(ev.target.value) }));
$("btn-shuffle").onclick = () => api("/api/player/mode", { shuffle: !(last && last.shuffle) });
$("btn-repeat").onclick = () => {
  const next = { off: "all", all: "one", one: "off" }[(last && last.repeat) || "off"];
  api("/api/player/mode", { repeat: next });
};
$("clear-queue").onclick = () => api("/api/queue/clear");

// ---- tabs ----

for (const b of document.querySelectorAll("#tabs .tab")) {
  b.onclick = () => {
    document.querySelectorAll("#tabs .tab").forEach((x) => x.classList.remove("active"));
    document.querySelectorAll(".view").forEach((x) => x.classList.remove("active"));
    b.classList.add("active");
    $("view-" + b.dataset.view).classList.add("active");
  };
}

// ---- library ----

const lib = { kind: "albums", page: 1, crumb: null };

for (const b of document.querySelectorAll("#lib-tabs .seg-b")) {
  b.onclick = () => {
    document.querySelectorAll("#lib-tabs .seg-b").forEach((x) => x.classList.remove("active"));
    b.classList.add("active");
    lib.kind = b.dataset.kind;
    lib.page = 1;
    lib.crumb = null;
    loadLib();
  };
}
$("pg-prev").onclick = () => { if (lib.page > 1) { lib.page--; loadLib(); } };
$("pg-next").onclick = () => { lib.page++; loadLib(); };
$("lib-back").onclick = () => { lib.crumb = null; loadLib(); };
$("search-form").onsubmit = (ev) => {
  ev.preventDefault();
  const q = $("search-input").value.trim();
  if (q) lib.crumb = { kind: "search", label: q };
  loadLib();
};

function card(el) {
  const c = document.createElement("button");
  c.className = "card-l";
  c.type = "button";
  c.innerHTML = `<div class="cover"></div><b></b><i></i>`;
  if (el.cover) c.querySelector(".cover").style.backgroundImage = `url(/api/cover/${el.cover})`;
  c.querySelector("b").textContent = el.title || el.name || "?";
  c.querySelector("i").textContent = (el.artists || []).join(", ") || (el.count ? el.count + " tracks" : "");
  c.onclick = () => {
    lib.crumb = { kind: lib.kind === "artists" ? "artist" : lib.kind, id: el.id, label: el.title || el.name };
    loadLib();
  };
  return c;
}

function trackRow(t) {
  const r = document.createElement("div");
  r.className = "trow";
  r.innerHTML = `<button class="mini" title="play now">▶</button><button class="mini" title="queue next">+</button><span class="tt"></span><span class="td">${fmt(t.duration)}</span>`;
  r.querySelector(".tt").textContent = (t.artists.length ? t.artists.join(", ") + " — " : "") + t.title;
  r.children[0].onclick = () => api("/api/player/play", { ids: [t.id] });
  r.children[1].onclick = () => api("/api/queue", { ids: [t.id], where: "end" });
  return r;
}

async function loadLib() {
  const grid = $("lib-grid");
  grid.innerHTML = `<p class="muted">loading…</p>`;
  $("lib-back").hidden = !lib.crumb;
  let items, isTracks = false;
  try {
    if (lib.crumb && lib.crumb.kind === "search") {
      items = (await (await fetch("/api/library/search?q=" + encodeURIComponent(lib.crumb.label))).json()).items;
      isTracks = true;
    } else if (lib.crumb && lib.crumb.id) {
      const kind = lib.crumb.kind === "artist" ? "artists" : lib.crumb.kind;
      // artist id -> albums; album/playlist id -> tracks
      if (kind === "artists") {
        items = (await (await fetch("/api/library/albums?page=" + lib.page)).json()).items;
      } else {
        items = (await (await fetch(`/api/library/${kind}/${lib.crumb.id}/tracks`)).json()).items;
        isTracks = true;
      }
    } else {
      items = (await (await fetch(`/api/library/${lib.kind}?page=${lib.page}`)).json()).items;
    }
  } catch (e) {
    grid.innerHTML = `<p class="muted">failed to load</p>`;
    return;
  }
  grid.innerHTML = "";
  $("pg-num").textContent = lib.crumb ? "" : lib.page;
  for (const el of items || []) grid.appendChild(isTracks ? trackRow(el) : card(el));
  if (!items || !items.length) grid.innerHTML = `<p class="muted">nothing here</p>`;
}

// ---- SSE ----

function connect() {
  const es = new EventSource("/events");
  es.addEventListener("state", (ev) => render(JSON.parse(ev.data)));
  es.onopen = () => { $("conn-pill").textContent = "web ✓"; };
  es.onerror = () => { /* EventSource auto-reconnects */ };
}

// status extras (version/override arrive via /api/status)
fetch("/api/status", { headers: { accept: "application/json" } })
  .then((r) => (r.ok ? r.json() : null))
  .then((v) => {
    if (v) {
      $("st-version").textContent = v.version;
      $("st-override").textContent = v.override;
      render(v);
    }
  });
loadLib();
connect();
