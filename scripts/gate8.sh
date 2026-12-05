#!/usr/bin/env bash
# Phase 8 gate: persistence + crash-safe resume.
#   play -> seek -> kill -9 -> restart -> queue/position restored (paused)
#   -> connect resumes at the saved position.
#   pause -> kill -9 -> restart -> stays paused after connect (was_playing=false).
set -uo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."
exec 9>/tmp/gate8.lock
flock -n 9 || { echo "another gate8 is running; aborting"; exit 1; }
set -a; source .env; set +a
KEYFILE=.ts-test-server/webquery.key
QURL=${TS_QUERY_URL:-http://127.0.0.1:10080}
GATECHAN=${TS_TEST_GATE_CHAN:-GateQ5}
NICK=${TS_NICKNAME:-TS6 Music Bot}
BASE="http://127.0.0.1:${WEB_BIND##*:}"
BIN=./target/release/examples
RUN=$$
WLOG=/tmp/g8.$RUN.log
JAR=/tmp/g8.$RUN.jar
STATE=data/state.json
T1=e7cb6af9a61a217f7bb656c761ebf9ea

fail=0
STAMP() { date -u +%H:%M:%S; }
ok()   { echo "$(STAMP) PASS: $*"; }
bad()  { echo "$(STAMP) FAIL: $*"; fail=1; }
note() { echo "$(STAMP) INFO: $*"; }

wait() { local d=$1 desc=$2 cond=$3 end=$((SECONDS + $1))
	until eval "$cond"; do
		[ "$SECONDS" -lt "$end" ] || { bad "timeout(${d}s): $desc"; return 1; }
		sleep 1
	done
	ok "$desc"
}
api() { curl -s -m 20 -b "$JAR" -c "$JAR" ${1:+-X "$1"} ${2:+-H "Content-Type: application/json" -d "$2"} "$BASE${3:-/api/status}"; }
status() { api GET '' /api/status; }
jqf() { jq -r "$1" 2>/dev/null; }

start_webbot() {
	pkill -x webbot 2>/dev/null
	for i in $(seq 1 20); do pgrep -x webbot >/dev/null || break; sleep 1; done
	env TS_CHANNEL=$GATECHAN IDLE_GRACE_SECS=8 "$BIN/webbot" >>"$WLOG" 2>&1 </dev/null &
	timeout 40 bash -c "until curl -s -o /dev/null -m 2 $BASE/login; do sleep 1; done" \
		|| { bad "webbot did not come up"; return 1; }
	curl -s -c "$JAR" -o /dev/null --data-urlencode "password=$WEB_PASSWORD" "$BASE/login"
}

cleanup() { pkill -x webbot 2>/dev/null; rm -f "$JAR"; sleep 1; }
trap 'rm -f "$JAR"' EXIT

cleanup
rm -f "$STATE"
docker restart ts6-test >/dev/null 2>&1
sleep 8
curl -s -m 5 -H "x-api-key: $(cat "$KEYFILE")" "$QURL/1/channelcreate?channel_name=$GATECHAN&channel_flag_permanent=1&pid=1" >/dev/null 2>&1 || true

start_webbot || { tail -5 "$WLOG"; exit 1; }
ok "webbot #1 up"

# --- play, seek, let the debounced save land, then crash it ---
api POST "{\"ids\":[\"$T1\"]}" /api/player/play >/dev/null
wait 30 "playback starts" 'test "$(status | jqf .state)" = "playing"'
# Seek only works once the file has landed (cold fetch can take a while).
wait 180 "file loaded (position moves)" \
	'awk -v p="$(status | jqf .position)" "BEGIN{exit !(p > 0.5)}"'
api POST '{"position_secs": 40}' /api/player/seek >/dev/null
wait 15 "seek applied" 'awk -v p="$(status | jqf .position)" "BEGIN{exit !(p > 39)}"' 
sleep 7   # debounce is 5 s
P1=$(status | jqf .position)
note "before crash: pos=${P1}s"
[ -f "$STATE" ] && ok "state file written" || bad "no $STATE before crash"
jq -e '.was_playing == true and .current == 0 and .position > 38 and (.queue|length) == 1' "$STATE" >/dev/null \
	&& ok "state file has queue+position while playing" || bad "state file wrong: $(jq -c '{wp:.was_playing,p:.position}' "$STATE" 2>/dev/null)"
pkill -9 -x webbot; sleep 1
ok "killed -9 mid-track"

# --- restart: restored but NOT playing ---
start_webbot || { tail -5 "$WLOG"; exit 1; }
ok "webbot #2 up"
S1=$(status)
echo "$S1" | jq -e '.state == "paused" and (.queue|length) == 1' >/dev/null \
	&& ok "queue restored, paused (no autoplay)" || bad "restore state: $(echo "$S1" | jq -c '{s:.state,q:(.queue|length)}')"
echo "$S1" | jq -e --arg t "Put On Your Old Brown Shoes" '.current.track.title == $t' >/dev/null \
	&& ok "current track restored" || bad "current track: $(echo "$S1" | jq -r .current.track.title)"
R1=$(echo "$S1" | jqf .position)
awk -v a="$R1" -v b="$P1" 'BEGIN{exit !(b > a - 5 && b < a + 5)}' \
	&& ok "restored position ($R1 vs ${P1})" || bad "position off: restored=$R1 saved=$P1"
sleep 3
R2=$(status | jqf .position)
awk -v a="$R1" -v b="$R2" 'BEGIN{exit !(b == a)}' \
	&& ok "position frozen while paused" || bad "position moved while paused: $R1 -> $R2"

# --- connect resumes from the saved position ---
api POST '{}' /api/bot/connect >/dev/null
wait 20 "connect resumes playback" 'test "$(status | jqf .state)" = "playing"'
wait 20 "position climbs past the restore point" \
	'awk -v a="'"$R2"'" -v b="$(status | jqf .position)" "BEGIN{exit !(b > a + 2)}"'
ok "resumed at saved position"
api POST '{"position_secs": 90}' /api/player/seek >/dev/null

# --- pause, crash again: was_playing=false must stay paused ---
api POST '{}' /api/player/pause >/dev/null
sleep 7
jq -e '.was_playing == false' "$STATE" >/dev/null && ok "saved was_playing=false" || bad "was_playing not saved"
PP=$(status | jqf .position)
pkill -9 -x webbot; sleep 1
start_webbot || { tail -5 "$WLOG"; exit 1; }
ok "webbot #3 up"
api POST '{}' /api/bot/connect >/dev/null
sleep 6
S3=$(status)
[ "$(echo "$S3" | jqf .state)" = "paused" ] && ok "stays paused after connect (was_playing=false)" \
	|| bad "unexpected state after connect: $(echo "$S3" | jqf .state)"
P3=$(echo "$S3" | jqf .position)
awk -v a="$PP" -v b="$P3" 'BEGIN{exit !(b > a - 5 && b < a + 5)}' \
	&& ok "paused position restored ($P3 vs $PP)" || bad "paused position off: $P3 vs $PP"

pkill -x webbot 2>/dev/null
wait 25 "clean shutdown" 'grep -q "WEB-clean-shutdown" "'"$WLOG"'"'
echo "=== gate8: $([ $fail -eq 0 ] && echo ALL-PASS || echo FAILURES) ==="
jq -c '{wp:.was_playing,p:.position,q:(.queue|length)}' "$STATE" 2>/dev/null
exit $fail
