# Web UI Bug Hunt — TS6 Music Bot

**Date:** 2026-12-06
**Target:** webbot (release build, whisper-mode branch) — isolated test instance `http://192.168.1.11:8082` (channel BugHunt; the user's live bot on :8081 was left untouched)
**Method:** static code review + live browser dogfooding (desktop 1440×900 + mobile 390×844) + API edge-case probes
**Scope:** web UI (index.html / app.js / style.css), web API (src/web/*), and the player/queue paths the UI drives

## Summary

| Severity | Count |
|---|---|
| Critical | 0 |
| High | 1 |
| Medium | 5 |
| Low | 1 |
| **Total** | **7** |

All seven are confirmed reproducible with evidence below. The single High
(ISSUE-001) is one root cause with seven affected buttons and a severe mobile
side-effect; fixing it (one attribute per button, or dropping htmx) resolves
most of the visible breakage.

---
### ISSUE-001 — htmx swaps raw JSON into every `hx-post` button (High)

**Area:** Status card (Connect now / Disconnect / Auto), footer transport
(Previous / Next / Stop), Queue "Clear", Web access "Log out" — all 8 buttons
with `hx-post` in `index.html`.

**Root cause:** the vendored htmx 2.x is loaded and processes the `hx-post`
attributes, but none of the buttons set `hx-swap="none"`. htmx's default swap
is `innerHTML`, so the JSON API response **replaces the button's label**.
(`hx-input-json` is also not a real htmx attribute — it is silently ignored;
bodies are sent empty, which these endpoints tolerate.)

**Repro (screenshots; video N/A — no ffmpeg on the agent host):**
1. Sign in, open Status. Buttons render normally — `screenshots/issue-001-step-1.png`
2. Click **Disconnect**. The action executes (override becomes disconnected)
   but the button's label becomes the entire `/api/status` JSON document —
   `screenshots/issue-001-result.png` (annotated)
3. The broken label persists across hash navigation; only a full page reload
   restores it.

**Impact:** every one of these buttons visually self-destructs on first use;
the giant JSON label also blows out the card layout. Functionality of the
underlying action still happens (except Log out — see ISSUE-002).

**Fix direction:** add `hx-swap="none"` to all 8 buttons (or drop htmx and wire
them in app.js like the other controls; `hx-input-json` should become
`hx-vals` if kept).
### ISSUE-002 — "Mode override" label never updates after actions (Medium)

**Area:** Status → TeamSpeak card, `#st-override`.

**Root cause:** `app.js` only sets `st-override` in `bootStatus()` (page load).
`render()` (SSE) ignores the `override` field that the server merges into every
SSE payload, and the connect/disconnect/auto actions don't refresh it.

**Repro:**
1. Load Status with override=disconnected (label correct).
2. Click **Auto**. Server override becomes `auto` (verified via `/api/status`),
   but the label still reads **disconnected** until a full page reload.

**Impact:** the label misreports the bot's connection policy — the exact thing
an operator checks when the bot "won't connect".

**Fix direction:** update `st-override` in `render()` from `s.override`.

### ISSUE-003 — Queue "now playing" highlight goes stale on track change (Medium)

**Area:** Queue rail (`renderQueue` in app.js).

**Root cause:** the re-render signature is
`queue.map(e => e.id + ":" + e.track.title).join("|")` — it excludes the
*current* entry. When the track advances (auto or Next/Prev) the queue
composition is unchanged, so `renderQueue` early-returns and the `.cur`
highlight + equalizer stay on the old row.

**Repro:**
1. Queue an album, play track 1 ("Crazy") — highlight correct.
2. Press Next. Now-playing bar shows "Put On Your Old Brown Shoes" but the
   queue row highlight/equalizer remains on "Crazy" —
   `screenshots/issue-003-stale-highlight.png` (annotated).

**Impact:** misleading queue state; the marker only fixes itself when the
queue composition changes (add/remove/reorder).

**Fix direction:** include `s.current?.id` in the signature.
### ISSUE-004 — Space on the focused "Open player" bar performs two actions (Medium)

**Area:** footer `#np-open` + global keyboard handler (app.js).

**Root cause:** `#np-open` has its own `onkeydown` (Enter/Space → open sheet)
without `preventDefault`/`stopPropagation`, and the global shortcut handler
only ignores INPUT/TEXTAREA/SELECT — so Space on the focused bar opens the
player sheet **and** toggles play/pause.

**Repro:**
1. Pause playback. Tab/click-focus the "Open player" bar (it is tabindex=0).
2. Press Space. Result: sheet opens **and** playback resumes
   (`{sheetOpen:true, state:"playing"}` from a paused start) —
   `screenshots/issue-004-space.png`.

**Impact:** keyboard users get an unintended play/pause every time they open
the player sheet; conversely the sheet opens when they only meant to toggle.

**Fix direction:** ignore events from `#np-open` in the global handler (or
`stopPropagation` in its own handler).
### ISSUE-005 — "Previous" jumps to the wrong track after reordering / shuffle toggles (Medium)

**Area:** `PlayQueue` history bookkeeping (src/player/queue.rs).

**Root cause:** `history` stores *order positions*. `remove()` adjusts them,
but `reposition()` and `set_shuffle()`/`rebuild_order_keeping_current()` do
not — after a drag/↑↓ reorder or a shuffle toggle, stored positions point at
different tracks. `back()` then resumes the wrong entry.

**Repro (single tight sequence, position < 3 s so Prev uses history):**
1. Queue [Crazy, Put On Your Old Brown Shoes, It's Raining Again, …]; play
   Crazy, press Next (history=[0], current=Put).
2. Move "It's Raining Again" to the top (↑ twice).
3. Seek to 0, wait 0.3 s, press Prev.
4. Expected: Crazy (the track actually played before). Actual:
   **It's Raining Again** (`{beforeCur:"Put…", afterCur:"It's Raining Again"}`)
   — `screenshots/issue-005-prev-wrong-track.png`.

**Impact:** prev navigation silently plays the wrong song after any queue
edit or shuffle toggle; also reachable via shuffle on/off without reordering.

**Fix direction:** store history as EntryIds (not positions), or adjust
history in reposition/set_shuffle like remove() does.
### ISSUE-006 — "Clear" queue button is double-wired: two POSTs per click (Low)

**Area:** `#clear-queue` (index.html `hx-post` + app.js `onclick`).

**Root cause:** the button has both an htmx `hx-post="/api/queue/clear"` and
an app.js `onclick` calling the same endpoint. Every click issues **two**
state-changing requests (measured: `clearRequests: 2` via Resource Timing).
The htmx copy also swaps JSON into the label (ISSUE-001).

**Repro:** click Clear once with a non-empty queue;
`performance.getEntriesByType('resource')` shows two `/api/queue/clear`
entries — `screenshots/issue-006-clear-double.png`.

**Impact:** duplicate commands (here idempotent, but the same dual-wiring
pattern races on non-idempotent actions); wasted requests; label corruption.

**Fix direction:** single wiring — remove the htmx attributes (app.js already
handles it) or vice-versa.
### ISSUE-007 — Mobile: track-table action buttons off-screen; whole page pans horizontally (Medium)

**Area:** library track tables (`table.tracks`) at narrow viewports.

**Root cause:** the table's intrinsic width (443px at 390px viewport) exceeds
its container (350px) and neither the wrapper nor the table sets
`overflow-x:auto` / responsive column hiding for the acts column. The ▶/＋
cells land at x≈390–463 — outside the viewport — and
`document.scrollWidth` becomes 463, so the **entire page** pans sideways.

**Repro (390×844):** open any album. Per-track Play/Queue buttons are not
visible; scrolling the page right reveals them shifted off-layout —
`screenshots/issue-007-mobile-overflow.png`, `screenshots/mobile-clean.png`.

**Impact:** on phones you cannot play/queue an individual track without
discovering accidental horizontal panning; the whole UI shifts when panned.

**Fix direction:** wrap tables in an `overflow-x:auto` container, or hide /
relocate the acts column under a breakpoint (like `.hide-sm`).

**Note:** the earlier "footer covering the screen" mobile symptom was NOT a
separate CSS bug — it is ISSUE-001's JSON-swapped Stop button wrapping to
566px height inside the fixed footer (verified: clean reload → footer 132px).

---

## Appendix A — tested and NOT bugs (hypotheses eliminated)

| Check | Result |
|---|---|
| Log out button (htmx + 303 redirect) | Works: htmx 2.x does a full-page navigation on cross-path redirects; session cleared, lands on /login |
| Space with the Play button focused | Single toggle — the global handler's `preventDefault()` cancels the button's default Space activation |
| Search XSS (`<script>…`, quotes, slashes) | Rendered as text via textContent; no script nodes; encoded slashes route correctly |
| No-results search / page 999 | Graceful "no results" / "nothing here" |
| Deep-link refresh (`#/library/album/<id>`) | Detail page restores with hero + tracks |
| Mobile queue view, player sheet, Status card | Layouts correct at 390×844; no horizontal overflow on those views; sheet controls complete |
| API validation fuzz (18 cases: malformed JSON, negative/oversized/string fields, bad enums, out-of-range indices, wrong types) | All return 400/422/404 as appropriate; no 500s, no panics |
| 30 concurrent toggle commands | Actor survives; state consistent afterwards |
| Seek while stopped | Ignored safely (state stopped, position 0) |
| Error toast via app `api()` | Shows server error message correctly |
| Repeat/shuffle indicators, volume slider | Update correctly (aria-pressed, SSE) |
| htmx Back/forward history restore | Router handles popstate; no extra corruption beyond ISSUE-001's persistent label |

## Appendix B — environment / method notes

- Videos: N/A — ffmpeg is not installed on the agent host; step screenshots
  carry the repro evidence instead.
- The user's live bot (:8081, channel GateQ5) was never touched; all destructive
  tests ran against an isolated second instance (:8082, channel BugHunt,
  separate identity + state file), stopped and cleaned up afterwards.
- Static review covered src/web/*, src/player/queue.rs, app.js, index.html,
  style.css; live pass covered desktop 1440×900 and mobile 390×844.

---

## Fix verification (2026-12-06, post-fix build)

All seven issues fixed and re-verified live on the isolated instance
(82 unit tests pass, incl. 2 new queue-history regression tests):

| Issue | Fix | Verified |
|---|---|---|
| 001 | htmx removed entirely (script tag, attributes, vendored file, asset route); the 7 buttons wired in app.js like all other controls | Labels stay intact after Disconnect/Auto/Next/Stop/Clear clicks |
| 002 | `render()` updates `#st-override` from SSE/status | Label flips to `disconnected`/`auto` immediately on click |
| 003 | queue render signature includes `s.current.id` | Highlight/equalizer follows Next (`curRow` == now-playing) |
| 004 | global key handler yields Space/Enter to focused buttons/links/role=button | Space on player bar opens sheet only; play state unchanged |
| 005 | history stores EntryIds; `back()` skips removed ids | After moving a row to top, Prev returns the true previous track ("Crazy") |
| 006 | single wiring (htmx attrs gone) | exactly 1 `/api/queue/clear` request per click |
| 007 | `table-layout: fixed` + acts column width + duration column `hide-sm` ≤640px | acts fully on-screen at 390px; `document.scrollWidth == 390` (no page pan) — `screenshots/fixed-mobile-album.png` |

Note: an apparent "Next does nothing" during verification turned out to be
**restored `repeat=all` state** from the pre-fix test session (Next correctly
wraps a one-track queue), not a code defect; with clean state Next advances
and stops correctly.
