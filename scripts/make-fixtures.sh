#!/usr/bin/env bash
# Generate small audio fixtures for the Phase 3 unit tests.
# Test-tooling only: ffmpeg is used in the SANDBOX to create assets; the bot
# itself never depends on it. Fixtures are synthetic sine waves (public domain).
set -euo pipefail
cd "$(dirname "$0")/.."
mkdir -p tests/fixtures
if ! command -v ffmpeg >/dev/null; then
  echo "ffmpeg not found — install it in the sandbox (apt install ffmpeg) or skip fixtures" >&2
  exit 1
fi
gen() { # name, extra encode args
  local out="tests/fixtures/$1"; shift
  ffmpeg -y -loglevel error -f lavfi \
    -i "aevalsrc=0.8*sin(2*PI*440*t):sample_rate=44100:duration=2:channel_layout=mono" "$@" "$out"
}
gen_st() { # stereo variant
  local out="tests/fixtures/$1"; shift
  ffmpeg -y -loglevel error -f lavfi \
    -i "aevalsrc=0.8*sin(2*PI*440*t)|0.8*sin(2*PI*440*t):sample_rate=44100:duration=2:channel_layout=stereo" "$@" "$out"
}
gen tone_441_mono.wav     -ac 1 -sample_fmt s16
gen_st tone_441_stereo.mp3   -b:a 128k
gen_st tone_441_stereo.flac
gen_st tone_441_stereo.m4a   -c:a aac -b:a 128k
gen_st tone_441_stereo.ogg   -c:a libvorbis -q:a 3
gen_st tone_48_stereo.wav    -ar 48000 -sample_fmt s16
ls -la tests/fixtures/
echo "FIXTURES OK"
