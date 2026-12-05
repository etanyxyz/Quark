#!/usr/bin/env bash
# Disposable TeamSpeak 6 test server for TS6-Music-Bot development.
# Runs the official TS6 Docker image with WebQuery enabled and a fixed API key.
# Usage: ts-test-server.sh {up|down|status|reset}
#
# Config values (WEBQUERY_API_KEY etc.) are written to ./.ts-test-server/ on
# first start; never commit that directory.
set -euo pipefail

NAME=ts6-test
VOL=ts6-test-data
DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)/.ts-test-server"
IMAGE=teamspeaksystems/teamspeak6-server:latest
VOICE_PORT=${TS_TEST_VOICE_PORT:-9987}
QUERY_PORT=${TS_TEST_QUERY_PORT:-10080}

keyfile() { echo "$DIR/webquery.key"; }

up() {
	mkdir -p "$DIR"
	if [ ! -s "$(keyfile)" ]; then
		umask 077
		openssl rand -hex 16 > "$(keyfile)"
		echo "generated WebQuery API key -> $(keyfile)"
	fi
	docker rm -f "$NAME" 2>/dev/null || true
	docker run -d --name "$NAME" \
		-p "$VOICE_PORT:9987/udp" \
		-p "$VOICE_PORT:9987/tcp" \
		-p "$QUERY_PORT:10080/tcp" \
		-p 30033:30033/tcp \
		-e TSSERVER_LICENSE_ACCEPTED=accept \
		-e TSSERVER_QUERY_HTTP_ENABLED=1 \
		-e TSSERVER_QUERY_ADMIN_API_KEY="$(cat "$(keyfile)")" \
		-e TSSERVER_QUERY_HTTP_ALLOW_GUEST=0 \
		-v "$VOL:/var/tsserver" \
		"$IMAGE" >/dev/null
	echo "server container started (voice :$VOICE_PORT, webquery :$QUERY_PORT)"
	wait_ready
}

wait_ready() {
	for _ in $(seq 1 30); do
		if curl -sf -m 2 "http://127.0.0.1:$QUERY_PORT/" -o /dev/null \
			|| nc -z -w1 127.0.0.1 "$QUERY_PORT" 2>/dev/null; then
			echo "web query is up"
			return 0
		fi
		sleep 1
	done
	echo "ERROR: server not ready after 30s" >&2
	docker logs --tail 20 "$NAME" >&2 || true
	return 1
}

down() {
	docker rm -f "$NAME" 2>/dev/null && echo "server removed" || echo "no server running"
}

status() {
	docker ps --filter "name=$NAME" --format '{{.Names}} {{.Status}}'
	docker logs --tail 5 "$NAME" 2>/dev/null | sed 's/\[API key.*\]//' || true
}

reset() {
	down
	docker volume rm "$VOL" 2>/dev/null || true
	rm -rf "$DIR"
	echo "data wiped"
}

# Small WebQuery GET helper: wq <cmd> [key=value ...]
wq() {
	local cmd="$1"
	shift
	local qs=""
	for kv in "$@"; do qs="${qs}${qs:+&}${kv}"; done
	curl -s -m 5 -H "x-api-key: $(cat "$(keyfile)")" \
		"http://127.0.0.1:$QUERY_PORT/1/$cmd${qs:+?$qs}"
	echo
}

# Create the permanent "Music" channel (idempotent-ish: fails if it exists).
channel() {
	wq channelcreate channel_name=Music channel_flag_permanent=1
}

# Grant the Server Admin voice group to client database ids, or to every
# currently connected voice client with `admin all`. Voice clients in the
# default docker setup get the Guest group, which lacks chat rights.
admin() {
	local sgid="${TS_TEST_ADMIN_SGID:-6}"
	local ids
	if [ "${1:-all}" = all ]; then
		ids=$(wq clientlist | jq -r '.body[] | select(.client_type=="0") | .client_database_id' | sort -u)
	else
		ids="$*"
	fi
	[ -z "$ids" ] && { echo "no client database ids found" >&2; return 1; }
	local id
	for id in $ids; do
		echo -n "cldbid=$id: "
		wq servergroupaddclient "sgid=$sgid" "cldbid=$id"
	done
	echo "note: clients must reconnect for the new group to take effect"
}

case "${1:-up}" in
	up) up ;;
	down) down ;;
	status) status ;;
	reset) reset ;;
	channel) channel ;;
	admin)
		shift
		admin "$@"
		;;
	*) echo "usage: $0 {up|down|status|reset|channel|admin [cldbid|all]}" >&2; exit 2 ;;
esac
