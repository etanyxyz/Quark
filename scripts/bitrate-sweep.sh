#!/usr/bin/env bash
# Bitrate sweep against a disposable TS6 server with per-packet voice metrics.
# Runs INSIDE the Agent-Sandbox VM. Usage:
#   scripts/bitrate-sweep.sh up
#   scripts/bitrate-sweep.sh sweep 128000 160000 192000 256000 384000 510000
#   scripts/bitrate-sweep.sh down
set -euo pipefail
cd "$(dirname "$0")/.."
NAME=ts6-sweep
IMAGE=teamspeaksystems/teamspeak6-server:latest
VOICE=${SWEEP_VOICE_PORT:-9988}
QUERY=${SWEEP_QUERY_PORT:-10081}
METRICS=${SWEEP_METRICS_PORT:-9187}
DIR=.ts-sweep
KEYFILE=$DIR/webquery.key

wq() {
	local cmd="$1"; shift
	local qs=""
	for kv in "$@"; do qs="${qs}${qs:+&}${kv}"; done
	curl -s -m 5 -H "x-api-key: $(cat "$KEYFILE")" \
		"http://127.0.0.1:$QUERY/1/$cmd${qs:+?$qs}"
	echo
}

up() {
	mkdir -p "$DIR"
	[ -s "$KEYFILE" ] || { umask 077; openssl rand -hex 16 > "$KEYFILE"; }
	docker rm -f "$NAME" 2>/dev/null || true
	docker run -d --name "$NAME" \
		-p "$VOICE:9987/udp" \
		-p "$QUERY:10080/tcp" \
		-p "$METRICS:9187/tcp" \
		-e TSSERVER_LICENSE_ACCEPTED=accept \
		-e TSSERVER_QUERY_HTTP_ENABLED=1 \
		-e TSSERVER_QUERY_ADMIN_API_KEY="$(cat "$KEYFILE")" \
		-e TSSERVER_QUERY_HTTP_ALLOW_GUEST=0 \
		-e TSSERVER_METRICS_ENABLED=1 \
		-e TSSERVER_METRICS_VOICE=1 \
		-e TSSERVER_METRICS_IP=0.0.0.0 \
		-v ts6-sweep-data:/var/tsserver \
		"$IMAGE" >/dev/null
	for _ in $(seq 1 30); do
		curl -sf -m 2 "http://127.0.0.1:$QUERY/" -o /dev/null && break
		sleep 1
	done
	echo "server up (voice :$VOICE query :$QUERY metrics :$METRICS)"
	wq channelcreate channel_name=Music channel_flag_permanent=1 || true
}

sweep() {
	source ~/.cargo/env
	cargo build --release --example bitratesweep 2>&1 | tail -3
	for br in "$@"; do
		curl -s "http://127.0.0.1:$METRICS/metrics" > "$DIR/metrics-before.txt"
		echo "=== bitrate $br (CBR, $((br / 400)) B/frame) ==="
		./target/release/examples/bitratesweep "127.0.0.1:$VOICE" \
			--channel Music --seconds 10 --cbr --bitrate "$br" 2>&1 \
			| grep -vE "WARN|INFO" || true
		sleep 6
		curl -s "http://127.0.0.1:$METRICS/metrics" > "$DIR/metrics-after.txt"
		echo "--- voice drop/admission metric deltas ---"
		diff <(grep -E "voice_packets_dropped|admission|voice_queue" "$DIR/metrics-before.txt" || true) \
		     <(grep -E "voice_packets_dropped|admission|voice_queue" "$DIR/metrics-after.txt" || true) || true
		echo
	done
}

case "${1:-}" in
	up) up ;;
	down) docker rm -f "$NAME" 2>/dev/null && echo removed ;;
	sweep) shift; sweep "$@" ;;
	*) echo "usage: $0 {up|down|sweep <bps>...}" >&2; exit 2 ;;
esac
