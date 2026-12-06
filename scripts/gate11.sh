#!/usr/bin/env bash
# Phase 11 gate: whisper mode + codec quality (web API + live audio + persist).
# Run inside the VM repo root: scripts/gate11.sh
# Proves: settings API clamps, 510 kbps whisper audio actually decodes at a
# receiver, normal-voice fallback still works, settings survive a restart,
# and the UI carries the controls.
set -uo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."
exec 9>/tmp/gate11.lock
flock -n 9 || { echo "another gate11 is running; aborting"; exit 1; }
RUN=$$
set -a; source .env; set +a
BASE="http://127.0.0.1:${WEB_BIND##*:}"
JAR=/tmp/g11.$RUN.jar
GLOG=/tmp/g11.$RUN.log
PLOG=/tmp/g11.$RUN.probe.log
STATE=data/gate11-state.$RUN.json
KEYFILE=.ts-test-server/webquery.key
QURL=${TS_QUERY_URL:-http://127.0.0.1:10080}
GATECHAN=${TS_TEST_GATE_CHAN:-GateQ11}
T1=e7cb6af9a61a217f7bb656c761ebf9ea   # Put On Your Old Brown Shoes

fail=0
STAMP() { date -u +%H:%M:%S; }
ok()   { echo "$(STAMP) PASS: $*"; }
bad()  { echo "$(STAMP) FAIL: $*"; fail=1; }
log()  { echo "$(STAMP) ....: $*"; }
jqf() { jq -r "$1" 2>/dev/null; }
api() {
	local m=$1 p=$2 b=${3:-}
	if [ -n "$b" ]; then
		curl -s -m 25 -b "$JAR" -c "$JAR" -H 'Content-Type: application/json' \
			-X "$m" -d "$b" "$BASE$p"
	else
		curl -s -m 25 -b "$JAR" -c "$JAR" -X "$m" "$BASE$p"
	fi
}
state() { api GET /api/status; }
cleanup() { pkill -x webbot 2>/dev/null; pkill -x probe 2>/dev/null; rm -f "$JAR"; sleep 1; }
trap 'rm -f "$JAR" "$STATE"' EXIT

docker restart ts6-test >/dev/null 2>&1
sleep 8
curl -s -m 5 -H "x-api-key: $(cat "$KEYFILE")" \
	"$QURL/1/channelcreate?channel_name=$GATECHAN&channel_flag_permanent=1&pid=1" >/dev/null 2>&1 || true

start_bot() {
	env TS_CHANNEL=$GATECHAN PRESENCE_MODE=connected IDLE_GRACE_SECS=300 \
		AUDIO_BITRATE_KBPS=128 AUDIO_WHISPER=0 STATE_PATH=$STATE \
		./target/release/examples/webbot >"$GLOG" 2>&1 </dev/null &
	if ! timeout 30 bash -c "until curl -s -o /dev/null -m 3 $BASE/login; do sleep 1; done"; then
		bad "webbot never listened"; tail -6 "$GLOG"; cleanup; exit 1
	fi
	curl -s -c "$JAR" -o /dev/null -m 8 --data-urlencode "password=$WEB_PASSWORD" "$BASE/login"
}

cleanup
start_bot
ok "webbot listening + logged in"

# --- defaults + settings API ---
r=$(state)
echo "$r" | jq -e '.whisper==false and .bitrate_kbps==128' >/dev/null \
	&& ok "defaults: whisper off, 128 kbps" || bad "defaults: $(echo "$r" | jq -c '{whisper,bitrate_kbps}')"
r=$(api POST /api/player/audio '{"whisper":false,"bitrate_kbps":510}')
echo "$r" | jq -e '.whisper==false and .bitrate_kbps==128' >/dev/null \
	&& ok "normal mode clamps 510 -> 128" || bad "clamp: $(echo "$r" | jq -c '{whisper,bitrate_kbps}')"
r=$(api POST /api/player/audio '{"whisper":true,"bitrate_kbps":510}')
echo "$r" | jq -e '.whisper==true and .bitrate_kbps==510' >/dev/null \
	&& ok "whisper on unlocks 510 kbps" || bad "whisper: $(echo "$r" | jq -c '{whisper,bitrate_kbps}')"
code=$(curl -s -o /dev/null -w '%{http_code}' -m 8 -b "$JAR" -H 'Content-Type: application/json' \
	-d '{"bitrate_kbps":9999}' "$BASE/api/player/audio")
[ "$code" = "400" ] && ok "out-of-range bitrate rejected" || bad "9999 kbps -> $code"
# SSE carries the settings
sse=$(curl -s -N -m 4 -b "$JAR" "$BASE/events" | grep -m1 '^data:' || true)
echo "$sse" | grep -q '"whisper":true' && echo "$sse" | grep -q '"bitrate_kbps":510' \
	&& ok "SSE carries whisper/bitrate" || bad "SSE settings: ${sse:0:120}"

# --- play at 510 kbps whisper; a probe client must hear + decode it ---
r=$(api POST /api/player/play "{\"ids\":[\"$T1\"]}")
echo "$r" | jq -e '.state=="playing"' >/dev/null && ok "play started" || bad "play: ${r:0:120}"
p0=$(state | jqf '.position'); log "waiting for audio (cold fetch can take a while)"
end=$((SECONDS + 180)); adv=0
while [ $SECONDS -lt $end ]; do
	p1=$(state | jqf '.position')
	if awk -v a="$p0" -v b="$p1" 'BEGIN{exit !(b > a + 2)}'; then adv=1; break; fi
	sleep 4
done
[ $adv = 1 ] && ok "position advancing ($p0 -> $p1 s)" || { bad "position frozen"; cleanup; exit 1; }
# The probe asserts audible loudness; the dev .env default volume (30) is
# below its threshold, so raise it through the API like a user would.
api POST /api/player/volume '{"volume":80}' >/dev/null
sleep 1

# average encoded frame size from the pacer counters (510k VBR music >> 128k)
b0=$(state | jqf '.audio.bytes_sent'); f0=$(state | jqf '.audio.frames_sent')
./target/release/examples/probe "127.0.0.1:${TS_PORT:-9987}" --channel "$GATECHAN" \
	--seconds 10 --no-tone --max-big-gaps 2 >"$PLOG" 2>&1
grep -q "PROBE OK" "$PLOG" && ok "probe hears 510 kbps whisper audio" || bad "probe: $(tail -2 "$PLOG")"
b1=$(state | jqf '.audio.bytes_sent'); f1=$(state | jqf '.audio.frames_sent')
avg=$(awk -v b="$((b1 - b0))" -v f="$((f1 - f0))" 'BEGIN{if(f>0) printf "%.0f", b/f; else print 0}')
log "avg encoded frame ${avg} B over $((f1 - f0)) frames"
[ "${avg:-0}" -gt 600 ] && ok "wire bitrate is high-quality (avg ${avg} B/frame)" \
	|| bad "avg frame ${avg} B looks like low bitrate"

# --- back to normal voice: clamped + still audible ---
r=$(api POST /api/player/audio '{"whisper":false}')
echo "$r" | jq -e '.whisper==false and .bitrate_kbps==128' >/dev/null \
	&& ok "whisper off clamps live bitrate to 128" || bad "off-clamp: $(echo "$r" | jq -c '{whisper,bitrate_kbps}')"
sleep 2
./target/release/examples/probe "127.0.0.1:${TS_PORT:-9987}" --channel "$GATECHAN" \
	--seconds 8 --no-tone --max-big-gaps 2 >"$PLOG" 2>&1
grep -q "PROBE OK" "$PLOG" && ok "probe hears 128 kbps normal voice" || bad "probe normal: $(tail -2 "$PLOG")"

# --- UI carries the controls ---
html=$(curl -s -m 8 -b "$JAR" "$BASE/")
echo "$html" | grep -q 'id="set-whisper"' && echo "$html" | grep -q 'id="set-quality"' \
	&& ok "UI has whisper toggle + quality select" || bad "UI controls missing"
js=$(curl -s -m 8 "$BASE/assets/app.js")
echo "$js" | grep -q 'renderAudioSettings' && echo "$js" | grep -q '/api/player/audio' \
	&& ok "app.js wires the settings" || bad "app.js wiring missing"

# --- persistence across restart ---
api POST /api/player/audio '{"whisper":true,"bitrate_kbps":256}' >/dev/null
sleep 6   # let the debounced saver write (5 s)
pkill -x webbot; sleep 3
grep -q '"whisper": true' "$STATE" && grep -q '"bitrate_kbps": 256' "$STATE" \
	&& ok "state.json persists audio settings" || bad "persist: $(jq -c '{whisper,bitrate_kbps}' "$STATE" 2>/dev/null)"
start_bot
r=$(state)
echo "$r" | jq -e '.whisper==true and .bitrate_kbps==256' >/dev/null \
	&& ok "restart restores whisper=true 256 kbps" || bad "restore: $(echo "$r" | jq -c '{whisper,bitrate_kbps}')"

pkill -x webbot 2>/dev/null
sleep 2
echo "=== gate11: $([ $fail -eq 0 ] && echo ALL-PASS || echo FAILURES) ==="
tail -4 "$GLOG"
exit $fail
