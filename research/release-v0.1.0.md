# Quark v0.1.0 — first release

**Quark** (formerly *TS6 Music Bot*) streams your Jellyfin music library into
TeamSpeak 6 — one static Rust binary with a full web UI, TS chat control, and
presence-aware automation.

## Highlights

### Audio quality beyond TS6's voice cap
- Reverse-engineering the TS6 beta showed normal voice packets over 500 bytes
  are silently dropped, while **channel whispers allow 9000 bytes**. Quark's
  **whisper mode** uses that to stream **up to 510 kbps stereo Opus** on stock
  servers — verified live (300/300 frames decoded, audible improvement
  confirmed in the official client).
- Live **whisper toggle + quality selector** in the web UI (Status → Stream),
  persisted across restarts. With whisper off, bitrate is safety-clamped to
  128 kbps.
- Gapless chaining, prefetch, absolute-time pacing (~65× realtime decode
  headroom), perceptual volume, pitch-verified resampling.

### Web UI
- Artwork-driven library: **single scrollable browse** (no pagination),
  **tile/list view toggle**, **A-Z quick-nav rail** for artists, artist images
  and album covers from Jellyfin.
- **Search-as-you-type** across artists, albums and tracks.
- Album/artist hero pages with cover-derived gradients, track lists,
  Play/Queue-all.
- **Playlist management with two-way Jellyfin sync**: create, rename, delete,
  add tracks (from track rows, queue rows, Recently played), remove tracks.
  Changes land in Jellyfin itself; Jellyfin-side edits appear in the UI.
- **Recently played** (last 50, persisted), **now-playing deep links**
  (tap artist/album to jump to its library page).
- Drag-and-drop queue with touch buttons, mobile full-screen player sheet,
  installable PWA, consistent SVG icon set.
- **Keyboard shortcuts**: Space, ←/→ seek, N/P, `/` search, `?` overlay, Esc.
- Everything updates over SSE; signed-cookie login; one-time SSO links.

### TeamSpeak integration
- Chat commands: `!play !search !queue !next !prev !pause !resume !stop !np
  !vol !shuffle !repeat !clear !summon !weblogin !help`.
- **Poke the bot = `!weblogin`** — it privately replies with a one-time
  login link (5 min, single use).
- Now-playing client description + cover art as the bot avatar.
- Presence-aware connect/disconnect with idle grace, backoff, and
  position-preserving pause/resume; `!summon` follows you between channels.

### Reliability
- Crash-safe persistence (atomic state writes, `kill -9` safe, resume on
  return).
- **Now-playing desync fixed**: the UI now follows the *audible* track while
  the next one is still downloading (regression-tested).
- 83 unit tests + live gate scripts against a disposable TS6 server.
- Measured: 0.13% idle CPU, 10 MB idle RSS, ~6% CPU playing hi-res FLAC,
  <0.5 s cold start, 12 MB binary.

## Requirements
- TeamSpeak 6 server (tested on 6.0.0-beta14; whisper permission may be needed
  for the bot's server group on some servers).
- Jellyfin (tested on 12.4.0); the user needs playlist edit rights for the
  two-way playlist sync.
- Optional: TS WebQuery access for presence/`!summon`/description updates.

## Quick start
```bash
cp .env.example .env   # fill in Jellyfin + TeamSpeak + web password
cargo build --release --example webbot
./target/release/examples/webbot
```
Docker and systemd units are in `deploy/`. Open the web UI, sign in with the
password or `!weblogin` (or poke the bot) in TS.

## Known limitations
- tsclientlib bookkeeping only sees clients that join after the bot; `!summon`
  resolves channels via WebQuery.
- After `!summon`, presence still watches the configured home channel.
- Jellyfin-side playlist edits surface in the UI within the 60 s browse cache.
- Whole source files are buffered in memory (current + next): a 184 MB hi-res
  FLAC costs ~370 MB RSS; typical MP3 albums ~20–35 MB.