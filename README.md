# TS6 Music Bot

A single static Rust binary that streams Jellyfin music into TeamSpeak 6:
presence-driven connection, gapless playback, a web GUI, TS chat commands,
crash-safe resume, and now-playing metadata in TS.

## What it does

- **Jellyfin → Opus** audio pipeline (symphonia → rubato → audiopus) with
  absolute-time pacing, ~65× realtime decode headroom and gapless chaining.
- **Presence-aware connection**: polls the TS6 WebQuery `clientlist`, connects
  when an *audible* listener is in the bot's channel, disconnects after an
  idle grace period, reconnects with exponential backoff (cap 60 s, 20 s
  floor while flood-banned). `PRESENCE_MODE=connected` keeps the link up and
  only pauses/resumes.
- **Player actor**: queue with shuffle/repeat, prefetch, seek, volume
  (perceptual gain), automatic advance, position-preserving pause/resume.
- **Web GUI + REST/SSE API** (`src/web/`): signed-cookie login, now-playing
  bar, drag-and-drop queue, library browser, manual connect/disconnect.
  Everything updates over SSE; the browser never polls.
- **TS chat commands** (`src/ts/chat.rs`): `!play <q|n>`, `!search`, `!queue`,
  `!next`/`!prev`/`!pause`/`!resume`/`!stop`/`!np`/`!vol`/`!shuffle`/`!repeat`/
  `!clear`/`!summon`/`!help`, rate-limited replies.
- **Persistence** (`src/persist.rs`): queue/position/volume/modes to
  `data/state.json` (atomic + debounced). `kill -9` safe; startup restores
  paused and resumes on the next connect.

## Now-playing in TS (Phase 9)

Two mechanisms were evaluated on the disposable TS6 6.0.0-beta14 server:

| Method | Result |
|---|---|
| Client description via WebQuery `clientedit?clid=…&client_description=…` | **Works** — used for the baseline text `♪ Artist – Title` |
| Cover art as the bot **avatar** (file transfer to `/avatar` + `clientupdate client_flag_avatar=<md5>`) | **Works** — tsclientlib's `upload_file` + the raw client cover it |
| Channel-description BBCode `[img]` (fallback) | Not needed |

Updates are published on track change and on every (re)connect (a fresh link
loses the description and usually the avatar flag), rate limited to one
update per 6 s. The description requires query access; with
`PRESENCE_MODE=connected` only the avatar updates. Set `TS_AVATAR=0` to
disable the avatar upload.

## Measured performance (Phase 10)

Measured in the disposable VM (4 vCPU), release build, TS6 6.0.0-beta14:

| Metric | Target | Measured |
|---|---|---|
| Idle CPU (query mode, disconnected) | ~0% | **0.13%** of one core (30 s sample) |
| Idle RSS | < 20 MB | **10 MB** |
| Playing CPU (24-bit/96 kHz FLAC source) | < 5% | **5.6–6.1%** of one core (8 % during a reconnect); hi-res FLAC decode dominates — typical MP3/AAC sources decode several times cheaper |
| Playing RSS | < 60 MB (excl. prefetched track) | see "memory model" below |
| Cold start to web ready | < 1 s | **282–418 ms** |
| Release binary | < 15 MB | **12.3 MB** |
| Audio glitches | none | see soak results below |

**Memory model.** `EncodedFile` holds the whole source file in memory. The
player caches the current and the next entry, evicts everything else, and
time-shared duplicate queue entries (repeat loops, re-enqueues) share one
buffer by source-track id. A 184 MB hi-res FLAC therefore costs ~370 MB for
two distinct tracks (measured flat at 396 MB with a 4-entry queue holding 3
duplicates), while a typical 8 MB MP3 album costs ~20–35 MB total. The soak
numbers below are the worst case (hi-res FLAC).

**Soak (10 min — time-boxed variant of the 1 h plan item, agreed with the
user — continuous playback, TS server restart at minute 3, queue ops at
minute 6):**

- RSS flat at ~397 MB (two source buffers); one earlier build exposed a
  prefetch leak (586 MB and growing) and a duplicate-track double buffer
  (400→590 MB on a queue op) — both fixed (retain current+next, dedupe by
  track id).
- Pacer underruns: 111 during the initial cold fetch, +163 across the
  server-restart window, **0 during steady playback** (sampled per minute).
- CPU: 5.6–6.1 % typical, 8.0 % during the reconnect minute.
- Position kept advancing through the restart; playback resumed automatically;
  clean shutdown on SIGTERM (the script's grep raced the 10 s supervisor join
  and printed `clean_shutdown=NO`; the shutdown log line is present).

**Profiling note.** `perf`/flamegraph is unavailable on the VM
(`perf_event_paranoid=4`, no root). Profiling was done with per-thread
`/proc/<pid>/task/*/stat` sampling, which found the pacer burning ~2 % of a
core encoding silence while stopped; the pacer is now parked when idle
(0.13 %). The 20 ms loop itself allocates nothing (preallocated stack frame +
reused encoder buffer); the only per-frame allocation is the `Vec` handed to
the send channel (~50 small allocations/s).

## Audio quality

TeamSpeak voice is **always Opus** — lossless is not possible in the protocol.
What the bot does to get as close as it can:

- **Direct play**: originals are fetched and decoded locally (no Jellyfin
  transcode) unless the container is unsupported or `MAX_STATIC_MB` forces it.
- **Bitrate**: the Opus encoder target is `AUDIO_BITRATE_KBPS` (default 192).
  On the TS6 beta the channel codec quality 10 caps Opus Voice at **192 kbps**:
  verified end-to-end that 128 and 192 reach listeners, while 320 is
  **silently dropped** (packets sent, nothing received). libopus VBR averages
  ~80% of the target. If your server allows more, raise it; if audio goes
  silent, lower it or raise the channel's codec quality.
- **Stereo**: TS has an "Opus Music" codec (stereo, codec 4). `AUDIO_CODEC=music`
  enables it, but the TS6 6.0.0-beta14 server does **not forward** codec-4
  packets to listeners (verified: 0 packets received, even after setting the
  channel to `channel_codec=5, channel_codec_quality=10` via WebQuery), so the
  default remains mono Opus Voice. On a server that forwards it (e.g. a stable
  TS3 server, unverified here) stereo works without further changes.

## Web GUI and chat reference

The GUI is a single page on `WEB_BIND`:
**Queue** (drag rows to reorder, play-now, remove), **Library**
(albums/artists/playlists, search, track play/queue), **Status** (connection,
presence, manual connect/disconnect/auto), and an always-visible now-playing
bar (cover, seek, prev/play-pause/next/stop, volume, shuffle, repeat).
State updates arrive over SSE; the browser never polls.

TS chat (channel or private; replies are rate limited to one per 1.2 s):

```
!play <query|n>   !search <query>   !queue          !next / !skip
!prev             !pause            !resume         !stop
!np               !vol [0-100]      !shuffle [on|off]
!repeat [off|one|all]               !clear          !summon
!help
```

`!search` stores the numbered results for that client; `!play 2` plays the
second one. `!summon` moves the bot to the sender's channel (needs WebQuery
access; without it the bot can only see clients that joined after it).

## Deploy

- `deploy/systemd-ts6-music-bot.service` — runs the binary from
  `/opt/ts6-music-bot` with `.env` loaded.
- `deploy/Dockerfile` — two-stage build; the binary lands at
  `/usr/local/bin/ts6-music-bot`, persisted state lives in `/data`.

## Versions

- TeamSpeak test server: **6.0.0-beta14** (docker image
  `teamspeaksystems/teamspeak6-server:latest` at the time of testing).
- `tsclientlib` pinned to git rev `ee3bc6f` (features `audio`, `unstable`).
- Jellyfin: local server, read-only user.

## Configuration

Copy `.env.example`-style values into `.env` (never commit it):

| Variable | Meaning |
|---|---|
| `JELLYFIN_URL`, `JELLYFIN_USERNAME`, `JELLYFIN_PASSWORD` | Jellyfin server + read-only user |
| `TS_HOST`, `TS_PORT` | TeamSpeak voice endpoint |
| `TS_CHANNEL` | home channel (name or id) |
| `TS_NICKNAME` | bot nickname (≥ 3 chars) |
| `TS_SERVER_PASSWORD`, `TS_CHANNEL_PASSWORD` | optional |
| `TS_QUERY_URL`, `TS_QUERY_API_KEY` | WebQuery endpoint + key (presence, now-playing) |
| `PRESENCE_MODE` | `query` (default) or `connected` |
| `IDLE_GRACE_SECS` | grace before disconnecting (default 60) |
| `RESUME_ON_RETURN` | resume playback after a reconnect |
| `DEFAULT_VOLUME` | initial volume 0–100 |
| `MAX_STATIC_MB` | fetch originals below this size, transcode above (default 2048 = effectively off) |
| `AUDIO_BITRATE_KBPS` | Opus encoder target, 6–510 (default **192** = max the TS6 beta accepts for Opus Voice) |
| `AUDIO_CODEC` | `voice` (default, mono Opus Voice) or `music` (stereo Opus Music — server must forward codec 4; the TS6 beta drops it, verified) |
| `WEB_BIND`, `WEB_PASSWORD` | web GUI bind address and password |
| `STATE_PATH` | persistence file (default `data/state.json`) |
| `TS_AVATAR` | `0` disables avatar cover art |
| `RUST_LOG` | tracing filter (e.g. `info,ts6_music_bot=debug`) |

## Build and run

```bash
cargo build --release --example webbot   # full bot with web GUI
./target/release/examples/webbot
```

The bot binds the web GUI on `WEB_BIND` (e.g. `0.0.0.0:8080`) and serves
`/` (UI), `/api/*` (REST), `/events` (SSE).

## Development gates

Each phase has a live gate against a disposable TS6 server
(`scripts/ts-test-server.sh up`):

| Gate | Scope |
|---|---|
| `scripts/gate5.sh {query\|connected\|backoff}` | presence/supervisor |
| `scripts/gate6.sh` | web API + SSE |
| `scripts/gate7.sh` | chat commands |
| `scripts/gate8.sh` | persistence + crash-safe resume |
| `scripts/gate9.sh` | now-playing description + avatar |

Unit tests: `cargo test --release --lib`.

## Known limitations

- Bookkeeping in tsclientlib only sees clients that join **after** the bot;
  `!summon` therefore resolves the invoker's channel via WebQuery.
- After `!summon` the presence engine still watches the configured home
  channel; with a short idle grace the bot may disconnect while its new
  channel has listeners.
- The TS6 beta WebQuery listener occasionally wedges (empty replies) and
  `clientlist` can briefly report no clients; presence treats a failed poll
  as "no information" and retries, and gate scripts restart the test server.
