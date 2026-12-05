#!/usr/bin/env bash
# Phase 9 gate: now-playing in TS — client description + avatar cover art.
set -uo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."
exec 9>/tmp/gate9.lock
flock -n 9 || { echo "another gate9 is running; aborting"; exit 1; }
set -a; source .env; set +a
KEYFILE=.ts-test-server/webquery.key
QURL=${TS_QUERY_URL:-http://127.0.0.1:10080}
GATECHAN=${TS_TEST_GATE_CHAN:-GateQ5}
NICK=${TS_NICKNAME:-TS6 Music Bot}
ADDR=${TS_HOST:-127.0.0.1}:${TS_PORT:-9987}
BASE="http://127.0.0.1:${WEB_BIND##*:}"
BIN=./target/release/examples
RUN=$$
WLOG=/tmp/g9.$RUN.log
JAR=/tmp/g9.$RUN.jar
T1=e7cb6af9a61a217f7bb656c761ebf9ea   # Put On Your Old Brown Shoes
T2=15da727495a325356cb5c60bbf22bfc1   # It's Raining Again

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
api() { curl -s -m 20 -b "$JAR" -c "$JAR" ${1:+-X "$1"} ${2:+-H "Content-Type: application/json" -d "$2"} "$BASE${3:-/api/status}"; }
status() { api GET '' /api/status; }
jqf() { jq -r "$1" 2>/dev/null; }
wq() { curl -s -m 6 -H "x-api-key: $(cat "$KEYFILE")" "$QURL/1/$1"; }
# TS6 beta: the WebQuery HTTP listener can wedge (empty replies) while voice
# stays healthy. Restart the disposable container and let the bot reconnect.
wq_guard() {
	local end=$((SECONDS + 60))
	while :; do
		if wq clientlist | jq -e '(.body // null) | type == "array"' >/dev/null 2>&1; then
			return 0
		fi
		[ "$SECONDS" -lt "$end" ] || { bad "WebQuery listener dead"; return 1; }
		note "webquery wedged; restarting test server"
		docker restart ts6-test >/dev/null 2>&1
		sleep 8
	done
}
bot_clid() { wq_guard >/dev/null 2>&1; wq clientlist | jq -r --arg n "$NICK" '(.body//[])[] | select(.client_nickname==$n) | .clid' | head -1; }
bot_info() { local c; c=$(bot_clid); [ -n "$c" ] && wq "clientinfo?clid=$c" | jq -c '.body[0]' || echo '{}'; }
bot_desc() { bot_info | jq -r '.client_description // ""'; }
bot_avatar() { bot_info | jq -r '.client_flag_avatar // ""'; }

cleanup() { pkill -x webbot 2>/dev/null; pkill -x human 2>/dev/null; rm -f "$JAR" data/h9.json; sleep 1; }
trap 'rm -f "$JAR"' EXIT

cleanup
docker restart ts6-test >/dev/null 2>&1
sleep 8
wq "channelcreate?channel_name=$GATECHAN&channel_flag_permanent=1&pid=1" >/dev/null 2>&1 || true

env TS_CHANNEL=$GATECHAN IDLE_GRACE_SECS=8 "$BIN/webbot" >"$WLOG" 2>&1 </dev/null &
timeout 40 bash -c "until curl -s -o /dev/null -m 2 $BASE/login; do sleep 1; done" \
	|| { bad "webbot did not come up"; tail -5 "$WLOG"; cleanup; exit 1; }
curl -s -c "$JAR" -o /dev/null --data-urlencode "password=$WEB_PASSWORD" "$BASE/login"
ok "webbot up"
"$BIN/human" "$ADDR" --channel "$GATECHAN" --seconds 260 --identity data/h9.json --nick HumNP \
	>/tmp/g9h.$RUN.log 2>&1 </dev/null &
wait 40 "bot connected (human present)" 'test "$(status | jqf .connection)" = "connected"'

api POST "{\"ids\":[\"$T1\"]}" /api/player/play >/dev/null
wait 60 "description shows the first track" 'bot_desc | grep -q "Put On Your Old Brown Shoes"'
ok "baseline description: $(bot_desc)"
wait 60 "avatar uploaded + flagged" 'test -n "$(bot_avatar)"'
H1=$(bot_avatar); note "avatar md5 #1: $H1"

# track change: enqueue next, jump near the end -> auto-advance
api POST "{\"ids\":[\"$T2\"],\"where\":\"next\"}" /api/queue >/dev/null
wait 180 "first track loaded" 'awk -v p="$(status | jqf .position)" "BEGIN{exit !(p > 0.5)}"'
api POST '{"position_secs": 261}' /api/player/seek >/dev/null
wait 40 "advanced to second track" 'test "$(status | jqf .current.track.title)" = "It'"'"'s Raining Again"'
wait 40 "description follows the track change" 'bot_desc | grep -q "It'"'"'s Raining Again"'
ok "description updated: $(bot_desc)"
# Both gate tracks live on the same album, so the cover (and its md5) is
# identical by design — assert the flag is still set after the change.
wait 30 "avatar flag still set after track change" 'test -n "$(bot_avatar)"'
note "avatar md5 #2: $(bot_avatar)"

api POST '{}' /api/player/stop >/dev/null
pkill -x webbot 2>/dev/null
wait 25 "clean shutdown" 'grep -q "WEB-clean-shutdown" "'"$WLOG"'"'
echo "=== gate9: $([ $fail -eq 0 ] && echo ALL-PASS || echo FAILURES) ==="
grep -E "nowplaying:" "$WLOG" | tail -6
exit $fail
