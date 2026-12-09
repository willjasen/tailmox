#!/usr/bin/env bash

set -Eeuo pipefail

ROOT_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
TEST_TMP=$(mktemp -d)
trap 'rm -rf "$TEST_TMP"' EXIT

(
    cd "$ROOT_DIR"
    cargo build --quiet
)

TAILMOX_MONITOR_HOST=127.0.0.1 \
TAILMOX_MONITOR_PORT=18088 \
TAILMOX_MONITOR_CSRF_TOKEN=test-csrf \
    "$ROOT_DIR/target/debug/tailmox-monitor" >"$TEST_TMP/monitor.log" 2>&1 &
MONITOR_PID=$!
trap 'kill "$MONITOR_PID" 2>/dev/null || true; rm -rf "$TEST_TMP"' EXIT

for _ in $(seq 1 30); do
    if curl --silent --fail http://127.0.0.1:18088/health >/dev/null; then
        break
    fi
    sleep 0.1
done

[[ "$(curl --silent --fail http://127.0.0.1:18088/health)" == "ok" ]]
[[ "$(curl --silent --output /dev/null --write-out '%{http_code}' http://127.0.0.1:18088/api/security)" == "403" ]]
[[ "$(curl --silent --fail \
    -H 'Tailscale-User-Login: operator@example.com' \
    http://127.0.0.1:18088/api/security \
    | grep -F '"configured":false')" ]]
[[ "$(curl --silent --fail \
    -H 'CF-Ray: blocked' \
    -H 'Tailscale-User-Login: operator@example.com' \
    http://127.0.0.1:18088/api/security \
    -w '\n%{http_code}' | tail -n 1)" == "403" ]]

printf 'PASS: Rust private monitor serves health and enforces Tailscale and proxy boundaries\n'
