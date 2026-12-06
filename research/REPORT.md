# TeamSpeak 6 Beta — High-Quality Codec Investigation

**Date:** 2026-12-06
**Targets:** TS6 Server `6.0.0-beta14` (build 2026-11-16, Docker `teamspeaksystems/teamspeak6-server:latest`), TS6 Client `6.0.0-beta5.2` (Linux)
**Question:** Can the TS6 beta be altered to accept higher-quality audio than the bot's current 128 kbps Opus?

> **Addendum (implemented):** Option A is now built into the bot — whisper-mode
> sending with a live web UI toggle + codec-quality selector (Status → Stream),
> `AUDIO_WHISPER` env default, safety clamps (whisper off ⇒ ≤128 kbps), and
> persistence across restarts. Verified by `scripts/gate11.sh` (ALL-PASS:
> 510 kbps whisper audio decoded by a probe client, ~1275 B average frames,
> normal-voice fallback, settings restore) and a real-browser UI test.
> Remaining verification: one listening test with the official TS6 client.

---

## TL;DR

1. **Yes — and the best route needs no modification at all.** TS6 enforces a
   **500-byte cap on normal voice packets**, but **whisper packets are allowed
   up to 9000 bytes** — on *both* server and client. Sending the bot's music as
   **channel-whisper packets** delivers **the full Opus maximum of 510 kbps
   stereo** through a completely stock server. Verified end-to-end: 300/300
   frames at 510 kbps, zero loss, zero decode errors.
2. Binary patching is also possible and was **proven on the server**: a
   12-location patch (11 code immediates + 1 data-table entry) raises the voice
   cap to 1536 bytes and passes 510 kbps normal voice. **But the official
   client enforces the same 500-byte cap on receive**, so a patched server
   alone is useless for real listeners — every client would need patching too.
   That makes the patch route impractical except for closed groups.
3. The limit is **not a codec restriction**: TS6 forwards Opus byte-for-byte
   (no transcoding). The codec itself (libopus 1.6.1) supports up to 510 kbps;
   the cap is a hardcoded packet-size policy in the TS3-legacy protocol path.

**Recommendation:** implement whisper-mode sending in the bot (small change),
verify with a real TS6 client listening test, and run at 256–510 kbps VBR.
Details and caveats below.

---

## 1. How TS6 audio actually works

Findings from reverse-engineering `tsserver` (37 MB stripped C++ ELF) and the
client `TeamSpeak` binary (82 MB, CEF-based UI + native engine):

- **Codec:** Opus only for modern clients (Opus Voice = codec 4 mono,
  Opus Music = codec 5 stereo, both 48 kHz). The server statically links
  **libopus 1.6.1** and also contains Speex/CELT legacy decode code.
- **The server does not transcode voice.** It forwards the encoded Opus
  payload byte-for-byte to other clients in the channel (verified: sent and
  received frame sizes are identical at every bitrate). Server-side Opus
  *decoding* exists (`workspace/audio/team_audio_common/decode.cpp`) but is
  used for the new streaming/playback features, not for channel voice
  forwarding.
- **Channel codec/quality settings are advisory.** They tell official clients
  what bitrate to encode at; the server does not re-encode to match them. A
  bot can send any bitrate the packet-size policy allows (this is what your
  bot already does at 128 kbps).
- **No configuration option exists** to raise the limits: `CONFIG.md`,
  `--help`, env vars and `tsserver.yaml` contain no voice-size/codec-bitrate
  settings. TeamSpeak staff confirmed on the forum (Oct 2025) that the Opus
  voice bitrate limit cannot be raised by configuration.
- TS6 also ships a separate **streaming feature** (screen-share style,
  protobuf `teamspeak.servermessages.streaming.SetupStreamRequest` with its
  own `codec` field). Staff stated streaming supports up to 10 Mbps video and,
  since client beta3.3, **320 kbps audio**. This is a different transport path
  (see Option C).

## 2. Where the limits live (exact locations)

### 2.1 Receive-side gate — the one that actually drops your packets

`IncomingPacket` header validator at **`0xef6b20`** (server) checks the total
datagram size against a **per-type maximum-size table in `.rodata` at
`0x297e30`** (`uint16[9]`):

| Packet type | Max total bytes |
|---|---|
| 0 — voice | **500** |
| 1 — voice whisper | **9000** |
| 2/3 — command / command-low | 1108 |
| 4–7 — ack/ping/pong/… | 50 |
| 8 — init | 1108 |

Packets over the limit are **silently dropped at the raw entry point**
(`Server_Packet_Handler` vfunc[2] at `0xec3e00`, release at `0xec4044`)
*before* dispatch — no log line, no metric, no error to the sender. This is
exactly the "silent ~6% drop at 192 kbps VBR" your README measured: VBR peaks
exceed 484 payload bytes while the average stays under.

With the 16-byte voice header, the voice cap means:
**max Opus payload = 484 bytes = 193.6 kbps CBR** (20 ms frames).

Notable detail: the validator **skips the size check entirely when the
packet's first header field == 2** (presumably the TS6-native protocol
version) — evidence that TeamSpeak's own newer protocol path is not bound by
the legacy 500-byte policy.

### 2.2 Send-side gates (secondary)

The outgoing voice path has additional hardcoded "packet MTU" checks —
`get_packet_mtu(is_v6)` inlined as **500 (IPv4) / 1108 (IPv6)**:

| Address | Role |
|---|---|
| `0xb2e7dc` | fast-path per-recipient loop: `cmp eax, 500; ja drop` |
| `0xeca71c/21` | `packethandler_base.cpp` assert gate (500/1108) |
| `0xefc370/75`, `0xefd8a2/a7`, `0xefd8d6/db`, `0xefe562/67` | MTU helpers on the send path |

These only matter *after* the receive gate passes (e.g. for a patched
server). The whisper forwarding loop (`0xb2e970`) has **no 500-byte check**,
consistent with the 9000-byte whisper allowance.

### 2.3 The official client has the same policy

The TS6 client binary contains the **identical table** (file offset
`0xf24cb0`, values `500, 9000, 1108, 1108, 50, 50, 50, 50, 1108`) referenced
by the **identical validator** (code at `0x45d2d25`, same
`cmp size, table[type]; jbe valid` pattern). Consequences:

- A patched server sending >500-byte *normal voice* packets would be
  **silently dropped by every official client**.
- **Whisper packets ≤ 9000 bytes pass the official client's validation.**

## 3. Empirical evidence (all in the Agent-Sandbox VM)

Harness: new `examples/bitratesweep.rs` — two headless clients (sender +
receiver), CBR Opus Music frames of exact sizes, per-size loss + decode
verification; server run with `--metrics-voice` where useful.

### Stock (unpatched) server, normal voice, CBR

| Bitrate | Frame payload | Result |
|---|---|---|
| 128 000 | 320 B | 500/500 delivered |
| 160 000 | 400 B | 500/500 |
| 192 000 | 480 B | 500/500 |
| **193 600** | **484 B** | **500/500 — last passing size** |
| **194 000** | **485 B** | **0/500 — first failing size** |
| 200 000–510 000 | 500–1275 B | 0% delivered |

The cliff is exactly at 484→485 payload bytes (500→501 total). Drops are
100% silent: no log, and `teamspeak_voice_packets_dropped_total` does not
count them (that metric only covers queue expiry).

### Stock server, **channel-whisper** packets (type 1)

| Bitrate | Mode | Result |
|---|---|---|
| 256 000 | CBR 640 B | 300/300, decode OK |
| 510 000 | CBR 1275 B | 300/300, decode OK |
| 510 000 | VBR (music-like content) | 300/300, decode OK, ~20 ms gaps |

**Full Opus quality through a completely unmodified server.**

### Patched server (12 locations, see §4), normal voice

| Bitrate | Result |
|---|---|
| 256 000 / 384 000 / 510 000 CBR | 400/400 each, zero decode errors |
| 128 000 VBR (bot's current mode) | 300/300 — backward compatible |
| 193 600 CBR | 200/200 — legacy sizes unaffected |

### Runtime tracing (gdb)

- Receive path confirmed via `recvmsg` catchpoints: 656-byte datagrams arrive
  intact and are released (freed) at `0xec4044` without ever reaching the
  packet dispatch — pinpointing the receive-side table gate.
- Working 484 B packets traced: UDP recv → `Server_Packet_Handler` raw entry
  (`0xec3e00`) → dispatch (`0xec4120`) → `ServerParser` voice thunk
  (`0xbb9680`) → per-recipient forward loop (`0xb2e3d0`) → `sendmsg`.

## 4. Option A — Whisper-mode sending (recommended, no patches)

**Idea:** send each Opus frame as `AudioData::C2SWhisper` targeting the bot's
own channel instead of `AudioData::C2S`. The server delivers it to everyone in
the channel as whisper voice; the 9000-byte allowance applies on both ends.

**Proven:** 510 kbps stereo, zero loss, clean decode (§3).

**Bot implementation sketch** (not implemented — this was an investigation):
- In the sender (`src/ts/conn.rs` / pacer hand-off), wrap frames as
  `C2SWhisper { id, codec: OpusMusic, channels: vec![channel_id], clients: vec![], data }`.
- Resolve the home channel id once at join (bookkeeping or WebQuery).
- Add a config flag, e.g. `AUDIO_WHISPER=1`, and raise `AUDIO_BITRATE_KBPS`
  (256 or 510; VBR is fine — peaks are bounded by libopus at ~1275 B/frame).
- Keep normal-voice mode as fallback (≤128 kbps as today).

**Caveats to verify before relying on it:**
1. **Real-client listening test** (the one thing this investigation could not
   do headlessly): join the test server with the official TS6 client and
   confirm whisper audio from a same-channel sender plays normally, at normal
   volume. Client-side *validation* is proven; playback routing for
   same-channel whispers is inherited TS3 semantics but untested here.
2. **Whisper permissions** on the real server: TS3-style
   `i_client_whisper_power` / `i_client_needed_whisper_power` may apply. It
   worked with default groups on a fresh beta14 server; the bot may need a
   group grant on your production server.
3. Listeners' client **whisper volume** settings could affect loudness;
   check whether TS6 shows a "whispering" indicator for the bot.
4. Beta churn: re-run `scripts/bitrate-sweep.sh` after server/client updates.

## 5. Option B — Binary patching (proven, but impractical at scale)

`research/patch_mtu.py` produces `tsserver-patched` from the beta14 binary:

- 11 code immediates 500/1108 → 1536 (§2.2 addresses), and
- the receive table entry `0x297e30`: voice 500 → 1536.

Result: normal voice up to 1520 B payload (> Opus max 1275) works end-to-end
between patched server and tsclientlib receivers (§3).

**Why this is not the answer for a public server:**
- The **official client drops >500 B voice on receive** (§2.3). Every listener
  would need a patched client (client table at file offset `0xf24cb0`; the
  client also has send-side MTU gates). Distributing patched clients is
  fragile and almost certainly an EULA violation.
- Every beta update changes offsets; the patch must be re-derived each time
  (the patch script asserts expected bytes, so it fails safe).
- Server license/anti-tamper: no integrity check blocked the patched binary
  in testing, but TeamSpeak could add one, and modifying the server binary
  likely violates the beta EULA. Use only on disposable test servers.

Hashes (beta14, build 2026-11-16):
- original: `2ed79da0bab850069f0433287843264f04ce5b8ce0c22f598e1340bb27f6aaa1`
- fully patched: `19aab5294bb3d79d6aaa67bdbb8062aa852bf142b9ced62931d90f1d4367eddb`

## 6. Option C — TS6 streaming feature (worth watching)

TS6's built-in streaming (screen-share) path is separate from channel voice:
staff report **320 kbps audio since beta3.3** and up to 10 Mbps video. The
server binary contains the full protobuf surface
(`SetupStreamRequest.codec`, `StreamInfo`, `client_is_streaming`, …). A bot
that registers as a *streamer* could potentially deliver high-quality audio
through this sanctioned path without any hacks. Unexplored here: it requires
the streaming signaling handshake (and possibly the TS6-native protocol),
which tsclientlib does not currently implement. This is the most
"future-proof" avenue if TeamSpeak exposes it to bots.

## 7. Option D — TS6-native protocol (observed, unexplored)

The size validator skips the max-size check when header field 0 == 2
(§2.1) — i.e., TS6-native protocol packets are not bound by the 500-byte
legacy policy. Speaking the native TS6 voice protocol (as the official client
does) would likely lift the cap legitimately. tsclientlib currently sends
TS3-format voice; implementing the native format is a larger project, but
this is where TeamSpeak is heading.

## 8. Quality perspective

- Opus 128 kbps stereo (current bot setting) is already close to transparent
  for most music; the audible problem you measured was **packet loss + PLC
  stretching** when VBR peaks crossed 484 B, not the 128 kbps rate itself.
- With Option A, **256 kbps VBR** is a safe, meaningful upgrade on stock
  servers; 510 kbps is the codec ceiling (diminishing returns beyond ~256k).
- Lossless is impossible: the protocol only carries Opus (or legacy
  Speex/CELT). No patch changes that.

## 9. Reproduction & artifacts

Everything lives in `research/` (this folder) and `scripts/`:

| File | Purpose |
|---|---|
| `examples/bitratesweep.rs` | two-client CBR/VBR sweep with decode verification (`--cbr/--vbr`, `--bitrate`, `--whisper <cid>`) |
| `scripts/bitrate-sweep.sh` | disposable metrics-enabled server (`up`/`sweep <bps>…`/`down`) |
| `research/tsserver` | extracted beta14 server binary |
| `research/tsserver-patched` | patched binary (Option B) |
| `research/patch_mtu.py` | the patch, with byte assertions + hashes |
| `research/find_xrefs.py`, `find_cmp.py`, `rtti_vtable.py` | RE helpers (string xrefs, constant scans, RTTI→vtable) |
| `research/gdb-*.txt`, `run-gdb-server.sh` | runtime trace scripts |
| `research/*.asm` | disassembly excerpts of the key functions |
| sandbox `~/ts6-research/` | server extract, client extract (`client/TeamSpeak`), gdb logs |

Quick start (sandbox):
```bash
cd ~/TS6-Music-Bot
scripts/bitrate-sweep.sh up                      # stock server + metrics :9988
scripts/bitrate-sweep.sh sweep 128000 193600 194000 256000
# whisper mode against any test server with channel id 2:
./target/release/examples/bitratesweep 127.0.0.1:9988 --channel Music \
    --seconds 8 --cbr --bitrate 510000 --whisper 2
```

## 10. Limits of this investigation

- Official-client **playback** of high-bitrate whispers was not verified with
  the GUI client (headless VM); only the client's receive validation was
  proven statically. Do the listening test before switching the bot over.
- Tested server = beta14, client = beta5.2. Other builds may move offsets or
  change policy (the sweep harness makes re-verification cheap).
- The streaming feature (Option C) and native protocol (Option D) were
  identified but not implemented/tested.
- Context7 had no `audiopus`/`tsclientlib` documentation; API facts were
  verified against the actual dependency sources in the sandbox cargo cache.
- RE provider note: no Ghidra/IDA was configured for REA, so analysis used
  REA session inventory plus objdump/gdb/python tooling on the binaries.
