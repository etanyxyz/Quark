#!/usr/bin/env bash
# Phase 5 presence/supervisor gate. Run inside the VM repo root.
# Usage: scripts/gate5.sh {query|connected|backoff}
#
# Condition-driven: every step waits for its marker (with a deadline).
# Humans always self-leave on their timer — SIGKILL leaves a ghost the server
# counts for minutes. A fresh `docker restart` before each scenario clears
# ghosts, transient flood bans, and the wedged WebQuery listener at once.
# Never prints secrets: .env is sourced, key values are used but not echoed.
set -uo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."
set -a; source .env; set +a
KEYFILE=.ts-test-server/webquery.key
QURL=${TS_QUERY_URL:-http://127.0.0.1:10080}
NICK=${TS_NICKNAME:-Quark}
CHAN=${TS_CHANNEL:-Music}
ADDR=${TS_HOST:-127.0.0.1}:${TS_PORT:-9987}
BIN=./target/release/examples
DL=./data
GATECHAN=${TS_TEST_GATE_CHAN:-GateQ5}   # outsiders linger in Music; gate owns this one

fail=0
LOG=/dev/null
STAMP() { date -u +%H:%M:%S; }
ok()  { echo "$(STAMP) PASS: $*"; }
bad() { echo "$(STAMP) FAIL: $*"; fail=1; }
note(){ echo "$(STAMP) INFO: $*"; }

GATE_CID=""
q() { curl -s -m 5 -H "x-api-key: $(cat "$KEYFILE")" "$QURL/1/clientlist" | jq -r '(.body // [])[] | "\(.client_type)\t\(.cid)\t\(.client_nickname)"'; }
bot_present() { q | awk -F'\t' -v n="$NICK" '$1=="0" && $3==n {f=1} END{exit !f}'; }
gate_humans() { q | awk -F'\t' -v c="$GATE_CID" '$1=="0" && $2==c' | grep -c . || true; }
lastpkts() { # last reported voice-packet count of a human run
	local v
	v=$(grep -oE "voicepkts(_total)?=[0-9]+" "/tmp/g5h$1.log" 2>/dev/null | tail -1 | cut -d= -f2)
	echo "${v:-0}"
}

# wait <deadline_secs> <desc> '<shell test>'   (eval'd each second)
wait() {
	local d=$1 desc=$2 cond=$3 end=$((SECONDS + $1))
	until eval "$cond"; do
		[ "$SECONDS" -lt "$end" ] || { bad "timeout(${d}s): $desc"; return 1; }
		sleep 1
	done
	ok "$desc"
}

# IMP-27: last GATE-alive's track token / position in seconds. Duration's
# Debug form is a plain seconds float (pos=12.345), and GATE-alive only
# prints while connected, so the last line before an outage is the
# pre-outage state.
alive_track() { grep "GATE-alive" "$LOG" | tail -1 | sed -n 's/.*\(track="[^"]*"\).*/\1/p'; }
alive_pos() { grep "GATE-alive" "$LOG" | tail -1 | sed -n 's/.*pos=\([0-9][0-9.]*\).*/\1/p'; }

# resume_ok <lo> <hi>: after the LAST reconnect marker, some GATE-alive
# shows the pre-outage track ($pre_track) at a position within [lo, hi]
# seconds. Catches both failure classes: restart-from-zero (pos ~ 0) and
# queue-burn (different track / runaway pos). Only lines after the last
# "Connecting -> Connected" count, so pre-outage lines can't satisfy it.
resume_ok() {
	awk -v pre="$pre_track" -v lo="$1" -v hi="$2" '
		/GATE-conn Connecting -> Connected/ { last = NR }
		last && NR > last && /GATE-alive state=Playing/ && match($0, /track="[^"]*"/) {
			t = substr($0, RSTART, RLENGTH)
			if (t != pre) next
			if (match($0, /pos=[0-9][0-9.]*/)) {
				s = substr($0, RSTART + 4, RLENGTH - 4) + 0
				if (s >= lo && s <= hi) found = 1
			}
		}
		END { exit !found }' "$LOG"
}

# stays_down <secs> <desc>: bot must not start any reconnect in this window.
# Marker-based: a disconnected client lingers in WebQuery clientlist as a
# ghost row for minutes, so absence-from-list is not a usable down-signal.
stays_down() {
	local n0 n1 end
	n0=$(grep -c "GATE-conn Disconnected -> Connecting" "$LOG")
	end=$((SECONDS + $1))
	while [ "$SECONDS" -lt "$end" ]; do
		n1=$(grep -c "GATE-conn Disconnected -> Connecting" "$LOG")
		[ "$n1" -gt "$n0" ] && { bad "$2 (reconnect started)"; return 1; }
		sleep 2
	done
	ok "$2"
}

cleanup() { pkill -x livebot 2>/dev/null; pkill -x human 2>/dev/null; sleep 1; }

prestart_server() {
	docker restart ts6-test >/dev/null 2>&1
	local end=$((SECONDS + 90))
	while :; do
		if curl -s -m 5 -H "x-api-key: $(cat "$KEYFILE")" "$QURL/1/clientlist" \
			| jq -e '.body | type == "array"' >/dev/null 2>&1; then
			break
		fi
		[ "$SECONDS" -lt "$end" ] || { bad "webquery never came back after restart"; return 1; }
		sleep 2
	done
	# Dedicated gate channel (idempotent; the "error" on existing is fine).
	curl -s -m 5 -H "x-api-key: $(cat "$KEYFILE")" \
		"$QURL/1/channelcreate?channel_name=$GATECHAN&channel_flag_permanent=1&pid=1" \
		>/dev/null 2>&1 || true
	GATE_CID=$(curl -s -m 5 -H "x-api-key: $(cat "$KEYFILE")" "$QURL/1/channellist" \
		| jq -r --arg n "$GATECHAN" '(.body // [])[] | select(.channel_name==$n) | .cid' | head -1)
	[ -n "$GATE_CID" ] || { bad "gate channel $GATECHAN missing after restart"; return 1; }
	ok "server online, gate channel cid=$GATE_CID"
}

# human <name> <secs> [extra flags...]: background, self-leaving client.
# Nicks must be >= 3 chars (shorter gets ParameterInvalidSize).
human() {
	local n=$1 s=$2; shift 2
	$BIN/human "$ADDR" --channel "${GATECHAN:-$CHAN}" --seconds "$s" \
		--identity "$DL/h$n.json" --nick "Hum$n" "$@" >"/tmp/g5h$n.log" 2>&1 </dev/null &
	echo $! > "/tmp/g5h$n.pid"
}

# human_leave <name>: SIGTERM -> graceful protocol disconnect (no ghost)
human_leave() { [ -f "/tmp/g5h$1.pid" ] && kill "$(cat "/tmp/g5h$1.pid")" 2>/dev/null; }

scenario_query() {
	LOG=/tmp/g5q.log
	cleanup
	prestart_server || return
	human 1 900 --mute                           # silent audience
	env PREWARM=1 TS_CHANNEL=$GATECHAN IDLE_GRACE_SECS=8 RESUME_ON_RETURN=true $BIN/livebot 900 >"$LOG" 2>&1 </dev/null &
	wait 240 "livebot booted (tracks listed)"   'grep -q "GATE-tracks" '"$LOG"
	wait 240 "prewarm finished"                 'test $(grep -c GATE-prewarm '"$LOG"') -ge 2'
	wait 60  "presence poller sees muted human" 'test $(gate_humans) -ge 1 && ! bot_present'
	stays_down 30 "silent channel stays disconnected (muted-only audience)"
	! grep -q "GATE-presence want_up=true" "$LOG" \
		&& ok "no connect request while everyone is muted" \
		|| bad "bot wanted up for muted-only humans"

	human 2 900                                  # audible listener arrives
	wait 20  "human2 joined"                    'grep -q "HUMAN joined" /tmp/g5h2.log'
	wait 40  "audible human triggers want_up"   'grep -q "GATE-presence want_up=true" '"$LOG"
	wait 25  "bot connected for audible human"  'bot_present'
	wait 120 "audio advancing"                  'grep -qE "GATE-alive state=Playing pos=([1-9]|0\.[1-9])" '"$LOG"
	wait 60  "audible human receives voice"     '[ "$(lastpkts 2)" -gt 0 ]'

	# IMP-27: capture the pre-outage playback state (last GATE-alive
	# before the audience leaves). The resume assertions below compare
	# against it: same track, position within a few seconds of the
	# frozen point — the BUG-10 class (restart-from-zero / queue-burn)
	# fails one half or the other.
	local pre_track pre_pos lo hi
	pre_track=$(alive_track)
	pre_pos=$(alive_pos)
	lo=$(awk -v p="$pre_pos" 'BEGIN{printf "%.1f", p-3}')
	hi=$(awk -v p="$pre_pos" 'BEGIN{printf "%.1f", p+25}')
	[ -n "$pre_track" ] || bad "no GATE-alive track captured pre-outage"

	human_leave 2                                # graceful exit -> grace -> down
	wait 20  "human2 left cleanly"              'grep -q "HUMAN left" /tmp/g5h2.log'
	wait 70  "want_up=false after leave"        'grep -q "GATE-presence want_up=false" '"$LOG"
	wait 30  "bot disconnected after grace"     'grep "GATE-conn" '"$LOG"' | tail -1 | grep -q "Connected -> Disconnected"'
	wait 15  "queue intact after disconnect"    'grep -q "GATE-queue-intact len=2" '"$LOG"

	stays_down 40 "stays down for remaining muted human"

	# IMP-27: an audible listener returns — the bot must reconnect and
	# resume the SAME track in place. RESUME_ON_RETURN=true is forced so
	# the gate does not depend on the ambient .env.
	human 3 120
	wait 40  "returning human triggers want_up" 'grep "GATE-presence" "$LOG" | tail -1 | grep -q "want_up=true"'
	wait 30  "bot reconnected for returning human" 'bot_present'
	wait 90  "same track resumed in place"      "resume_ok $lo $hi"
	human_leave 3

	human_leave 1
	wait 20  "muted human left cleanly"         'grep -q "HUMAN left" /tmp/g5h1.log'

	pkill -x livebot 2>/dev/null
	wait 40 "clean shutdown (SIGTERM)"          'grep -q "GATE-clean-shutdown" '"$LOG"
	wait 10 "supervisor task joined"            'grep -q "GATE-supervisor-task-done ok=Ok(true)" '"$LOG"
}

scenario_connected() {
	LOG=/tmp/g5c.log
	cleanup
	prestart_server || return
	human 1 900                                  # audible audience before boot
	env PREWARM=1 TS_CHANNEL=$GATECHAN PRESENCE_MODE=connected IDLE_GRACE_SECS=4 $BIN/livebot 900 >"$LOG" 2>&1 </dev/null &
	wait 240 "livebot booted"                   'grep -q "GATE-tracks" '"$LOG"
	wait 240 "prewarm finished"                 'test $(grep -c GATE-prewarm '"$LOG"') -ge 2'
	wait 60  "connected without humans (mode)"  'bot_present'
	wait 200 "audio playing"                    'grep -qE "GATE-alive state=Playing pos=([1-9]|0\.[1-9])" '"$LOG"
	wait 60  "listener receives voice"          '[ "$(lastpkts 1)" -gt 0 ]'

	# graceful early exit -> 4 s grace -> auto-pause, link stays up
	human_leave 1
	wait 20  "human1 left cleanly"              'grep -q "HUMAN left" /tmp/g5h1.log'
	wait 90  "auto-paused when emptied"         'grep -q "GATE-autopaused" '"$LOG"
	bot_present && ok "connection kept through pause" || bad "dropped connection in connected mode"
	! grep -q "GATE-conn Connected -> Disconnected" "$LOG" \
		&& ok "queue kept, link up while paused" \
		|| bad "link dropped despite connected mode"

	human 2 900
	wait 20  "human2 in channel"                'grep -q "HUMAN joined" /tmp/g5h2.log'
	wait 40  "resumed on return"                'grep -q "GATE-resumed" '"$LOG"
	wait 40  "position advances after resume"   'tail -30 '"$LOG"' | grep -qE "GATE-alive state=Playing pos=([1-9]|0\.[1-9])"'
	wait 60  "returning listener receives voice" '[ "$(lastpkts 2)" -gt 0 ]'

	# second cycle: leave -> pause again (edge-triggered markers refire)
	human_leave 2
	wait 90  "auto-paused again (2nd cycle)"    'test $(grep -c "GATE-autopaused" '"$LOG"') -ge 2'

	pkill -x livebot 2>/dev/null
	wait 40 "clean shutdown (SIGTERM)"          'grep -q "GATE-clean-shutdown" '"$LOG"
}

scenario_backoff() {
	LOG=/tmp/g5b.log
	cleanup
	prestart_server || return
	human 1 400
	env PREWARM=1 TS_CHANNEL=$GATECHAN PRESENCE_MODE=connected IDLE_GRACE_SECS=60 RESUME_ON_RETURN=true $BIN/livebot 900 >"$LOG" 2>&1 </dev/null &
	wait 240 "livebot booted"                   'grep -q "GATE-tracks" '"$LOG"
	wait 60  "bot up before outage"             'bot_present'
	wait 200 "audio flowing before outage"      'grep -qE "GATE-alive state=Playing pos=([1-9]|0\.[1-9])" '"$LOG"
	# IMP-27: capture the pre-outage track/pos — a skipped-to/changed
	# track across an outage is the BUG-10 class this scenario guards.
	local pre_track pre_pos lo hi
	pre_track=$(alive_track)
	pre_pos=$(alive_pos)
	lo=$(awk -v p="$pre_pos" 'BEGIN{printf "%.1f", p-3}')
	hi=$(awk -v p="$pre_pos" 'BEGIN{printf "%.1f", p+25}')
	[ -n "$pre_track" ] || bad "no GATE-alive track captured pre-outage"
	docker stop ts6-test >/dev/null && note "server stopped at t+${SECONDS}s"
	wait 25  "bot notices outage"               'grep -q "GATE-conn Connected -> Disconnected" '"$LOG"
	wait 50  "backoff escalated (>=4s retries)" 'grep -qE "retry in (4s|8s|16s|32s)" '"$LOG"
	docker start ts6-test >/dev/null && note "server started at t+${SECONDS}s"
	# tail -8 would miss the marker (GATE-alive lines stream every ~4 s):
	# test the LAST conn edge in the whole log plus list visibility.
	wait 150 "reconnected after outage"         'bot_present && grep "GATE-conn" '"$LOG"' | tail -1 | grep -q "Connecting -> Connected"'
	wait 15  "queue intact after outage"        'grep -q "GATE-queue-intact len=2" '"$LOG"
	# IMP-27: the same track (not a restart/queue-burn) must come back,
	# at a position near the frozen point — the outage pauses without
	# flushing (#1/#10), so the position survives.
	wait 90  "same track resumed in place"      "resume_ok $lo $hi"
	local p0; p0=$(lastpkts 1)
	wait 60  "voice flows again after outage"   '[ "$(lastpkts 1)" -gt '"$p0"' ]'
	pkill -x livebot 2>/dev/null
	wait 40 "clean shutdown (SIGTERM)"          'grep -q "GATE-clean-shutdown" '"$LOG"
}

case "${1:-query}" in
	query)     scenario_query ;;
	connected) scenario_connected ;;
	backoff)   scenario_backoff ;;
	*) echo "usage: $0 {query|connected|backoff}" >&2; exit 2 ;;
esac

echo "=== gate5 $1: $([ $fail -eq 0 ] && echo ALL-PASS || echo FAILURES) ==="
grep -E "GATE-(conn|queue-intact|autopauses?d|resumed|presence|play-sent|clean|supervisor)" "$LOG" 2>/dev/null | tail -16
exit $fail
