#!/usr/bin/env bash
# Phase 7 chat-command gate. Run inside the VM repo root: scripts/gate7.sh
# Drives a scripted chatter client through every command and asserts replies,
# then checks that chat commands landed in the same player as the web API.
set -uo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."
exec 9>/tmp/gate7.lock
flock -n 9 || { echo "another gate7 is running; aborting"; exit 1; }
set -a; source .env; set +a
KEYFILE=.ts-test-server/webquery.key
QURL=${TS_QUERY_URL:-http://127.0.0.1:10080}
GATECHAN=${TS_TEST_GATE_CHAN:-GateQ5}
NICK=${TS_NICKNAME:-TS6 Music Bot}
ADDR=${TS_HOST:-127.0.0.1}:${TS_PORT:-9987}
BASE="http://127.0.0.1:${WEB_BIND##*:}"
BIN=./target/release/examples
DL=./data
RUN=$$
CLOG=/tmp/g7chatter.$RUN.log
WLOG=/tmp/g7web.$RUN.log
JAR=/tmp/g7.$RUN.jar

fail=0
STAMP() { date -u +%H:%M:%S; }
ok()   { echo "$(STAMP) PASS: $*"; }
bad()  { echo "$(STAMP) FAIL: $*"; fail=1; }
note() { echo "$(STAMP) INFO: $*"; }

wait() { # wait <secs> <desc> '<cond>'
	local d=$1 desc=$2 cond=$3 end=$((SECONDS + $1))
	until eval "$cond"; do
		[ "$SECONDS" -lt "$end" ] || { bad "timeout(${d}s): $desc"; return 1; }
		sleep 1
	done
	ok "$desc"
}

wq() { curl -s -m 5 -H "x-api-key: $(cat "$KEYFILE")" "$QURL/1/$1"; }
bot_cid() { wq clientlist | jq -r --arg n "$NICK" '(.body//[])[] | select(.client_nickname==$n) | .cid' | head -1; }
cid_of() { wq channellist | jq -r --arg n "$1" '(.body//[])[] | select(.channel_name==$n) | .cid' | head -1; }

cleanup() { pkill -x webbot 2>/dev/null; pkill -x chatter 2>/dev/null; rm -f "$DL/c7.json" "$JAR"; sleep 1; }
trap 'rm -f "$JAR"' EXIT

cleanup
docker restart ts6-test >/dev/null 2>&1
sleep 8
for ch in Music "$GATECHAN"; do
	wq "channelcreate?channel_name=$ch&channel_flag_permanent=1&pid=1" >/dev/null 2>&1 || true
done

env RUST_LOG="info,ts6_music_bot=debug" TS_CHANNEL=$GATECHAN IDLE_GRACE_SECS=8 "$BIN/webbot" >"$WLOG" 2>&1 </dev/null &
if ! timeout 40 bash -c "until curl -s -o /dev/null -m 2 $BASE/login; do sleep 1; done"; then
	bad "webbot never listened"; tail -5 "$WLOG"; cleanup; exit 1
fi
ok "webbot up"

# Web session for the cross-check (same Player channel as chat).
curl -s -c "$JAR" -o /dev/null --data-urlencode "password=$WEB_PASSWORD" "$BASE/login"
apiq() { curl -s -b "$JAR" "$BASE$1"; }

# Scripted command sequence. The chatter waits for the bot, then sends each
# step and waits for one reply before the next (self-paced, no long sleeps).
"$BIN/chatter" "$ADDR" --channel "$GATECHAN" --seconds 15 \
	--identity "$DL/c7.json" --nick CmdTest --wait-bot "$NICK" \
	--say '!help' \
	--say '!search raining' \
	--say '!play 1' \
	--say '!pause' \
	--say '!np' \
	--say '!resume' \
	--say '!vol 40' \
	--say '!shuffle' \
	--say '!repeat one' \
	--say '!queue' \
	--say '!next' \
	--say '!prev' \
	--say '!stop' \
	--say '!clear' \
	--say '/move Music' \
	--say "pm:$NICK|!summon" \
	>"$CLOG" 2>&1 </dev/null &

wait 70 "chatter connects and sees the bot" 'grep -q "CHATTER bot-present" "'"$CLOG"'"'
chk() { wait 30 "reply: $1" 'grep -qF -- "'"$1"'" "'"$CLOG"'"'; }

chk '!play <q|n>'
chk '1) It'"'"'s Raining Again'
chk '▶ It'"'"'s Raining Again'
chk 'Paused.'
chk '['
chk 'Resumed.'
chk 'vol 40'
chk 'shuffle on'
chk 'repeat one'
chk 'Nothing queued'
chk 'Skipping.'
chk 'Back one.'
chk 'Stopped.'
chk 'Queue cleared.'
chk 'coming to you'

# Same Player channel as the web API: volume/repeat/shuffle survived the run.
wait 15 "web API sees chat-set volume" 'test "$(apiq /api/status | jq -r .volume)" = "40"'
wait 15 "web API sees shuffle on" 'test "$(apiq /api/status | jq -r .shuffle)" = "true"'
wait 15 "web API sees repeat one" 'test "$(apiq /api/status | jq -r .repeat)" = "one"'

# Summon: chatter moved to Music; bot must follow it there.
MID=$(cid_of Music)
wait 20 "chatter moved to Music" 'test "$(bot_cid)" != ""'
wait 25 "bot summoned to Music channel" 'test "$(bot_cid)" = "'"$MID"'"'

wait 30 "chatter finishes its script" 'grep -q "CHATTER left" "'"$CLOG"'"'

pkill -x webbot 2>/dev/null
wait 25 "clean shutdown" 'grep -q "WEB-clean-shutdown" "'"$WLOG"'"'

echo "=== gate7: $([ $fail -eq 0 ] && echo ALL-PASS || echo FAILURES) ==="
grep -E "CHAT |CHATTER" "$CLOG" | head -40
exit $fail
