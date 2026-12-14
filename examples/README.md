# Examples — probes, benches and gate tooling

These are **not** part of the bot binary: `cargo build --release --bin quark`
builds the production program (`src/main.rs` → `quark::runtime`). Everything
here is test tooling — gate scripts, benchmarks and live probes against the
sandbox's TeamSpeak test server / Jellyfin. They still must stay
warning-clean: `cargo clippy --all-targets -- -D warnings` (CI) compiles them.

## Production assemblies

| Example | What it is |
|---|---|
| `webbot` | Thin wrapper around `quark::runtime::run_binary()` — the real bot. Kept so the gate scripts and `cargo run --example webbot` keep working. Its `WEB-*` stdout markers are what the gates grep for. |
| `livebot` | Full gate assembly (its own wiring, `GATE-*` markers) driven entirely by `.env`. Used by `gate5.sh` for the presence/query scenarios; emits more marker lines than the production runtime. |

## Headless TS clients (gate peers)

| Example | Used by | Purpose |
|---|---|---|
| `human` | gate5 | Dummy listener: joins the channel, idles `--seconds`, leaves — drives presence join/leave transitions. |
| `chatter` | gate7+ | Scripted chat client (repeatable `--say` steps, `--wait-bot` nickname gate). |
| `probe` | gate scripts | Joins the test channel, records N seconds of voice, decodes it, verifies non-silence + tone frequency (Goertzel). |
| `chat` | — | Two-client text-message gate: send → receive as a bookkeeping `Event::Message`; exits 0 on PASS. |
| `tone` | manual | Headless Opus sine sender with absolute-time pacing (the bot sender's tick model). |
| `dbidprobe` | manual | Dumps what ts-bookkeeping holds about `own_client` / the clients map after joining. |

## Playback / audio validation

| Example | Purpose |
|---|---|
| `play` | End-to-end demo: fetch a real Jellyfin track, decode through the bot's pipeline, stream into the test TS server. |
| `player` | Phase 4 end-to-end: play a real Jellyfin album at the test server with a scripted command sequence. |
| `pitchtest` | End-to-end pitch/rate check: synth WAV → symphonia decode → resample → 20 ms Opus pacer → wire. |
| `bitratesweep` | `scripts/bitrate-sweep.sh`: sends at exact target bitrates for codec-limit investigation (`--cbr` = fixed frame sizes). |

## Benchmarks

| Example | Purpose |
|---|---|
| `audiobench` | Decode throughput + Opus per-frame encode cost, on the fixtures in `tests/fixtures/`. |
| `pipebench` | Fetch time + full-decode throughput on a real Jellyfin track (must exceed 1.0× realtime for the pacer to stay fed). |

## Jellyfin probes

| Example | Purpose |
|---|---|
| `jfprobe` | Scratch probe of the Jellyfin API surface: playlist endpoints, transcode round-trip, decodability. |

## Shared toolkit

`tscommon/` — arg parsing, identity loading and connect helpers for the
headless clients. Each example `mod tscommon;`s it, so it compiles once per
example binary with a different used subset; the module-wide
`allow(dead_code)` is deliberate (items unused by one example are used by
another).

Fixtures for `audiobench` and the `source.rs` codec-matrix tests live in
`tests/fixtures/` — regenerate with `scripts/make-fixtures.sh` (needs ffmpeg;
sandbox-only tool).
