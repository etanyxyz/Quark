# Quark

Stream your Jellyfin music library into TeamSpeak 6 — one small binary with a
full web UI, TS chat control, and presence-aware automation. Gapless playback,
hi-quality audio beyond TS6's normal voice cap, playlists that sync both ways
with Jellyfin, and crash-safe resume.

*Quark was previously named "TS6 Music Bot".*

## Features

- **Jellyfin → TeamSpeak audio**: originals fetched and decoded locally
  (symphonia → rubato → Opus), gapless chaining, prefetch, seek, shuffle/repeat,
  perceptual volume.
- **Hi-quality whisper mode**: up to **510 kbps stereo Opus** on stock TS6
  servers (see [Audio quality](#audio-quality)), switchable live in the web UI.
- **Web UI**: artwork-driven library with single-scroll browse, tile/list
  views, A-Z jump bar, search-as-you-type, album/artist pages, drag-and-drop
  queue, recently played, mobile player sheet, installable PWA.
- **Playlists with two-way Jellyfin sync**: create, rename, delete, add and
  remove tracks in the web UI — changes appear in every Jellyfin client, and
  Jellyfin-side edits appear in the UI.
- **Presence-aware connection**: joins when someone is listening in the bot's
  channel, leaves after an idle grace period, reconnects with backoff, and
  resumes playback where it left off. `PRESENCE_MODE=connected` keeps the link
  up and only pauses/resumes.
- **TS chat commands** and **poke-to-login** SSO (see below).
- **Now-playing in TS**: the bot's client description shows the current track
  and the web address; cover art is uploaded as the bot avatar.
- **Crash-safe persistence**: queue, position, volume and modes survive
  restarts and `kill -9`; startup restores paused and resumes on the next
  connect.

## Quick start (Docker Compose)

```bash
git clone https://github.com/etanyxyz/Quark.git && cd Quark
cp .env.example .env      # edit: Jellyfin URL/user/password, TS host/channel,
                          # WEB_PASSWORD, and TS_QUERY_URL/TS_QUERY_API_KEY if you have them
mkdir -p data
docker compose -f deploy/docker-compose.yml up -d --build
```

Open **http://\<host\>:8080** and sign in with `WEB_PASSWORD` — or send
`!weblogin` to the bot in TeamSpeak (or just **poke it**) and use the one-time
link it replies with.

Notes:

- Keep `WEB_BIND=0.0.0.0:8080` in `.env` (the compose file maps port 8080).
- State (queue, identity, history) persists in `./data` on the host.
- If Jellyfin or TeamSpeak runs on the same machine as Docker, use
  `host.docker.internal` instead of `127.0.0.1` in `JELLYFIN_URL` / `TS_HOST`.
- Logs: `docker compose -f deploy/docker-compose.yml logs -f`.

## Build from source

```bash
cargo build --release --example webbot
./target/release/examples/webbot
```

Requires a recent Rust toolchain, `cmake`, `pkg-config` and OpenSSL headers
(the Opus codec is built from source; `tsclientlib` is fetched from git).
A systemd unit is provided in `deploy/quark.service` (expects the binary and
`.env` in `/opt/quark`).

The web UI is served on `WEB_BIND`: `/` (UI), `/api/*` (REST), `/events` (SSE).

## Configuration

Copy `.env.example` to `.env` and fill it in (never commit `.env`):

| Variable | Meaning |
|---|---|
| `JELLYFIN_URL`, `JELLYFIN_USERNAME`, `JELLYFIN_PASSWORD` | Jellyfin server + user (needs playlist edit rights for the two-way playlist sync) |
| `TS_HOST`, `TS_PORT` | TeamSpeak voice endpoint |
| `TS_CHANNEL` | home channel (name or id) |
| `TS_NICKNAME` | bot nickname (default `Quark`, ≥ 3 chars) |
| `TS_SERVER_PASSWORD`, `TS_CHANNEL_PASSWORD` | optional |
| `TS_QUERY_URL`, `TS_QUERY_API_KEY` | WebQuery endpoint + key (presence, `!summon`, now-playing description) |
| `PRESENCE_MODE` | `query` (default, connect/disconnect by occupancy) or `connected` (always connected) |
| `IDLE_GRACE_SECS` | grace before disconnecting (default 60) |
| `RESUME_ON_RETURN` | resume playback after a reconnect |
| `DEFAULT_VOLUME` | initial volume 0–100 |
| `MAX_TRACK_MB` | size cap for direct-play downloads (default 200); larger files fall back to Jellyfin transcoding |
| `MAX_STATIC_MB` | fetch originals below this size, transcode above (default 2048 = effectively off) |
| `AUDIO_BITRATE_KBPS` | Opus target, 6–510 (default **128**). With whisper off, values above 128 are clamped — TS6 drops normal-voice packets over 500 bytes. Live-changeable in the web UI |
| `AUDIO_CODEC` | `music` (default, stereo Opus Music) or `voice` (mono Opus Voice) |
| `AUDIO_WHISPER` | `1` sends channel-whisper packets, unlocking up to 510 kbps on stock TS6 servers. Also toggleable in the web UI; the persisted UI setting wins over this value |
| `WEB_BIND`, `WEB_PASSWORD` | web UI bind address and password |
| `WEB_PUBLIC_URL` | address shown in SSO links / TS description (e.g. behind a reverse proxy); derived from `WEB_BIND` by default |
| `STATE_PATH` | persistence file (default `data/state.json`) |
| `TS_AVATAR` | `0` disables avatar cover art |
| `RUST_LOG` | log filter (e.g. `info,quark=debug`) |

## Web UI

A single page, artwork-driven and mobile-first:

- **Now playing bar** (always visible): cover, title/artist/album, seek,
  transport, volume, shuffle/repeat. Tap it for a full-screen player sheet on
  mobile. Artist and album are links into the library.
- **Queue**: cover thumbnails, drag-and-drop plus touch buttons, play-now /
  add-to-playlist / remove, current track highlighted, track count and total
  time, clear. On desktop the queue lives in a persistent right rail.
- **Library**: single scrollable browse (no pagination), **tile/list view
  toggle** (remembered per browser), **A-Z quick-nav rail** for artists.
  Album pages show a cover-derived hero, year, song count, total duration and
  a numbered track list; artist pages show a hero, popular tracks and their
  albums. **Search-as-you-type** across artists, albums and tracks.
- **Playlists (two-way Jellyfin sync)**: create, rename, delete, add tracks
  (from any track row, queue row or Recently played) and remove tracks.
  Edits made in Jellyfin appear in the UI within the 60 s browse cache.
- **Recently played**: last 50 tracks with relative timestamps, persisted
  across restarts.
- **Keyboard shortcuts**: Space play/pause, ←/→ seek ±10 s, N/P next/prev,
  `/` focus search, `?` shortcut overlay, Esc closes dialogs/sheet.
- **Status**: connection + presence, codec/bitrate, **whisper toggle + quality
  selector** (applied live and persisted), manual connect/disconnect/auto,
  logout.
- Installable as a PWA. All state updates arrive over SSE — the browser never
  polls.

### Signing in from TeamSpeak (SSO)

Send `!weblogin` to the bot — **or just poke it**; a poke is treated as
`!weblogin`. It privately replies with a one-time link
(`…/login?code=XXXX-XXXX`, 5 minutes, single use). Opening it signs you in;
the code can also be typed on the login page. Password login remains as a
fallback. The bot's TS client description shows the web address next to the
now-playing line so people can find the UI.

### TS chat commands

Channel or private messages; replies are rate limited:

```
!play <query|n>   !search <query>   !queue          !next / !skip
!prev             !pause            !resume         !stop
!np               !vol [0-100]      !shuffle [on|off]
!repeat [off|one|all]               !clear          !summon
!weblogin         !help             (poke = !weblogin)
```

`!search` stores numbered results for you; `!play 2` plays the second one.
`!summon` moves the bot to your channel (needs WebQuery access).

### Now-playing in TS

On track change and every (re)connect the bot updates its client description
(`♪ Artist – Title` + web address, via WebQuery) and uploads the current cover
as its avatar. With `PRESENCE_MODE=connected` only the avatar updates; set
`TS_AVATAR=0` to disable avatar uploads.

## Audio quality

TeamSpeak voice is **always Opus** — lossless is not possible in the protocol.
What Quark does to get as close as it can:

- **Direct play**: originals are fetched and decoded locally (no Jellyfin
  transcode) unless the container is unsupported or size limits force it.
- **Stereo**: `AUDIO_CODEC=music` (default) uses TS's "Opus Music" codec
  (stereo 48 kHz).
- **Whisper mode (high quality)**: TS6 silently drops **normal voice packets
  over 500 bytes**, but **whisper packets are allowed up to 9000 bytes**.
  Quark can send its audio as channel whispers (`AUDIO_WHISPER=1` or the web
  UI toggle), unlocking the full Opus range — **verified at 510 kbps stereo
  on a stock server** and audibly better in the official TS6 client. With
  whisper off the bitrate is safety-clamped to 128 kbps. Some servers may
  require whisper permission for the bot's server group.
  Technical deep-dive: [`research/REPORT.md`](research/REPORT.md).

## Resource usage

Measured on a 4-vCPU VM against TS6 6.0.0-beta14 (release build):

| Metric | Value |
|---|---|
| Idle CPU / RSS (disconnected) | **0.13%** of one core / **10 MB** |
| Playing CPU (24-bit/96 kHz FLAC) | **~6%** of one core; typical MP3/AAC sources are several times cheaper |
| Cold start to web ready | **< 0.5 s** |
| Binary size | **~12 MB** |

**Memory**: source files are buffered whole (current + next track only).
A 184 MB hi-res FLAC costs ~370 MB RSS; a typical 8 MB MP3 album ~20–35 MB.
`MAX_TRACK_MB` caps the source size.

## Compatibility

- TeamSpeak 6 (tested on **6.0.0-beta14**).
- Jellyfin (tested on **12.4.0**); playlist sync needs a user with playlist
  edit rights.
- `tsclientlib` pinned to git rev `ee3bc6f`.

## Known limitations

- The bot only sees clients that join **after** it; `!summon` therefore
  resolves your channel via WebQuery (configure `TS_QUERY_URL`/key).
- After `!summon`, presence still watches the configured home channel; with a
  short idle grace the bot may disconnect while its new channel has listeners.
- The TS6 beta WebQuery listener occasionally wedges (empty replies); presence
  treats a failed poll as "no information" and retries.
- Jellyfin-side playlist edits surface in the web UI within the 60 s browse
  cache; UI-side writes are instant.