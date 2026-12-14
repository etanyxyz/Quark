// Quark UI. State arrives over SSE; actions go through fetch.
// Library routing is hash-based so back/forward and refresh behave.
"use strict";

const $ = (id) => document.getElementById(id);
const el = (tag, cls, text) => {
  const n = document.createElement(tag);
  if (cls) n.className = cls;
  if (text != null) n.textContent = text;
  return n;
};

// ---------------- icons ----------------
// One consistent stroke-based SVG set (24×24) replaces the old unicode
// glyphs, which rendered off-baseline and differed across platforms.
const ICONS = {
  play: '<polygon points="6.5 4.5 20 12 6.5 19.5" fill="currentColor" stroke="currentColor" stroke-width="1.5" stroke-linejoin="round"/>',
  pause: '<rect x="6" y="4.5" width="4" height="15" rx="1.2" fill="currentColor" stroke="none"/><rect x="14" y="4.5" width="4" height="15" rx="1.2" fill="currentColor" stroke="none"/>',
  prev: '<path d="M19 5.5v13a.7.7 0 0 1-1.1.6L8 12.6a.7.7 0 0 1 0-1.2l9.9-6.5a.7.7 0 0 1 1.1.6z" fill="currentColor" stroke="none"/><rect x="4" y="5" width="2.4" height="14" rx="1.2" fill="currentColor" stroke="none"/>',
  next: '<path d="M5 5.5v13a.7.7 0 0 0 1.1.6l9.9-6.5a.7.7 0 0 0 0-1.2L6.1 4.9a.7.7 0 0 0-1.1.6z" fill="currentColor" stroke="none"/><rect x="17.6" y="5" width="2.4" height="14" rx="1.2" fill="currentColor" stroke="none"/>',
  stop: '<rect x="5.5" y="5.5" width="13" height="13" rx="2" fill="currentColor" stroke="none"/>',
  plus: '<line x1="12" y1="5" x2="12" y2="19"/><line x1="5" y1="12" x2="19" y2="12"/>',
  playlist: '<line x1="3" y1="6" x2="15" y2="6"/><line x1="3" y1="12" x2="15" y2="12"/><line x1="3" y1="18" x2="11" y2="18"/><line x1="18" y1="13" x2="18" y2="21"/><line x1="14" y1="17" x2="22" y2="17"/>',
  x: '<line x1="18" y1="6" x2="6" y2="18"/><line x1="6" y1="6" x2="18" y2="18"/>',
  up: '<polyline points="6 14 12 8 18 14"/>',
  down: '<polyline points="6 10 12 16 18 10"/>',
  grip: '<circle cx="9" cy="6" r="1.4" fill="currentColor" stroke="none"/><circle cx="15" cy="6" r="1.4" fill="currentColor" stroke="none"/><circle cx="9" cy="12" r="1.4" fill="currentColor" stroke="none"/><circle cx="15" cy="12" r="1.4" fill="currentColor" stroke="none"/><circle cx="9" cy="18" r="1.4" fill="currentColor" stroke="none"/><circle cx="15" cy="18" r="1.4" fill="currentColor" stroke="none"/>',
};
function icon(name) {
  const s = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  s.setAttribute("viewBox", "0 0 24 24");
  s.setAttribute("class", "ic");
  s.setAttribute("aria-hidden", "true");
  s.innerHTML = ICONS[name];
  return s;
}
function iconBtn(cls, name, title) {
  const b = el("button", cls);
  b.appendChild(icon(name));
  if (title) { b.title = title; b.setAttribute("aria-label", title); }
  return b;
}

let last = null;        // last SSE state
let dragging = false;   // queue drag in progress
let seeking = false;    // user dragging the seek thumb

// ---------------- api ----------------
async function api(path, body, method) {
  const r = await fetch(path, {
    method: method || "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(body || {}),
  });
  if (r.status === 401) { location.href = "/login"; throw new Error("unauthorized"); }
  const v = await r.json().catch(() => ({}));
  if (!r.ok) { toast(v.error || r.statusText); throw new Error(v.error || "api"); }
  return v;
}
async function getJSON(path) {
  const r = await fetch(path, { headers: { accept: "application/json" } });
  if (r.status === 401) { location.href = "/login"; throw new Error("unauthorized"); }
  if (!r.ok) throw new Error(await r.text());
  return r.json();
}

function toast(msg) {
  const t = $("toast");
  t.textContent = msg;
  t.hidden = false;
  clearTimeout(toast.h);
  toast.h = setTimeout(() => (t.hidden = true), 4000);
}

function fmt(secs) {
  if (!isFinite(secs) || secs < 0) secs = 0;
  const s = Math.floor(secs % 60), m = Math.floor(secs / 60);
  const h = Math.floor(m / 60);
  if (h > 0) return `${h}:${String(m % 60).padStart(2, "0")}:${String(s).padStart(2, "0")}`;
  return `${m}:${String(s).padStart(2, "0")}`;
}
function fmtLong(secs) {
  const s = Math.round(secs);
  const h = Math.floor(s / 3600), m = Math.round((s % 3600) / 60);
  if (h > 0) return `${h} hr ${m} min`;
  return `${m} min`;
}

// ---------------- artwork ----------------
// Artist names as library deep links when ids are known (track_val carries
// artist_ids parallel to artists); plain text otherwise.
function artistLinksHtml(t) {
  const names = t.artists || [], ids = t.artist_ids || [];
  return names.map((n, i) => ids[i]
    ? `<a href="#/library/artist/${encodeURIComponent(ids[i])}" class="np-link">${escapeHtml(n)}</a>`
    : escapeHtml(n)).join(", ");
}
function npSubHtml(cur) {
  const parts = [];
  const a = artistLinksHtml(cur);
  if (a) parts.push(a);
  if (cur.album) {
    parts.push(cur.album_id
      ? `<a href="#/library/album/${encodeURIComponent(cur.album_id)}" class="np-link">${escapeHtml(cur.album)}</a>`
      : escapeHtml(cur.album));
  }
  return parts.join(" · ");
}

function coverBox(itemId, cls, round) {
  const box = el("div", "art" + (round ? " round" : "") + (cls ? " " + cls : ""));
  if (itemId) {
    const img = el("img");
    img.loading = "lazy";
    img.alt = "";
    img.src = "/api/cover/" + itemId;
    img.onerror = () => { box.innerHTML = ""; box.appendChild(el("div", "ph", "♪")); };
    box.appendChild(img);
  } else {
    box.appendChild(el("div", "ph", "♪"));
  }
  return box;
}

// Gradient from the cover art (Spotify-like hero).
function heroFromImage(hero, img) {
  if (!img) return;
  const paint = () => {
    try {
      const c = document.createElement("canvas");
      c.width = c.height = 8;
      const g = c.getContext("2d", { willReadFrequently: true });
      g.drawImage(img, 0, 0, 8, 8);
      const d = g.getImageData(0, 0, 8, 8).data;
      let r = 0, gg = 0, b = 0, n = 0;
      for (let i = 0; i < d.length; i += 4) {
        const lum = (d[i] * 0.299 + d[i + 1] * 0.587 + d[i + 2] * 0.114);
        if (lum < 12) continue;
        r += d[i]; gg += d[i + 1]; b += d[i + 2]; n++;
      }
      if (!n) return;
      r = Math.round(r / n); gg = Math.round(gg / n); b = Math.round(b / n);
      const mix = (v, f) => Math.min(255, Math.round(v * f + 26));
      hero.style.setProperty("--hero-a", `rgb(${mix(r, .95)} ${mix(gg, .95)} ${mix(b, .95)})`);
      hero.style.setProperty("--hero-b", `rgb(${mix(r, .35)} ${mix(gg, .35)} ${mix(b, .35)})`);
    } catch { /* canvas may be tainted; keep default gradient */ }
  };
  if (img.complete) paint(); else img.onload = paint;
}

// ---------------- render: state ----------------
function render(s) {
  // connection pill
  if (!last || last.connection !== s.connection || last.presence !== s.presence) {
    const p = $("conn-pill");
    const conn = s.connection;
    p.textContent = conn === "connected"
      ? (s.presence === "occupied" ? "live" : "idle")
      : conn;
    p.className = "pill " + (conn === "connected" ? "on" : conn === "connecting" ? "warn" : "off");
    const dot = $("st-conn");
    dot.textContent = conn;
    dot.className = "dot-pill " + (conn === "connected" ? "on" : "off");
    $("st-presence").textContent = s.presence;
  }
  if (!last || last.state !== s.state) {
    $("st-state").textContent = s.state;
    $("btn-play").replaceChildren(icon(s.state === "playing" ? "pause" : "play"));
    $("btn-play").setAttribute("aria-label", s.state === "playing" ? "Pause" : "Play");
  }
  // The override label must track live actions/SSE, not just page load.
  if (!last || last.override !== s.override) {
    $("st-override").textContent = s.override || "auto";
  }
  if (s.error && (!last || last.error !== s.error)) toast("⚠ " + s.error);

  // now playing
  const cur = s.current && s.current.track;
  const curId = s.current && s.current.id;
  if (!last || !last.current || last.current.id !== curId) {
    $("np-title").textContent = cur ? cur.title : "Nothing playing";
    $("sh-title").textContent = $("np-title").textContent;
    // Artist/album are deep links into the library (feature: tap to jump).
    const subHtml = cur ? npSubHtml(cur) : "";
    $("np-sub").innerHTML = subHtml;
    $("sh-sub").innerHTML = subHtml;
    const src = cur && cur.cover ? "/api/cover/" + cur.cover : null;
    for (const [img, ph] of [["np-cover", "np-ph"], ["sh-cover", "sh-ph"]]) {
      const im = $(img), box = $(ph);
      if (src) { im.src = src; im.hidden = false; box.style.display = "none"; }
      else { im.hidden = true; box.style.display = ""; }
    }
    $("np-dur").textContent = cur ? fmt(cur.duration) : "0:00";
    $("sh-dur").textContent = $("np-dur").textContent;
    // Keep the Recently played view fresh as tracks change.
    if (location.hash.startsWith("#/library/recent")) renderRecent();
  }
  if (!seeking) {
    const dur = cur ? cur.duration : 0;
    const pos = Math.min(s.position, dur || 0);
    $("np-cur").textContent = fmt(pos);
    $("sh-cur").textContent = fmt(pos);
    for (const id of ["seek", "sh-seek"]) {
      const r = $(id);
      r.max = Math.max(dur, 1);
      r.value = pos;
    }
  }
  if (!last || last.volume !== s.volume) {
    $("volume").value = s.volume;
    $("sh-volume").value = s.volume;
  }
  if (!last || last.state !== s.state) {
    $("sh-play").replaceChildren(icon(s.state === "playing" ? "pause" : "play"));
    $("sh-play").setAttribute("aria-label", s.state === "playing" ? "Pause" : "Play");
  }
  if (!last || last.shuffle !== s.shuffle) {
    $("btn-shuffle").classList.toggle("act", s.shuffle);
    $("btn-shuffle").setAttribute("aria-pressed", String(!!s.shuffle));
  }
  if (!last || last.repeat !== s.repeat) {
    const b = $("btn-repeat");
    b.classList.toggle("act", s.repeat !== "off");
    b.classList.toggle("one", s.repeat === "one");
    b.setAttribute("aria-pressed", String(s.repeat !== "off"));
  }
  renderAudioSettings(s);
  if (!dragging) renderQueue(s);
  last = s;
}

// ---------------- audio settings (whisper + quality) ----------------
function renderAudioSettings(s) {
  const w = $("set-whisper"), q = $("set-quality");
  const kbps = s.bitrate_kbps ?? 128;
  // Don't fight the user while they are interacting with a control.
  if (document.activeElement !== w) w.checked = !!s.whisper;
  // Normal voice is capped at 128 kbps by TS6; higher needs whisper mode.
  for (const o of q.options) o.disabled = !s.whisper && Number(o.value) > 128;
  if (![...q.options].some((o) => o.value === String(kbps))) {
    const o = el("option", null, `${kbps} kbps`);
    o.value = String(kbps);
    q.appendChild(o);
  }
  if (document.activeElement !== q) q.value = String(kbps);
  $("st-bitrate").textContent = kbps;
  $("st-whisper-tag").hidden = !s.whisper;
  $("set-hint").textContent = s.whisper
    ? "Whisper packets bypass TS6's 500-byte voice cap — up to 510 kbps on stock servers."
    : "TS6 caps normal voice at 128 kbps. Enable whisper mode for higher quality.";
}

function renderQueue(s) {
  const ol = $("queue-list");
  // Include the current entry: the highlight/equalizer must follow track
  // changes even when the queue composition is unchanged.
  const sig = (s.current ? s.current.id : "-") + "|" +
    s.queue.map((e) => e.id + ":" + e.track.title).join("|");
  if (ol.dataset.sig === sig) return;
  ol.dataset.sig = sig;
  ol.innerHTML = "";
  $("clear-queue").hidden = s.queue.length === 0;
  $("queue-empty").hidden = s.queue.length > 0;
  const total = s.queue.reduce((a, e) => a + e.track.duration, 0);
  $("q-summary").textContent = s.queue.length
    ? `${s.queue.length} track${s.queue.length > 1 ? "s" : ""} · ${fmtLong(total)}`
    : "";
  s.queue.forEach((e, i) => {
    const t = e.track;
    const li = el("li", "qrow" + (s.current && s.current.id === e.id ? " cur" : ""));
    li.draggable = true;
    li.dataset.i = i;
    const handle = el("span", "drag");
    handle.appendChild(icon("grip"));
    handle.title = "Drag to reorder";
    li.appendChild(handle);
    li.appendChild(coverBox(t.cover, "", false));
    const tt = el("div", "t");
    const b = el("b");
    if (s.current && s.current.id === e.id) {
      const eq = el("span", "eq");
      eq.append(el("i"), el("i"), el("i"));
      b.appendChild(eq);
    }
    b.appendChild(document.createTextNode(t.title));
    tt.appendChild(b);
    tt.appendChild(el("i", null, [t.artists.join(", "), t.album].filter(Boolean).join(" · ")));
    li.appendChild(tt);
    li.appendChild(el("span", "d", fmt(t.duration)));
    const acts = el("span", "acts");
    const play = iconBtn("mini", "play", "Play now");
    play.onclick = () => api("/api/player/play", { ids: [t.id], start: i });
    const up = iconBtn("mini ghost", "up", "Move up");
    up.onclick = () => i > 0 && api("/api/queue/move", { id: e.id, to: i - 1 });
    const down = iconBtn("mini ghost", "down", "Move down");
    down.onclick = () => i < s.queue.length - 1 && api("/api/queue/move", { id: e.id, to: i + 1 });
    const rm = iconBtn("mini ghost", "x", "Remove");
    rm.onclick = () => fetch("/api/queue/id/" + e.id, { method: "DELETE" })
      .then(async (r) => { if (!r.ok) toast((await r.json().catch(() => ({}))).error || "remove failed"); });
    const pl = iconBtn("mini ghost", "playlist", "Add to playlist");
    pl.onclick = () => addToPlaylistPicker([t.id]);
    acts.append(play, up, down, pl, rm);
    li.appendChild(acts);
    // Drag carries the entry id (not the index): indices go stale between
    // dragstart and drop when SSE re-renders the queue (#20).
    li.ondragstart = (ev) => { dragging = true; ev.dataTransfer.setData("text/plain", String(e.id)); };
    li.ondragend = () => { dragging = false; };
    li.ondragover = (ev) => ev.preventDefault();
    li.ondrop = (ev) => {
      ev.preventDefault();
      const srcId = Number(ev.dataTransfer.getData("text/plain"));
      dragging = false;
      if (srcId !== e.id) api("/api/queue/move", { id: srcId, to: i });
    };
    ol.appendChild(li);
  });
}

// ---------------- routing ----------------
const TABS = ["queue", "library", "status"];

function showTab(name) {
  document.querySelectorAll("#tabs .tab").forEach((b) =>
    b.classList.toggle("active", b.dataset.view === name));
  for (const v of TABS) $("view-" + v).classList.toggle("active", v === name);
}

function route() {
  // Default view: the library (the queue rail is always visible on desktop).
  const h = (location.hash || "#/library/artists").replace(/^#\/?/, "");
  const parts = h.split("/").filter(Boolean);
  const tab = parts[0] && TABS.includes(parts[0]) ? parts[0] : "library";
  showTab(tab);
  if (tab === "library") {
    const kind = parts[1] || "artists";
    const a = parts[2];
    if (kind === "search") renderSearch(parts.slice(2).join("/"), true);
    else if (kind === "recent") renderRecent();
    else if (["artist", "album", "playlist"].includes(kind) && a) renderDetail(kind, a);
    else {
      libState.kind = ["artists", "albums", "playlists"].includes(kind) ? kind : "artists";
      renderLibrary();
    }
  }
}
window.addEventListener("hashchange", route);

const libState = {
  kind: "artists",
  view: localStorage.getItem("quark-lib-view") === "list" ? "list" : "tiles",
  cache: {}, // kind -> items (whole library; server-side cached too)
};

function go(hash) { location.hash = hash; }

// ---------------- library: browse (single scroll, tiles/list, A-Z) ----------------
function setLibChrome({ title, tab, back, browse }) {
  $("lib-title").textContent = title;
  $("lib-back").hidden = !back;
  $("lib-tabs").style.display = tab ? "" : "none";
  $("lib-view").style.display = browse ? "" : "none";
  $("pl-new").hidden = !(browse && tab === "playlists");
  if (!browse) $("az-rail").hidden = true;
  if (tab) {
    document.querySelectorAll("#lib-tabs .seg-b").forEach((b) =>
      b.classList.toggle("active", b.dataset.kind === tab));
  }
}

function syncViewToggle() {
  document.querySelectorAll("#lib-view .seg-b").forEach((b) =>
    b.classList.toggle("active", b.dataset.viewmode === libState.view));
}

const LETTERS = ["#", ..."ABCDEFGHIJKLMNOPQRSTUVWXYZ".split("")];
function letterOf(name) {
  // Bucket like Jellyfin's SortName: leading articles don't count, so
  // "The Beatles" lives under B and the letter sections stay contiguous.
  const s = (name || "#").trim().replace(/^(the|a|an)\s+/i, "");
  const c = s.charAt(0).toUpperCase();
  return c >= "A" && c <= "Z" ? c : "#";
}

function letterDiv(letter) {
  const d = el("div", "letter-div", letter);
  d.id = "letter-" + letter;
  return d;
}

function buildRail(kind, items) {
  const rail = $("az-rail");
  rail.innerHTML = "";
  if (kind !== "artists" || !items.length) { rail.hidden = true; return; }
  const present = new Set(items.map((it) => letterOf(it.name)));
  for (const L of LETTERS) {
    const b = el("button", null, L);
    b.disabled = !present.has(L);
    b.onclick = () => {
      const t = document.getElementById("letter-" + L);
      if (t) t.scrollIntoView({ behavior: "smooth", block: "start" });
    };
    rail.appendChild(b);
  }
  rail.hidden = false;
}

function libMeta(kind, it) {
  if (kind === "artists") return "Artist";
  if (kind === "albums") {
    return [(it.artists || []).join(", "), it.year,
      it.count ? `${it.count} tracks` : ""].filter(Boolean).join(" · ");
  }
  return it.count ? `${it.count} tracks` : "Playlist";
}

function libCard(kind, it) {
  let card;
  if (kind === "artists") {
    card = el("button", "card-l round");
    card.appendChild(coverBox(it.cover, "", true));
    card.appendChild(el("b", null, it.name));
    card.appendChild(el("i", null, "Artist"));
    card.onclick = () => go(`#/library/artist/${it.id}`);
  } else if (kind === "albums") {
    card = el("button", "card-l");
    card.appendChild(coverBox(it.cover, "", false));
    card.appendChild(el("b", null, it.title));
    card.appendChild(el("i", null,
      [(it.artists || []).join(", "), it.year].filter(Boolean).join(" · ")));
    card.onclick = () => go(`#/library/album/${it.id}`);
  } else {
    card = el("button", "card-l");
    const ph = el("div", "ph");
    ph.appendChild(icon("playlist"));
    card.appendChild(el("div", "art").appendChild(ph).parentNode);
    card.appendChild(el("b", null, it.name));
    card.appendChild(el("i", null, it.count ? `${it.count} tracks` : "Playlist"));
    card.onclick = () => go(`#/library/playlist/${it.id}`);
  }
  return card;
}

async function libTracks(kind, it) {
  const d = await getJSON(`/api/library/${kind}/${it.id}/tracks`);
  return d.items || [];
}

function libRow(kind, it) {
  const row = el("div", "lrow");
  row.appendChild(coverBox(it.cover, "", kind === "artists"));
  const t = el("div", "t");
  t.appendChild(el("b", null, it.name || it.title));
  t.appendChild(el("i", null, libMeta(kind, it)));
  row.appendChild(t);
  if (kind !== "artists") {
    const acts = el("span", "acts");
    const play = iconBtn("mini", "play", "Play all");
    play.onclick = async (ev) => {
      ev.stopPropagation();
      const tracks = await libTracks(kind, it).catch(() => []);
      if (tracks.length) api("/api/player/play", { ids: tracks.map((x) => x.id) }).catch(() => {});
    };
    const q = iconBtn("mini ghost", "plus", "Queue all");
    q.onclick = async (ev) => {
      ev.stopPropagation();
      const tracks = await libTracks(kind, it).catch(() => []);
      if (tracks.length) api("/api/queue", { ids: tracks.map((x) => x.id), where: "end" }).catch(() => {});
    };
    acts.append(play, q);
    row.appendChild(acts);
  }
  row.onclick = () => go(`#/library/${kind === "artists" ? "artist" : kind === "albums" ? "album" : "playlist"}/${it.id}`);
  return row;
}

async function renderLibrary() {
  const kind = libState.kind;
  setLibChrome({
    title: kind === "artists" ? "Artists" : kind === "albums" ? "Albums" : "Playlists",
    tab: kind, back: false, browse: true,
  });
  syncViewToggle();
  const body = $("lib-body");
  // Playlists always refetch: they can change from Jellyfin at any time
  // (server-side TTL cache keeps this cheap). Artists/albums cache per session.
  let items = kind === "playlists" ? null : libState.cache[kind];
  if (!items) {
    body.innerHTML = "";
    for (let i = 0; i < 12; i++) body.appendChild(el("div", "skel skel-row"));
    try {
      const data = await getJSON(`/api/library/${kind}?page=1&limit=10000`);
      items = data.items || [];
      if (kind !== "playlists") libState.cache[kind] = items;
    } catch {
      body.innerHTML = `<p class="muted">could not load the library</p>`;
      $("az-rail").hidden = true;
      return;
    }
  }
  const t0 = performance.now();
  body.innerHTML = "";
  if (!items.length) {
    body.appendChild(el("p", "muted", "nothing here"));
    $("az-rail").hidden = true;
    return;
  }
  const list = libState.view === "list";
  const wrap = el("div", list ? "lib-list" : "grid");
  let lastLetter = null;
  for (const it of items) {
    if (kind === "artists") {
      const L = letterOf(it.name);
      if (L !== lastLetter) { lastLetter = L; wrap.appendChild(letterDiv(L)); }
    }
    wrap.appendChild(list ? libRow(kind, it) : libCard(kind, it));
  }
  body.appendChild(wrap);
  buildRail(kind, items);
  if (performance.now() - t0 > 250) {
    console.warn(`library render ${kind}: ${(performance.now() - t0).toFixed(0)}ms for ${items.length} items`);
  }
}

document.querySelectorAll("#lib-view .seg-b").forEach((b) => {
  b.onclick = () => {
    libState.view = b.dataset.viewmode;
    localStorage.setItem("quark-lib-view", libState.view);
    renderLibrary();
  };
});

// ---------------- library: search (as-you-type) ----------------
let searchSeq = 0;
async function renderSearch(term, fromRoute) {
  const body = $("lib-body");
  term = decodeURIComponent(term || "").trim();
  const seq = ++searchSeq;
  setLibChrome({ title: term ? `Results for “${term}”` : "Search", tab: null, back: true });
  // Don't fight the user's caret while they type; only sync on route-driven
  // renders (back/forward, refresh, submit).
  const input = $("search-input");
  if (fromRoute || document.activeElement !== input) input.value = term;
  if (!term) {
    body.innerHTML = `<p class="muted">Type to search artists, albums and tracks.</p>`;
    delete body.dataset.hasResults;
    return;
  }
  // Keep previous results visible while the new query is in flight.
  if (!body.dataset.hasResults) {
    body.innerHTML = "";
    for (let i = 0; i < 8; i++) body.appendChild(el("div", "skel skel-row"));
  }
  let data;
  try { data = await getJSON("/api/library/search-all?q=" + encodeURIComponent(term)); }
  catch {
    if (seq !== searchSeq) return;
    body.innerHTML = `<p class="muted">search failed</p>`;
    delete body.dataset.hasResults;
    return;
  }
  if (seq !== searchSeq) return; // a newer query superseded this one
  body.innerHTML = "";

  const section = (title, node) => {
    if (!node) return;
    const h = el("h2", "lib-title", title);
    h.style.fontSize = "17px";
    h.style.marginTop = "18px";
    body.append(h, node);
  };
  const empty = !(data.artists?.length || data.albums?.length || data.tracks?.length);
  body.dataset.hasResults = "1";
  if (empty) { body.appendChild(el("p", "muted", "no results")); return; }

  if (data.artists?.length) {
    const g = el("div", "grid");
    for (const a of data.artists) {
      const c = el("button", "card-l round");
      c.appendChild(coverBox(a.cover, "", true));
      c.appendChild(el("b", null, a.name));
      c.appendChild(el("i", null, "Artist"));
      c.onclick = () => go(`#/library/artist/${a.id}`);
      g.appendChild(c);
    }
    section("Artists", g);
  }
  if (data.albums?.length) {
    const g = el("div", "grid");
    for (const a of data.albums) {
      const c = el("button", "card-l");
      c.appendChild(coverBox(a.cover, "", false));
      c.appendChild(el("b", null, a.title));
      c.appendChild(el("i", null, [(a.artists || []).join(", "), a.year].filter(Boolean).join(" · ")));
      c.onclick = () => go(`#/library/album/${a.id}`);
      g.appendChild(c);
    }
    section("Albums", g);
  }
  if (data.tracks?.length) section("Tracks", trackTable(data.tracks, null));
}

// ---------------- library: detail pages ----------------
function heroNode({ eyebrow, title, subHtml, art, round, cover, buttons }) {
  const hero = el("div", "hero");
  const artBox = coverBox(cover, "", round);
  artBox.className = "art" + (round ? " round" : "");
  hero.appendChild(artBox);
  const meta = el("div", "meta");
  meta.appendChild(el("span", "eyebrow", eyebrow));
  meta.appendChild(el("h1", null, title));
  const sub = el("p", "sub");
  sub.innerHTML = subHtml;
  meta.appendChild(sub);
  if (buttons?.length) {
    const row = el("div", "row");
    row.append(...buttons);
    meta.appendChild(row);
  }
  hero.appendChild(meta);
  const img = artBox.querySelector("img");
  if (img) heroFromImage(hero, img);
  return hero;
}

function trackTable(tracks, opts) {
  const wrap = el("table", "tracks");
  const thead = el("thead");
  const hr = el("tr");
  hr.append(el("th", "num", "#"), el("th", null, "Title"), el("th", "d hide-sm", "⏱"), el("th", "acts", ""));
  thead.appendChild(hr);
  const tbody = el("tbody");
  const curId = opts?.currentId;
  tracks.forEach((t, i) => {
    const tr = el("tr", curId === t.id ? "cur" : "");
    tr.appendChild(el("td", "num", String(i + 1)));
    const tc = el("td");
    const cell = el("div", "tcell");
    cell.appendChild(coverBox(t.cover, "", false));
    const tx = el("div", "t");
    tx.appendChild(el("b", null, t.title));
    const ar = el("span");
    ar.innerHTML = artistLinksHtml(t);
    tx.appendChild(ar);
    cell.appendChild(tx);
    tc.appendChild(cell);
    tr.appendChild(tc);
    tr.appendChild(el("td", "d hide-sm", fmt(t.duration)));
    const acts = el("td", "acts");
    const play = iconBtn("mini", "play", "Play");
    play.onclick = () => api("/api/player/play", { ids: tracks.map((x) => x.id), start: i });
    const q = iconBtn("mini ghost", "plus", "Add to queue");
    q.onclick = () => api("/api/queue", { ids: [t.id], where: "end" });
    const pl = iconBtn("mini ghost", "playlist", "Add to playlist");
    pl.onclick = () => addToPlaylistPicker([t.id]);
    acts.append(play, q, pl);
    // Playlist pages get a per-entry remove button (Jellyfin entryIds).
    if (opts?.playlistId && t.entry_id) {
      const rm = iconBtn("mini ghost danger", "x", "Remove from playlist");
      rm.onclick = async () => {
        try {
          await api(`/api/playlists/${opts.playlistId}/tracks`, { entry_ids: [t.entry_id] }, "DELETE");
          toast("Removed from playlist");
          renderDetail("playlist", opts.playlistId);
        } catch { /* toast shown by api() */ }
      };
      acts.appendChild(rm);
    }
    tr.appendChild(acts);
    tbody.appendChild(tr);
  });
  wrap.append(thead, tbody);
  return wrap;
}

async function renderDetail(kind, id) {
  const body = $("lib-body");
  setLibChrome({ title: "", tab: null, back: true });
  body.innerHTML = "";
  for (let i = 0; i < 8; i++) body.appendChild(el("div", "skel skel-row"));
  try {
    if (kind === "album") {
      const d = await getJSON(`/api/library/albums/${id}`);
      const a = d.album, tracks = d.tracks || [];
      body.innerHTML = "";
      body.appendChild(heroNode({
        eyebrow: "Album",
        title: a.title,
        cover: a.cover, round: false,
        subHtml: `<b>${escapeHtml(a.artists.join(", ") || "Unknown artist")}</b>` +
          (a.year ? ` · ${a.year}` : "") +
          ` · ${tracks.length} song${tracks.length === 1 ? "" : "s"} · ${fmtLong(tracks.reduce((x, t) => x + t.duration, 0))}`,
        buttons: [
          playAllButton(tracks),
          queueAllButton(tracks),
        ],
      }));
      body.appendChild(trackTable(tracks, { currentId: last?.current?.track?.id }));
    } else if (kind === "artist") {
      const d = await getJSON(`/api/library/artists/${id}`);
      const a = d.artist, albums = d.albums || [], tracks = d.tracks || [];
      body.innerHTML = "";
      body.appendChild(heroNode({
        eyebrow: "Artist",
        title: a.name,
        cover: a.cover, round: true,
        subHtml: `${albums.length} album${albums.length === 1 ? "" : "s"}` +
          (tracks.length ? ` · ${tracks.length} popular tracks` : ""),
        buttons: [playAllButton(tracks), queueAllButton(tracks)],
      }));
      const h = el("h2", "lib-title", "Popular");
      h.style.fontSize = "17px";
      body.appendChild(h);
      body.appendChild(trackTable(tracks, { currentId: last?.current?.track?.id }));
      if (albums.length) {
        const h2 = el("h2", "lib-title", "Albums");
        h2.style.fontSize = "17px";
        h2.style.marginTop = "22px";
        body.appendChild(h2);
        const g = el("div", "grid");
        for (const al of albums) {
          const c = el("button", "card-l");
          c.appendChild(coverBox(al.cover, "", false));
          c.appendChild(el("b", null, al.title));
          c.appendChild(el("i", null, [al.year, al.count ? `${al.count} tracks` : ""].filter(Boolean).join(" · ")));
          c.onclick = () => go(`#/library/album/${al.id}`);
          g.appendChild(c);
        }
        body.appendChild(g);
      }
    } else {
      // playlist (managed here; writes sync to Jellyfin)
      const [pl, d] = await Promise.all([
        getJSON(`/api/library/playlists?page=1&limit=10000`),
        getJSON(`/api/library/playlists/${id}/tracks`),
      ]);
      const meta = (pl.items || []).find((p) => p.id === id) || { name: "Playlist" };
      const tracks = d.items || [];
      body.innerHTML = "";
      const rename = el("button", "ghost", "Rename");
      rename.onclick = () => renamePlaylistDialog(id, meta.name);
      const del = el("button", "ghost danger", "Delete");
      del.onclick = () => deletePlaylistDialog(id, meta.name);
      body.appendChild(heroNode({
        eyebrow: "Playlist",
        title: meta.name,
        cover: null, round: false,
        subHtml: `${tracks.length} track${tracks.length === 1 ? "" : "s"} · ${fmtLong(tracks.reduce((x, t) => x + t.duration, 0))}`,
        buttons: [playAllButton(tracks), queueAllButton(tracks), rename, del],
      }));
      body.appendChild(trackTable(tracks, { currentId: last?.current?.track?.id, playlistId: id }));
    }
  } catch (e) {
    body.innerHTML = `<p class="muted">could not load this page</p>`;
  }
}

function playAllButton(tracks) {
  const b = el("button");
  b.type = "button";
  b.append(icon("play"), document.createTextNode("Play"));
  b.disabled = !tracks.length;
  b.onclick = () => api("/api/player/play", { ids: tracks.map((t) => t.id) });
  return b;
}
function queueAllButton(tracks) {
  const b = el("button", "ghost");
  b.type = "button";
  b.append(icon("plus"), document.createTextNode("Queue all"));
  b.disabled = !tracks.length;
  b.onclick = () => api("/api/queue", { ids: tracks.map((t) => t.id), where: "end" });
  return b;
}
function escapeHtml(s) {
  return String(s).replace(/[&<>"']/g, (c) => ({
    "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;",
  })[c]);
}

// ---------------- modal ----------------
function openModal(title, node) {
  $("modal-title").textContent = title;
  const body = $("modal-body");
  body.innerHTML = "";
  body.appendChild(node);
  $("modal").hidden = false;
  const f = body.querySelector("input, button");
  if (f) f.focus();
}
function closeModal() { $("modal").hidden = true; }
$("modal-close").onclick = closeModal;
document.querySelector("#modal .modal-backdrop").onclick = closeModal;

function nameDialog(title, initial, cta, onSubmit) {
  const form = el("form", "modal-form");
  const input = el("input");
  input.type = "text";
  input.maxLength = 200;
  input.value = initial || "";
  input.placeholder = "Playlist name";
  input.setAttribute("aria-label", "Playlist name");
  const row = el("div", "row");
  const ok = el("button", null, cta);
  ok.type = "submit";
  const cancel = el("button", "ghost", "Cancel");
  cancel.type = "button";
  cancel.onclick = closeModal;
  row.append(ok, cancel);
  form.append(input, row);
  form.onsubmit = async (ev) => {
    ev.preventDefault();
    const name = input.value.trim();
    if (!name) { input.focus(); return; }
    ok.disabled = true;
    try { await onSubmit(name); } finally { ok.disabled = false; }
  };
  openModal(title, form);
  input.select();
}

// ---------------- playlists: create / rename / delete / add-to ----------------
function newPlaylistDialog(seedIds) {
  nameDialog("New playlist", "", "Create", async (name) => {
    const v = await api("/api/playlists", { name, ids: seedIds || [] });
    delete libState.cache.playlists;
    closeModal();
    toast(seedIds?.length ? `Added to “${name}”` : `Created “${name}”`);
    go(`#/library/playlist/${v.id}`);
  });
}

function renamePlaylistDialog(id, current) {
  nameDialog("Rename playlist", current, "Save", async (name) => {
    await api(`/api/playlists/${id}/rename`, { name });
    delete libState.cache.playlists;
    closeModal();
    renderDetail("playlist", id);
  });
}

function deletePlaylistDialog(id, name) {
  const box = el("div", "modal-form");
  box.appendChild(el("p", null, `Delete “${name}” in Jellyfin? This cannot be undone.`));
  const row = el("div", "row");
  const ok = el("button", "danger", "Delete");
  ok.onclick = async () => {
    ok.disabled = true;
    try {
      await api(`/api/playlists/${id}`, {}, "DELETE");
      delete libState.cache.playlists;
      closeModal();
      toast("Playlist deleted");
      go("#/library/playlists");
    } finally { ok.disabled = false; }
  };
  const cancel = el("button", "ghost", "Cancel");
  cancel.onclick = closeModal;
  row.append(ok, cancel);
  box.appendChild(row);
  openModal("Delete playlist", box);
}

// Pick a playlist for one or more track ids; offers inline creation.
async function addToPlaylistPicker(ids) {
  const box = el("div", "pl-picker");
  box.appendChild(el("p", "muted", "Loading playlists…"));
  openModal("Add to playlist", box);
  let items = [];
  try { items = (await getJSON("/api/library/playlists?page=1&limit=10000")).items || []; }
  catch { /* show create-only below */ }
  if ($("modal").hidden) return; // user closed it while loading
  box.innerHTML = "";
  const list = el("div", "pl-picker-list");
  for (const p of items) {
    const b = el("button", "pl-pick");
    b.appendChild(el("b", null, p.name));
    b.appendChild(el("i", null, p.count ? `${p.count} tracks` : "empty"));
    b.onclick = async () => {
      b.disabled = true;
      try {
        await api(`/api/playlists/${p.id}/tracks`, { ids });
        delete libState.cache.playlists;
        closeModal();
        toast(`Added to “${p.name}”`);
        if (location.hash === `#/library/playlist/${p.id}`) renderDetail("playlist", p.id);
      } catch { b.disabled = false; }
    };
    list.appendChild(b);
  }
  if (!items.length) list.appendChild(el("p", "muted", "No playlists yet."));
  const create = el("button", "ghost");
  create.append(icon("plus"), document.createTextNode("New playlist…"));
  create.onclick = () => newPlaylistDialog(ids);
  box.append(list, create);
}

// ---------------- recently played ----------------
function agoLabel(at) {
  const d = Math.max(0, Date.now() / 1000 - at);
  if (d < 90) return "just now";
  if (d < 3600) return `${Math.round(d / 60)} min ago`;
  if (d < 86400) return `${Math.round(d / 3600)} hr ago`;
  return `${Math.round(d / 86400)} d ago`;
}

async function renderRecent() {
  const body = $("lib-body");
  setLibChrome({ title: "Recently played", tab: "recent", back: false });
  let data;
  try { data = await getJSON("/api/history"); }
  catch { body.innerHTML = `<p class="muted">could not load history</p>`; return; }
  if (!location.hash.startsWith("#/library/recent")) return; // navigated away
  const items = data.items || [];
  body.innerHTML = "";
  if (!items.length) {
    body.appendChild(el("p", "muted", "Nothing played yet — history appears here as tracks start."));
    return;
  }
  const wrap = el("div", "lib-list");
  for (const h of items) {
    const t = h.track;
    const row = el("div", "lrow");
    row.appendChild(coverBox(t.cover, "", false));
    const tx = el("div", "t");
    tx.appendChild(el("b", null, t.title));
    const sub = el("i");
    sub.innerHTML = artistLinksHtml(t) + (t.album ? ` · ${escapeHtml(t.album)}` : "");
    tx.appendChild(sub);
    row.appendChild(tx);
    row.appendChild(el("span", "when muted", agoLabel(h.at)));
    const acts = el("span", "acts");
    const play = iconBtn("mini", "play", "Play now");
    play.onclick = (ev) => { ev.stopPropagation(); api("/api/player/play", { ids: [t.id] }).catch(() => {}); };
    const q = iconBtn("mini ghost", "plus", "Add to queue");
    q.onclick = (ev) => { ev.stopPropagation(); api("/api/queue", { ids: [t.id], where: "end" }).catch(() => {}); };
    const pl = iconBtn("mini ghost", "playlist", "Add to playlist");
    pl.onclick = (ev) => { ev.stopPropagation(); addToPlaylistPicker([t.id]); };
    acts.append(play, q, pl);
    row.appendChild(acts);
    row.onclick = () => api("/api/player/play", { ids: [t.id] }).catch(() => {});
    wrap.appendChild(row);
  }
  body.appendChild(wrap);
}

// ---------------- keyboard shortcut overlay ----------------
const SHORTCUTS = [
  ["Space", "Play / pause"],
  ["← / →", "Seek −10 s / +10 s"],
  ["N / P", "Next / previous track"],
  ["/", "Focus search"],
  ["?", "This help"],
  ["Esc", "Close dialogs / player sheet"],
];
function showKeys() {
  const box = el("div", "keys");
  for (const [k, desc] of SHORTCUTS) {
    const row = el("div", "keys-row");
    row.appendChild(el("kbd", null, k));
    row.appendChild(el("span", null, desc));
    box.appendChild(row);
  }
  openModal("Keyboard shortcuts", box);
}
$("btn-keys").onclick = showKeys;

// ---------------- controls ----------------
$("btn-play").onclick = () => api("/api/player/toggle").catch(() => {});
for (const id of ["seek", "sh-seek"]) {
  $(id).addEventListener("input", () => (seeking = true));
  $(id).addEventListener("change", (ev) => {
    seeking = false;
    api("/api/player/seek", { position_secs: Number(ev.target.value) }).catch(() => {});
  });
}
$("volume").addEventListener("change", (ev) =>
  api("/api/player/volume", { volume: Number(ev.target.value) }).catch(() => {}));
$("btn-shuffle").onclick = () =>
  api("/api/player/mode", { shuffle: !(last && last.shuffle) }).catch(() => {});
$("btn-repeat").onclick = () => {
  const next = { off: "all", all: "one", one: "off" }[(last && last.repeat) || "off"];
  api("/api/player/mode", { repeat: next }).catch(() => {});
};
$("clear-queue").onclick = () => api("/api/queue/clear").catch(() => {});

// Status / transport / session buttons (plain fetch wiring — htmx was removed:
// its default innerHTML swap used to replace button labels with API JSON).
$("bot-connect").onclick = () => api("/api/bot/connect").catch(() => {});
$("bot-disconnect").onclick = () => api("/api/bot/disconnect").catch(() => {});
$("bot-auto").onclick = () => api("/api/bot/auto").catch(() => {});
$("btn-prev").onclick = () => api("/api/player/prev").catch(() => {});
$("btn-next").onclick = () => api("/api/player/next").catch(() => {});
$("btn-stop").onclick = () => api("/api/player/stop").catch(() => {});
$("btn-logout").onclick = () =>
  fetch("/logout", { method: "POST" }).finally(() => { location.href = "/login"; });

// Audio settings: whisper toggle + codec quality. Turning whisper off also
// pulls a >128 kbps setting back to the safe normal-voice cap in one request.
$("set-whisper").onchange = (ev) => {
  const on = ev.target.checked;
  const body = { whisper: on };
  if (!on && Number($("set-quality").value) > 128) body.bitrate_kbps = 128;
  api("/api/player/audio", body).catch(() => {});
};
$("set-quality").onchange = (ev) =>
  api("/api/player/audio", { bitrate_kbps: Number(ev.target.value) }).catch(() => {});

document.querySelectorAll("#tabs .tab").forEach((b) => {
  b.onclick = () => {
    const v = b.dataset.view;
    go(v === "library" ? (location.hash.startsWith("#/library") ? location.hash : "#/library/artists") : "#/" + v);
  };
});
document.querySelectorAll("#lib-tabs .seg-b").forEach((b) => {
  b.onclick = () => go(`#/library/${b.dataset.kind}`);
});
$("lib-back").onclick = () => history.back();
$("pl-new").onclick = () => newPlaylistDialog();

// Search-as-you-type: debounced live results. replaceState keeps the URL
// shareable without flooding history; Enter submits a real history entry.
let searchTimer = null;
$("search-input").addEventListener("input", () => {
  clearTimeout(searchTimer);
  searchTimer = setTimeout(() => {
    const term = $("search-input").value.trim();
    if (!term) {
      if (location.hash.startsWith("#/library/search")) go("#/library/artists");
      return;
    }
    const h = "#/library/search/" + encodeURIComponent(term);
    if (location.hash !== h) history.replaceState(null, "", h);
    showTab("library");
    renderSearch(term, false);
  }, 300);
});
$("search-form").onsubmit = (ev) => {
  ev.preventDefault();
  clearTimeout(searchTimer);
  const q = $("search-input").value.trim();
  if (!q) { go("#/library/artists"); return; }
  const h = "#/library/search/" + encodeURIComponent(q);
  if (location.hash === h) renderSearch(q, true);
  else go(h);
};

// Now-playing artist/album links: don't also open the player sheet.
$("np-sub").addEventListener("click", (ev) => {
  if (ev.target.closest("a")) { ev.stopPropagation(); sheet(false); }
});
$("sh-sub").addEventListener("click", (ev) => {
  if (ev.target.closest("a")) sheet(false);
});

// mobile player sheet
function sheet(open) {
  $("player-sheet").hidden = !open;
  document.body.style.overflow = open ? "hidden" : "";
}
$("np-open").onclick = () => sheet(true);
$("np-open").onkeydown = (e) => {
  // Enter/Space on a child link belongs to the link, not the sheet opener.
  if (e.target !== $("np-open")) return;
  if (e.key === "Enter" || e.key === " ") sheet(true);
};
$("sheet-close").onclick = () => sheet(false);
$("sh-play").onclick = () => api("/api/player/toggle").catch(() => {});
$("sh-prev").onclick = () => api("/api/player/prev").catch(() => {});
$("sh-next").onclick = () => api("/api/player/next").catch(() => {});
$("sh-stop").onclick = () => api("/api/player/stop").catch(() => {});
$("sh-volume").addEventListener("change", (ev) =>
  api("/api/player/volume", { volume: Number(ev.target.value) }).catch(() => {}));
document.querySelector("#player-sheet .sheet-backdrop").onclick = () => sheet(false);

// keyboard shortcuts (ignore while typing or activating a focused control)
document.addEventListener("keydown", (ev) => {
  if (ev.key === "Escape") {
    if (!$("modal").hidden) { closeModal(); return; }
    if (!$("player-sheet").hidden) { sheet(false); return; }
    return;
  }
  const ae = document.activeElement || {};
  const tag = ae.tagName;
  if (tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT") return;
  // Space/Enter belong to a focused button/link (native activation); letting
  // the global handler also run would double-fire (e.g. the player sheet bar).
  const activatable = tag === "BUTTON" || tag === "A" ||
    (ae.getAttribute && ae.getAttribute("role") === "button");
  if (activatable && (ev.code === "Space" || ev.key === "Enter")) return;
  if (ev.metaKey || ev.ctrlKey || ev.altKey) return;
  if (ev.key === "?") { ev.preventDefault(); showKeys(); return; }
  if (ev.key === "/") {
    ev.preventDefault();
    if (!location.hash.startsWith("#/library")) go("#/library/artists");
    $("search-input").focus();
    return;
  }
  if (!$("modal").hidden) return; // modal open: only Esc/? above apply
  if (ev.code === "Space") { ev.preventDefault(); api("/api/player/toggle").catch(() => {}); }
  else if (ev.key === "ArrowRight") api("/api/player/seek", { position_secs: (last?.position || 0) + 10 }).catch(() => {});
  else if (ev.key === "ArrowLeft") api("/api/player/seek", { position_secs: Math.max(0, (last?.position || 0) - 10) }).catch(() => {});
  else if (ev.key === "n" || ev.key === "N") api("/api/player/next").catch(() => {});
  else if (ev.key === "p" || ev.key === "P") api("/api/player/prev").catch(() => {});
});

// ---------------- status + boot ----------------
async function bootStatus() {
  try {
    const v = await getJSON("/api/status");
    $("st-version").textContent = v.version;
    $("st-override").textContent = v.override;
    if (v.web_url) {
      $("st-url").textContent = v.web_url;
      $("st-url").href = v.web_url;
    }
    if (v.audio) {
      $("st-codec").textContent = v.audio.codec || "?";
      $("st-bitrate").textContent = v.audio.bitrate_kbps || "?";
    }
    render(v);
  } catch { /* login redirect handled by getJSON */ }
}
setInterval(async () => {
  try {
    const v = await getJSON("/api/status");
    $("st-frames").textContent = String(v.audio?.frames_sent ?? 0);
    $("st-underruns").textContent = String(v.audio?.underrun_frames ?? 0);
  } catch { /* ignore */ }
}, 3000);

function connectSSE() {
  const es = new EventSource("/events");
  // The full doc carries the queue; ticks are small scalars (position /
  // connection / presence / override) merged into the cached full doc —
  // the queue only rides along when queue_version moves (#25).
  let lastFull = null;
  es.addEventListener("state", (ev) => {
    const d = JSON.parse(ev.data);
    if (d.queue !== undefined) {
      lastFull = d;
      render(d);
    } else if (lastFull) {
      render({ ...lastFull, ...d });
    }
  });
  es.onerror = () => { /* EventSource auto-reconnects */ };
}

route();
bootStatus();
connectSSE();