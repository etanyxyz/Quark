#!/usr/bin/env bash
# Phase 6 web API gate. Run inside the VM repo root: scripts/gate6.sh
# Exercises every REST route against a live webbot, plus the SSE stream.
# Secrets: .env is sourced; the web password is used via variable, never echoed.
set -uo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."
# One gate at a time; per-run files so a stray/orphan run cannot poison
# this one's cookie jar or log (learned the hard way).
exec 9>/tmp/gate6.lock
flock -n 9 || { echo "another gate6 is running; aborting"; exit 1; }
RUN=$$
set -a; source .env; set +a
BASE="http://127.0.0.1:${WEB_BIND##*:}"
JAR=/tmp/g6.$RUN.jar
GLOG=/tmp/g6.$RUN.log
KEYFILE=.ts-test-server/webquery.key
QURL=${TS_QUERY_URL:-http://127.0.0.1:10080}
GATECHAN=${TS_TEST_GATE_CHAN:-GateQ5}
NICK=${TS_NICKNAME:-TS6 Music Bot}
T1=e7cb6af9a61a217f7bb656c761ebf9ea   # Put On Your Old Brown Shoes (184 MB)
T2=15da727495a325356cb5c60bbf22bfc1   # It's Raining Again (186 MB)

fail=0
STAMP() { date -u +%H:%M:%S; }
ok()   { echo "$(STAMP) PASS: $*"; }
bad()  { echo "$(STAMP) FAIL: $*"; fail=1; }
log()  { echo "$(STAMP) ....: $*"; }

jqf() { jq -r "$1" 2>/dev/null; }
api() { # api METHOD PATH [json-body]
	local m=$1 p=$2 b=${3:-}
	if [ -n "$b" ]; then
		curl -s -m 25 -b "$JAR" -c "$JAR" -H 'Content-Type: application/json' \
			-X "$m" -d "$b" "$BASE$p"
	else
		curl -s -m 25 -b "$JAR" -c "$JAR" -X "$m" "$BASE$p"
	fi
}
wait() { # wait <secs> <desc> '<cond>'
	local d=$1 desc=$2 cond=$3 end=$((SECONDS + $1))
	until eval "$cond"; do
		[ "$SECONDS" -lt "$end" ] || { bad "timeout(${d}s): $desc"; return 1; }
		sleep 1
	done
	ok "$desc"
}
state() { api GET /api/status; }

cleanup() { pkill -x webbot 2>/dev/null; pkill -x human 2>/dev/null; rm -f "$JAR"; sleep 1; }
trap 'rm -f "$JAR"' EXIT

docker restart ts6-test >/dev/null 2>&1
sleep 8
curl -s -m 5 -H "x-api-key: $(cat "$KEYFILE")" "$QURL/1/channelcreate?channel_name=$GATECHAN&channel_flag_permanent=1&pid=1" >/dev/null 2>&1 || true

cleanup
env TS_CHANNEL=$GATECHAN IDLE_GRACE_SECS=8 ./target/release/examples/webbot >"$GLOG" 2>&1 </dev/null &
if ! timeout 30 bash -c "until curl -s -o /dev/null -m 3 $BASE/login; do sleep 1; done"; then
	bad "webbot never listened"; tail -6 "$GLOG"; cleanup; exit 1
fi
ok "webbot listening"

# --- auth ---
code=$(curl -s -o /dev/null -w '%{http_code}' -m 5 "$BASE/api/status")
[ "$code" = "401" ] && ok "api 401 without session" || bad "unauthenticated /api/status -> $code"
loc=$(curl -s -o /dev/null -w '%{http_code}' -m 5 "$BASE/")
[ "$loc" = "303" ] && grep -q "Sign in" <(curl -s -m 5 "$BASE/login") \
	&& ok "login page served, / redirects" || bad "login page (/ -> $loc)"
code=$(curl -s -o /dev/null -w '%{http_code}' -m 8 -d "password=definitely-wrong" "$BASE/login")
[ "$code" = "401" ] && ok "wrong password rejected" || bad "wrong password -> $code"
code=$(curl -s -c "$JAR" -o /dev/null -w '%{http_code}' -m 8 --data-urlencode "password=$WEB_PASSWORD" "$BASE/login")
[ "$code" = "303" ] && ok "login sets redirect" || bad "login -> $code"
[ -s "$JAR" ] && grep -q ts6session "$JAR" && ok "session cookie stored" || bad "no cookie in jar"
# form-encoded body must survive percent-decoding of special chars:
st=$(state); echo "$st" | jq -e '.version and .connection' >/dev/null \
	&& ok "authenticated /api/status" || bad "status with cookie: ${st:0:120}"

# --- play + live state ---
r=$(api POST /api/player/play "{\"ids\":[\"$T1\"]}")
echo "$r" | jq -e '.state=="playing" and (.queue|length)==1' >/dev/null \
	&& ok "play starts queue" || bad "play: $(echo "$r" | head -c 160)"
p0=$(state | jqf '.position'); log "position now ${p0}s (first fetch may take up to ~2 min cold)"
# wait until the position advances (proof audio pipeline runs via web)
end=$((SECONDS + 180)); adv=0
while [ $SECONDS -lt $end ]; do
	p1=$(state | jqf '.position')
	if awk -v a="$p0" -v b="$p1" 'BEGIN{exit !(b > a + 2)}'; then adv=1; break; fi
	sleep 4
done
[ $adv = 1 ] && ok "position advancing ($p0 -> $p1 s)" || bad "position frozen at $p1"

r=$(api POST /api/player/seek '{"position_secs": 30}')
echo "$r" | jq -e '.position >= 28' >/dev/null && ok "seek works" || bad "seek: $(echo "$r" | jqf '.position')"
r=$(api POST /api/player/pause)
[ "$(echo "$r" | jqf '.state')" = "paused" ] && ok "pause works" || bad "pause: $r"
r=$(api POST /api/player/toggle)
[ "$(echo "$r" | jqf '.state')" = "playing" ] && ok "toggle resumes" || bad "toggle: $r"
r=$(api POST /api/player/volume '{"volume": 42}')
[ "$(echo "$r" | jqf '.volume')" = "42" ] && ok "volume set" || bad "volume: $r"
r=$(api POST /api/player/mode '{"shuffle": true, "repeat": "one"}')
echo "$r" | jq -e '.shuffle==true and .repeat=="one"' >/dev/null && ok "mode set" || bad "mode: $r"

# --- queue ops ---
r=$(api POST /api/queue "{\"ids\":[\"$T2\"],\"where\":\"next\"}")
[ "$(echo "$r" | jqf '.queue|length')" = "2" ] && ok "enqueue next" || bad "enqueue: $r"
# no full-song playback in tests: reset modes, jump near the end, expect the
# chain to advance to track 2 within seconds
api POST /api/player/mode '{"shuffle": false, "repeat": "off"}' >/dev/null
api POST /api/player/seek '{"position_secs": 261}' >/dev/null
end=$((SECONDS + 25)); adv=0
while [ $SECONDS -lt $end ]; do
	[ "$(state | jqf '.current.track.title')" = "It's Raining Again" ] && { adv=1; break; }
	sleep 1
done
[ $adv = 1 ] && ok "auto-advanced after near-end seek (no full-song play)" || bad "no auto-advance"
before=$(api GET /api/queue | jqf '[.queue[].track.title]')
r=$(api POST /api/queue/move '{"from":1,"to":0}')
after=$(echo "$r" | jqf '[.queue[].track.title]')
[ "$after" != "$before" ] && ok "move reorders ($after)" || bad "move unchanged: $after"
r=$(api DELETE /api/queue/1)
[ "$(echo "$r" | jqf '.queue|length')" = "1" ] && ok "delete by index" || bad "delete: $r"
r=$(api POST /api/queue "{\"ids\":[\"$T1\",\"$T2\"],\"where\":\"end\"}")
[ "$(echo "$r" | jqf '.queue|length')" = "3" ] && ok "enqueue end batch" || bad "batch: $r"

# --- library ---
n=$(api GET '/api/library/albums?page=1' | jqf '.items|length')
[ "${n:-0}" -ge 1 ] && ok "library albums ($n)" || bad "albums empty"
n=$(api GET '/api/library/artists?page=1' | jqf '.items|length')
[ "${n:-0}" -ge 1 ] && ok "library artists ($n)" || bad "artists empty"
n=$(api GET '/api/library/playlists?page=1' | jqf '.items|length')
log "playlists: $n"
AID=$(api GET '/api/library/albums?page=1' | jqf '.items[0].id')
n=$(api GET "/api/library/albums/$AID/tracks" | jqf '.items|length')
[ "${n:-0}" -ge 1 ] && ok "album tracks ($n)" || bad "album tracks empty"
n=$(api GET '/api/library/search?q=raining' | jqf '.items|length')
[ "${n:-0}" -ge 1 ] && ok "search finds track ($n)" || bad "search empty"
sz=$(curl -s -m 10 -b "$JAR" -o /tmp/g6cover -w '%{size_download}' "$BASE/api/cover/$AID")
[ "${sz:-0}" -gt 1000 ] && ok "cover bytes ($sz)" || bad "cover too small: $sz"

# --- SSE ---
frames=$(curl -s -N -m 6 -b "$JAR" "$BASE/events" | grep -c '^data:' || true)
[ "$frames" -ge 2 ] && ok "SSE streams frames ($frames/6s)" || bad "SSE frames: $frames"
fresh=$(curl -s -N -m 8 -b "$JAR" "$BASE/events" | grep -o '"position":[0-9.]*' | tail -1)
log "SSE $fresh"

# --- bot override ---
r=$(api POST /api/bot/connect)
echo "$r" | jq -e '.override=="connected"' >/dev/null && ok "override=connect" || bad "bot connect: $r"
wait 20 "override connects bot (clientlist)" \
	'curl -s -m 5 -H "x-api-key: $(cat "$KEYFILE")" "$QURL/1/clientlist" | jq -e "[.body[]?|select(.client_nickname==\"$NICK\")]|length >= 1" >/dev/null'
r=$(api POST /api/bot/disconnect)
wait 20 "override disconnects" '[ "$(state | jqf .connection)" = "disconnected" ]'
r=$(api POST /api/bot/auto)
echo "$r" | jq -e '.override=="auto"' >/dev/null && ok "override back to auto" || bad "auto: $r"

# --- stop/clear + auth edge ---
r=$(api POST /api/player/stop)
[ "$(echo "$r" | jqf .state)" = "stopped" ] && ok "stop works" || bad "stop: $r"
r=$(api POST /api/queue/clear)
[ "$(echo "$r" | jqf '.queue|length')" = "0" ] && ok "clear works" || bad "clear: $r"
code=$(curl -s -o /dev/null -w '%{http_code}' -m 5 -b /dev/null "$BASE/api/queue")
[ "$code" = "401" ] && ok "queue needs session" || bad "queue no-cookie -> $code"
code=$(curl -s -o /dev/null -w '%{http_code}' -m 5 "$BASE/nonexistent")
log "unknown path -> $code (expect redirect to login)"

pkill -x webbot 2>/dev/null
wait 20 "clean shutdown" 'grep -q "WEB-clean-shutdown" "$GLOG"'

echo "=== gate6: $([ $fail -eq 0 ] && echo ALL-PASS || echo FAILURES) ==="
tail -4 "$GLOG"
exit $fail
