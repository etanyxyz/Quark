#!/usr/bin/env bash
# Phase 10 soak: 1 h continuous playback with queue ops + a TS restart.
# Samples RSS/CPU/underruns once a minute; prints a verdict at the end.
# Usage: scripts/soak10.sh [minutes]   (default 60)
set -uo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."
exec 9>/tmp/soak10.lock
flock -n 9 || { echo "soak already running"; exit 1; }
set -a; source .env; set +a
MINS=${1:-60}
GATECHAN=${TS_TEST_GATE_CHAN:-GateQ5}
BASE="http://127.0.0.1:${WEB_BIND##*:}"
BIN=./target/release/examples
RUN=$$
SLOG=/tmp/soak.$RUN.log
CSV=/tmp/soak.$RUN.csv
JAR=/tmp/soak.$RUN.jar
KEYFILE=.ts-test-server/webquery.key
QURL=${TS_QUERY_URL:-http://127.0.0.1:10080}
T1=e7cb6af9a61a217f7bb656c761ebf9ea
T2=15da727495a325356cb5c60bbf22bfc1

pkill -x webbot 2>/dev/null
pkill -x human 2>/dev/null
for i in $(seq 1 15); do pgrep -x webbot >/dev/null || break; sleep 1; done
rm -f "$JAR" data/state.json

docker restart ts6-test >/dev/null 2>&1 || true
sleep 8
curl -s -m 5 -H "x-api-key: $(cat "$KEYFILE")" \
	"$QURL/1/channelcreate?channel_name=$GATECHAN&channel_flag_permanent=1&pid=1" >/dev/null 2>&1 || true

# cold-start timing: exec -> web answers
T0=$(date +%s%N)
env TS_CHANNEL=$GATECHAN IDLE_GRACE_SECS=8 "$BIN/webbot" >"$SLOG" 2>&1 </dev/null &
until curl -s -o /dev/null -m 1 "$BASE/login"; do sleep 0.05; done
T1N=$(date +%s%N)
echo "cold_start_ms=$(( (T1N - T0) / 1000000 ))" | tee "$CSV"
PID=$(pgrep -x webbot | head -1)
curl -s -c "$JAR" -o /dev/null --data-urlencode "password=$WEB_PASSWORD" "$BASE/login"
api() { curl -s -m 20 -b "$JAR" ${1:+-X "$1"} ${2:+-H "Content-Type: application/json" -d "$2"} "$BASE${3:-/api/status}"; }

api POST '{}' /api/bot/connect >/dev/null
api POST "{\"ids\":[\"$T1\"]}" /api/player/play >/dev/null
api POST "{\"ids\":[\"$T2\"],\"where\":\"end\"}" /api/queue >/dev/null
api POST '{"repeat":"all"}' /api/player/mode >/dev/null
sleep 8

P1=$((MINS / 3)); P2=$((MINS * 2 / 3))
echo "t_s,rss_kb,cpu_pct,frames,underruns,pos,state" >>"$CSV"
read_cpu() { awk '{print $14+$15}' "/proc/$PID/stat"; }
PC=$(read_cpu); PT=$(date +%s)
for i in $(seq 1 "$MINS"); do
	sleep 60
	S=$(api GET '' /api/status)
	NC=$(read_cpu); NT=$(date +%s)
	RSS=$(awk '/VmRSS/{print $2}' "/proc/$PID/status")
	CPU=$(awk -v a="$PC" -v b="$NC" -v t="$PT" -v n="$NT" 'BEGIN{printf "%.2f", (b-a)/100/(n-t)*100}')
	PC=$NC; PT=$NT
	FR=$(echo "$S" | jq -r '.audio.frames_sent // 0')
	UR=$(echo "$S" | jq -r '.audio.underrun_frames // 0')
	POS=$(echo "$S" | jq -r '.position // 0')
	ST=$(echo "$S" | jq -r '.state')
	echo "$i,$RSS,$CPU,$FR,$UR,$POS,$ST" >>"$CSV"
	# perturbations: a TS restart at minute 20, a queue op at minute 40
	if [ "$i" = "$P1" ]; then
		echo "minute $i: TS server restart" >>"$CSV"
		docker restart ts6-test >/dev/null 2>&1
		sleep 10
		curl -s -m 5 -H "x-api-key: $(cat "$KEYFILE")" \
			"$QURL/1/channelcreate?channel_name=$GATECHAN&channel_flag_permanent=1&pid=1" >/dev/null 2>&1 || true
	fi
	if [ "$i" = "$P2" ]; then
		echo "minute $i: queue ops" >>"$CSV"
		api POST "{\"ids\":[\"$T2\"],\"where\":\"next\"}" /api/queue >/dev/null
		api DELETE '' /api/queue/2 >/dev/null
	fi
done

api POST '{}' /api/player/stop >/dev/null
pkill -x webbot 2>/dev/null
for i in $(seq 1 15); do grep -q "WEB-clean-shutdown" "$SLOG" && break; sleep 1; done

FIRST_RSS=$(awk -F, '$1==1 {print $2}' "$CSV")
LAST_RSS=$(awk -F, 'NF>=7 && $1 ~ /^[0-9]+$/ {r=$2} END{print r}' "$CSV")
MAX_CPU=$(awk -F, 'NF>=7 && $1 ~ /^[0-9]+$/ {if($3>m)m=$3} END{printf "%.2f", m}' "$CSV")
MAX_UR=$(awk -F, 'NF>=7 && $1 ~ /^[0-9]+$/ {if($5>m)m=$5} END{print m}' "$CSV")
FINAL_UR=$(awk -F, 'NF>=7 && $1 ~ /^[0-9]+$/ {u=$5} END{print u}' "$CSV")
echo "=== soak verdict ==="
echo "rss_first_kb=$FIRST_RSS rss_last_kb=$LAST_RSS max_cpu_pct=$MAX_CPU underruns_total=$FINAL_UR"
grep -c "WEB-clean-shutdown" "$SLOG" >/dev/null && echo "clean_shutdown=yes" || echo "clean_shutdown=NO"
awk -v a="$FIRST_RSS" -v b="$LAST_RSS" 'BEGIN{exit !(b < a*1.5 + 4096)}' \
	&& echo "rss_growth=OK" || echo "rss_growth=HIGH"
awk -v u="$FINAL_UR" 'BEGIN{exit !(u < 50)}' && echo "glitches=OK" || echo "glitches=CHECK"
echo "csv=$CSV log=$SLOG"
