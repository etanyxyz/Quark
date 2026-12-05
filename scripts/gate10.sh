#!/usr/bin/env bash
# Phase 10 hardening gate (runs alongside other work: never pkills, uses its
# own port and PIDs):
#   1. corrupted state.json -> backed up + clean start
#   2. missing track in state.json -> dropped with a log line, cursor kept
#   3. Jellyfin down at boot -> retries then exits with a clear error
#   4. SIGTERM -> final state save + clean shutdown log
set -uo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."
exec 9>/tmp/gate10.lock
flock -n 9 || { echo "another gate10 is running; aborting"; exit 1; }
set -a; source .env; set +a
GATECHAN=${TS_TEST_GATE_CHAN:-GateQ5}
PORT=8082
BASE="http://127.0.0.1:$PORT"
BIN=./target/release/examples
SP=data/state.p10.json
RUN=$$
WLOG=/tmp/g10.$RUN.log
JAR=/tmp/g10.$RUN.jar

fail=0
STAMP() { date -u +%H:%M:%S; }
ok()  { echo "$(STAMP) PASS: $*"; }
bad() { echo "$(STAMP) FAIL: $*"; fail=1; }
note(){ echo "$(STAMP) INFO: $*"; }
wait() { local d=$1 desc=$2 cond=$3 end=$((SECONDS + $1))
	until eval "$cond"; do
		[ "$SECONDS" -lt "$end" ] || { bad "timeout(${d}s): $desc"; return 1; }
		sleep 1
	done
	ok "$desc"
}

trap 'rm -f "$JAR" "$SP"' EXIT

# --- 1. corrupted state.json ---
rm -rf data/state.p10.json*
echo '{"queue": [ broken' >"$SP"
env WEB_BIND="127.0.0.1:$PORT" STATE_PATH="$SP" TS_CHANNEL=$GATECHAN IDLE_GRACE_SECS=8 \
	"$BIN/webbot" >"$WLOG" 2>&1 </dev/null &
PID=$!
timeout 30 bash -c "until curl -s -o /dev/null -m 1 $BASE/login; do sleep 0.2; done" \
	|| { bad "webbot did not start with corrupted state"; tail -5 "$WLOG"; kill "$PID"; exit 1; }
sleep 2
ls data/state.p10.json.corrupt-* >/dev/null 2>&1 \
	&& ok "corrupted state backed up" || bad "no .corrupt backup created"
grep -q "is corrupted" "$WLOG" && ok "corruption logged" || bad "corruption not logged"
curl -s -c "$JAR" -o /dev/null --data-urlencode "password=$WEB_PASSWORD" "$BASE/login"
Q=$(curl -s -b "$JAR" "$BASE/api/queue" | jq -r '.queue|length')
[ "$Q" = "0" ] && ok "started clean (empty queue)" || bad "queue not empty: $Q"

# --- 4. SIGTERM saves state + clean shutdown ---
kill -TERM "$PID"
wait 20 "clean shutdown on SIGTERM" 'grep -q "WEB-clean-shutdown" "'"$WLOG"'"'
wait 5 "final state file written" 'test -s "'"$SP"'"'

# --- 2. state.json with one gone track ---
# (webbot restored the empty state above; now seed a bogus id + a real one)
cat >"$SP" <<JSON
{"version":1,"saved_at":1,"queue":[
 {"id":"deadbeefdeadbeefdeadbeefdeadbeef","title":"Gone","artists":["X"],"album":null,
  "duration":100.0,"cover":null,"container":null,"codec":null,"size_bytes":null,"normalization_gain":null},
 {"id":"15da727495a325356cb5c60bbf22bfc1","title":"It's Raining Again","artists":["Supertramp"],
  "album":"A","duration":265.8,"cover":"15da727495a325356cb5c60bbf22bfc1","container":"flac",
  "codec":null,"size_bytes":1,"normalization_gain":null}],
 "current":0,"position":10.0,"volume":30,"shuffle":false,"repeat":"off","was_playing":false}
JSON
: >"$WLOG"
env WEB_BIND="127.0.0.1:$PORT" STATE_PATH="$SP" TS_CHANNEL=$GATECHAN IDLE_GRACE_SECS=8 \
	"$BIN/webbot" >"$WLOG" 2>&1 </dev/null &
PID=$!
timeout 30 bash -c "until curl -s -o /dev/null -m 1 $BASE/login; do sleep 0.2; done" \
	|| { bad "webbot did not start"; kill "$PID"; exit 1; }
sleep 2
grep -q "dropping track deadbeef" "$WLOG" && ok "gone track dropped with a log line" \
	|| bad "no drop log: $(grep -c 'persist' "$WLOG") persist lines"
curl -s -c "$JAR" -o /dev/null --data-urlencode "password=$WEB_PASSWORD" "$BASE/login"
S=$(curl -s -b "$JAR" "$BASE/api/status")
[ "$(echo "$S" | jq -r '.queue|length')" = "1" ] && ok "remaining track restored" \
	|| bad "queue: $(echo "$S" | jq -c '.queue|length')"
[ "$(echo "$S" | jq -r '.current.track.title')" = "It's Raining Again" ] \
	&& ok "cursor re-pointed to the surviving track" \
	|| bad "current: $(echo "$S" | jq -r '.current.track.title')"
kill -TERM "$PID"; sleep 2

# --- 3. Jellyfin down at boot: retries then exits clearly ---
: >"$WLOG"
JELLYFIN_URL=http://127.0.0.1:9 timeout 40 env JELLYFIN_URL=http://127.0.0.1:9 \
	WEB_BIND="127.0.0.1:$PORT" STATE_PATH="$SP" TS_CHANNEL=$GATECHAN \
	"$BIN/webbot" >"$WLOG" 2>&1
RC=$?
note "jellyfin-down exit code: $RC"
grep -q "attempt 5/5 failed" "$WLOG" && ok "jellyfin retried 5 times" || bad "no retry sequence"
[ $RC -ne 0 ] && ok "exits non-zero when Jellyfin stays down" || bad "exit code 0 with JF down"
echo "=== gate10: $([ $fail -eq 0 ] && echo ALL-PASS || echo FAILURES) ==="
exit $fail
