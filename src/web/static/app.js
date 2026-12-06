// TS6 Music Bot UI. State arrives over SSE; actions go through fetch.
// Library routing is hash-based so back/forward and refresh behave.
"use strict";

const $ = (id) => document.getElementById(id);
const el = (tag, cls, text) => {
  const n = document.createElement(tag);
  if (cls) n.className = cls;
  if (text != null) n.textContent = text;
  return n;
};

let last = null;        // last SSE state
let dragging = false;   // queue drag in progress
let seeking = false;    // user dragging the seek thumb

// ---------------- api ----------------
async function api(path, body) {
  const r = await fetch(path, {
    method: "POST",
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
    $("btn-play").textContent = s.state === "playing" ? "❚❚" : "▶";
    $("btn-play").setAttribute("aria-label", s.state === "playing" ? "Pause" : "Play");
  }
  if (s.error && (!last || last.error !== s.error)) toast("⚠ " + s.error);

  // now playing
  const cur = s.current && s.current.track;
  const curId = s.current && s.current.id;
  if (!last || !last.current || last.current.id !== curId) {
    $("np-title").textContent = cur ? cur.title : "Nothing playing";
    $("np-sub").textContent = cur ? [cur.artists.join(", "), cur.album].filter(Boolean).join(" · ") : "";
    $("sh-title").textContent = $("np-title").textContent;
    $("sh-sub").textContent = $("np-sub").textContent;
    const src = cur && cur.cover ? "/api/cover/" + cur.cover : null;
    for (const [img, ph] of [["np-cover", "np-ph"], ["sh-cover", "sh-ph"]]) {
      const im = $(img), box = $(ph);
      if (src) { im.src = src; im.hidden = false; box.style.display = "none"; }
      else { im.hidden = true; box.style.display = ""; }
    }
    $("np-dur").textContent = cur ? fmt(cur.duration) : "0:00";
    $("sh-dur").textContent = $("np-dur").textContent;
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
    $("sh-play").textContent = s.state === "playing" ? "❚❚" : "▶";
  }
  if (!last || last.shuffle !== s.shuffle) {
    $("btn-shuffle").classList.toggle("act", s.shuffle);
    $("btn-shuffle").setAttribute("aria-pressed", String(!!s.shuffle));
  }
  if (!last || last.repeat !== s.repeat) {
    const b = $("btn-repeat");
    b.classList.toggle("act", s.repeat !== "off");
    b.textContent = s.repeat === "one" ? "↻1" : "↻";
    b.setAttribute("aria-pressed", String(s.repeat !== "off"));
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
  const total = s.queue.reduce((a, e) => a + e.track.duration, 0);
  $("q-summary").textContent = s.queue.length
    ? `${s.queue.length} track${s.queue.length > 1 ? "s" : ""} · ${fmtLong(total)}`
    : "";
  s.queue.forEach((e, i) => {
    const t = e.track;
    const li = el("li", "qrow" + (s.current && s.current.id === e.id ? " cur" : ""));
    li.draggable = true;
    li.dataset.i = i;
    const handle = el("span", "drag", "⠿");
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
    const play = el("button", "mini", "▶");
    play.title = "Play now";
    play.onclick = () => api("/api/player/play", { ids: [t.id], start: i });
    const up = el("button", "mini ghost", "↑");
    up.title = "Move up";
    up.onclick = () => i > 0 && api("/api/queue/move", { from: i, to: i - 1 });
    const down = el("button", "mini ghost", "↓");
    down.title = "Move down";
    down.onclick = () => i < s.queue.length - 1 && api("/api/queue/move", { from: i, to: i + 1 });
    const rm = el("button", "mini ghost", "✕");
    rm.title = "Remove";
    rm.onclick = () => fetch("/api/queue/" + i, { method: "DELETE" })
      .then(async (r) => { if (!r.ok) toast((await r.json().catch(() => ({}))).error || "remove failed"); });
    acts.append(play, up, down, rm);
    li.appendChild(acts);
    li.ondragstart = (ev) => { dragging = true; ev.dataTransfer.setData("text/plain", String(i)); };
    li.ondragend = () => { dragging = false; };
    li.ondragover = (ev) => ev.preventDefault();
    li.ondrop = (ev) => {
      ev.preventDefault();
      const from = Number(ev.dataTransfer.getData("text/plain"));
      dragging = false;
      if (from !== i) api("/api/queue/move", { from, to: i });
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
  const h = (location.hash || "#/library/artists/1").replace(/^#\/?/, "");
  const parts = h.split("/").filter(Boolean);
  const tab = parts[0] && TABS.includes(parts[0]) ? parts[0] : "library";
  showTab(tab);
  if (tab === "library") {
    const kind = parts[1] || "artists";
    const a = parts[2];
    if (kind === "search") renderSearch(parts.slice(2).join("/"));
    else if (["artist", "album", "playlist"].includes(kind) && a) renderDetail(kind, a);
    else {
      libState.kind = ["artists", "albums", "playlists"].includes(kind) ? kind : "artists";
      libState.page = Number(a) > 0 ? Number(a) : 1;
      libState.mode = "grid";
      renderGrid();
    }
  }
}
window.addEventListener("hashchange", route);

const libState = { kind: "artists", page: 1, mode: "grid" };

function go(hash) { location.hash = hash; }

// ---------------- library: grids ----------------
function setLibChrome({ title, tab, back, pager }) {
  $("lib-title").textContent = title;
  $("lib-back").hidden = !back;
  $("lib-tabs").style.display = tab ? "" : "none";
  $("lib-pager").style.display = pager ? "" : "none";
  if (tab) {
    document.querySelectorAll("#lib-tabs .seg-b").forEach((b) =>
      b.classList.toggle("active", b.dataset.kind === tab));
  }
}

async function renderGrid() {
  const body = $("lib-body");
  const kind = libState.kind;
  setLibChrome({
    title: kind === "artists" ? "Artists" : kind === "albums" ? "Albums" : "Playlists",
    tab: kind, back: false, pager: true,
  });
  $("pg-num").textContent = libState.page;
  body.innerHTML = "";
  for (let i = 0; i < 12; i++) body.appendChild(el("div", "skel skel-row"));
  let data;
  try {
    data = await getJSON(`/api/library/${kind}?page=${libState.page}`);
  } catch { body.innerHTML = `<p class="muted">could not load the library</p>`; return; }
  body.innerHTML = "";
  const items = data.items || [];
  if (!items.length) { body.appendChild(el("p", "muted", "nothing here")); return; }
  const grid = el("div", "grid");
  for (const it of items) {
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
      card.appendChild(el("div", "art").appendChild(el("div", "ph", "☰")).parentNode);
      card.appendChild(el("b", null, it.name));
      card.appendChild(el("i", null, it.count ? `${it.count} tracks` : "Playlist"));
      card.onclick = () => go(`#/library/playlist/${it.id}`);
    }
    grid.appendChild(card);
  }
  body.appendChild(grid);
}

// ---------------- library: search ----------------
async function renderSearch(term) {
  const body = $("lib-body");
  term = decodeURIComponent(term || "").trim();
  setLibChrome({ title: term ? `Results for “${term}”` : "Search", tab: null, back: true, pager: false });
  $("search-input").value = term;
  if (!term) { body.innerHTML = `<p class="muted">Type to search artists, albums and tracks.</p>`; return; }
  body.innerHTML = "";
  for (let i = 0; i < 8; i++) body.appendChild(el("div", "skel skel-row"));
  let data;
  try { data = await getJSON("/api/library/search-all?q=" + encodeURIComponent(term)); }
  catch { body.innerHTML = `<p class="muted">search failed</p>`; return; }
  body.innerHTML = "";

  const section = (title, node) => {
    if (!node) return;
    const h = el("h2", "lib-title", title);
    h.style.fontSize = "17px";
    h.style.marginTop = "18px";
    body.append(h, node);
  };
  const empty = !(data.artists?.length || data.albums?.length || data.tracks?.length);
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
  hr.append(el("th", "num", "#"), el("th", null, "Title"), el("th", "d", "⏱"), el("th", null, ""));
  thead.appendChild(hr);
  const tbody = el("tbody");
  const curId = opts?.currentId;
  const onPlayAll = opts?.onPlayAll;
  tracks.forEach((t, i) => {
    const tr = el("tr", curId === t.id ? "cur" : "");
    tr.appendChild(el("td", "num", String(i + 1)));
    const tc = el("td");
    const cell = el("div", "tcell");
    cell.appendChild(coverBox(t.cover, "", false));
    const tx = el("div", "t");
    tx.appendChild(el("b", null, t.title));
    tx.appendChild(el("span", null, t.artists.join(", ")));
    cell.appendChild(tx);
    tc.appendChild(cell);
    tr.appendChild(tc);
    tr.appendChild(el("td", "d", fmt(t.duration)));
    const acts = el("td", "acts");
    const play = el("button", "mini", "▶");
    play.title = "Play";
    play.onclick = () => api("/api/player/play", { ids: tracks.map((x) => x.id), start: i });
    const q = el("button", "mini ghost", "+");
    q.title = "Add to queue";
    q.onclick = () => api("/api/queue", { ids: [t.id], where: "end" });
    acts.append(play, q);
    tr.appendChild(acts);
    tbody.appendChild(tr);
  });
  wrap.append(thead, tbody);
  return wrap;
}

async function renderDetail(kind, id) {
  const body = $("lib-body");
  setLibChrome({ title: "", tab: null, back: true, pager: false });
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
      // playlist
      const [pl, d] = await Promise.all([
        getJSON(`/api/library/playlists?page=1`),
        getJSON(`/api/library/playlists/${id}/tracks`),
      ]);
      const meta = (pl.items || []).find((p) => p.id === id) || { name: "Playlist" };
      const tracks = d.items || [];
      body.innerHTML = "";
      body.appendChild(heroNode({
        eyebrow: "Playlist",
        title: meta.name,
        cover: null, round: false,
        subHtml: `${tracks.length} track${tracks.length === 1 ? "" : "s"} · ${fmtLong(tracks.reduce((x, t) => x + t.duration, 0))}`,
        buttons: [playAllButton(tracks), queueAllButton(tracks)],
      }));
      body.appendChild(trackTable(tracks, { currentId: last?.current?.track?.id }));
    }
  } catch (e) {
    body.innerHTML = `<p class="muted">could not load this page</p>`;
  }
}

function playAllButton(tracks) {
  const b = el("button", null, "▶ Play");
  b.type = "button";
  b.disabled = !tracks.length;
  b.onclick = () => api("/api/player/play", { ids: tracks.map((t) => t.id) });
  return b;
}
function queueAllButton(tracks) {
  const b = el("button", "ghost", "+ Queue all");
  b.type = "button";
  b.disabled = !tracks.length;
  b.onclick = () => api("/api/queue", { ids: tracks.map((t) => t.id), where: "end" });
  return b;
}
function escapeHtml(s) {
  return String(s).replace(/[&<>"']/g, (c) => ({
    "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;",
  })[c]);
}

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

document.querySelectorAll("#tabs .tab").forEach((b) => {
  b.onclick = () => {
    const v = b.dataset.view;
    go(v === "library" ? (location.hash.startsWith("#/library") ? location.hash : "#/library/artists/1") : "#/" + v);
  };
});
document.querySelectorAll("#lib-tabs .seg-b").forEach((b) => {
  b.onclick = () => go(`#/library/${b.dataset.kind}/1`);
});
$("lib-back").onclick = () => history.back();
$("pg-prev").onclick = () => { if (libState.page > 1) go(`#/library/${libState.kind}/${libState.page - 1}`); };
$("pg-next").onclick = () => go(`#/library/${libState.kind}/${libState.page + 1}`);

$("search-form").onsubmit = (ev) => {
  ev.preventDefault();
  const q = $("search-input").value.trim();
  if (q) go("#/library/search/" + encodeURIComponent(q));
  else go("#/library/artists/1");
};

// mobile player sheet
function sheet(open) {
  $("player-sheet").hidden = !open;
  document.body.style.overflow = open ? "hidden" : "";
}
$("np-open").onclick = () => sheet(true);
$("np-open").onkeydown = (e) => { if (e.key === "Enter" || e.key === " ") sheet(true); };
$("sheet-close").onclick = () => sheet(false);
$("sh-play").onclick = () => api("/api/player/toggle").catch(() => {});
$("sh-prev").onclick = () => api("/api/player/prev").catch(() => {});
$("sh-next").onclick = () => api("/api/player/next").catch(() => {});
$("sh-stop").onclick = () => api("/api/player/stop").catch(() => {});
$("sh-volume").addEventListener("change", (ev) =>
  api("/api/player/volume", { volume: Number(ev.target.value) }).catch(() => {}));
document.querySelector("#player-sheet .sheet-backdrop").onclick = () => sheet(false);

// keyboard shortcuts (ignore while typing)
document.addEventListener("keydown", (ev) => {
  const tag = (document.activeElement || {}).tagName;
  if (tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT") return;
  if (ev.metaKey || ev.ctrlKey || ev.altKey) return;
  if (ev.code === "Space") { ev.preventDefault(); api("/api/player/toggle").catch(() => {}); }
  else if (ev.key === "ArrowRight") api("/api/player/seek", { position_secs: (last?.position || 0) + 10 }).catch(() => {});
  else if (ev.key === "ArrowLeft") api("/api/player/seek", { position_secs: Math.max(0, (last?.position || 0) - 10) }).catch(() => {});
  else if (ev.key === "n" || ev.key === "N") api("/api/player/next").catch(() => {});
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
  es.addEventListener("state", (ev) => render(JSON.parse(ev.data)));
  es.onerror = () => { /* EventSource auto-reconnects */ };
}

route();
bootStatus();
connectSSE();