#!/usr/bin/env bash

set -u

TEST_ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
TEST_LOG_DIR=$(mktemp -d)
trap 'rm -rf "$TEST_LOG_DIR"' EXIT

export TAILMOX_LIBRARY_MODE=true
export TAILMOX_LOG_DIR="$TEST_LOG_DIR"

source "$TEST_ROOT/tailmox.sh"

PING_TARGETS_FILE="$TEST_LOG_DIR/ping-targets"
PING_ARGS_FILE="$TEST_LOG_DIR/ping-args"
TAILSCALE_PING_TARGETS_FILE="$TEST_LOG_DIR/tailscale-ping-targets"
TAILSCALE_PING_ARGS_FILE="$TEST_LOG_DIR/tailscale-ping-args"
FAIL_PING_TARGET=""
FAIL_TAILSCALE_PING_TARGET=""
FAIL_TAILSCALE_PING_COUNT=5
WARMUP_TARGET=""
RELAY_TARGET=""
CONFIRM_OVERRIDE_RESULT=1

function confirm_icmp_warning_override() {
    return "$CONFIRM_OVERRIDE_RESULT"
}

function timeout() {
    shift 2
    "$@"
}

function ping() {
    local target="${!#}"

    printf '%s\n' "$target" >> "$PING_TARGETS_FILE"
    printf '%s\n' "$*" >> "$PING_ARGS_FILE"
    sleep 1

    if [[ "$target" == "$FAIL_PING_TARGET" ]]; then
        printf '15 packets transmitted, 0 received, 100%% packet loss, time 5000ms\n'
        return 1
    fi

    printf '15 packets transmitted, 15 received, 0%% packet loss, time 5000ms\n'
    printf 'rtt min/avg/max/mdev = 1.000/2.000/3.000/0.100 ms\n'
    return 0
}

function tailscale() {
    local target="${!#}"
    local call_count_file
    local call_count=0

    if [[ "$1" != "ping" ]]; then
        printf 'Unexpected mocked tailscale command: %s\n' "$*" >&2
        return 1
    fi

    printf '%s\n' "$target" >> "$TAILSCALE_PING_TARGETS_FILE"
    printf '%s\n' "$*" >> "$TAILSCALE_PING_ARGS_FILE"

    if [[ "$*" == *'--c 10 --timeout=1s'* ]]; then
        [[ "$target" != "$WARMUP_TARGET" ]] || printf 'ready\n' > "$TEST_LOG_DIR/warmup-${target}"
        return 0
    fi
    if [[ "$target" == "$WARMUP_TARGET" && ! -f "$TEST_LOG_DIR/warmup-${target}" ]]; then
        return 1
    fi
    if [[ "$target" == "$RELAY_TARGET" ]]; then
        printf 'pong from %s via DERP(lhr) in 27ms\n' "$target"
        return 0
    fi

    if [[ "$target" == "$FAIL_TAILSCALE_PING_TARGET" ]]; then
        call_count_file="$TEST_LOG_DIR/tailscale-call-${target}"
        if [[ -f "$call_count_file" ]]; then
            call_count=$(<"$call_count_file")
        fi
        call_count=$((call_count + 1))
        printf '%s\n' "$call_count" >"$call_count_file"
        if [[ "$call_count" -le "$FAIL_TAILSCALE_PING_COUNT" ]]; then
            printf 'no pong received\n'
            return 1
        fi
    fi

    printf 'pong from %s via 192.0.2.1:41641 in 2ms\n' "$target"
    return 0
}

OTHER_PEERS='[
  {
    "hostname": "pve1",
    "dnsName": "pve1.example.ts.net.",
    "ip": "100.64.0.1",
    "online": true
  },
  {
    "hostname": "pve2",
    "dnsName": "pve2.example.ts.net.",
    "ip": "100.64.0.2",
    "online": true
  },
  {
    "hostname": "pve3",
    "dnsName": "pve3.example.ts.net.",
    "ip": "100.64.0.3",
    "online": true
  }
]'

START_TIME=$(date +%s)
if ! FIRST_CHECK_OUTPUT=$(ensure_ping_reachability 2>&1); then
    printf 'FAIL: parallel DNS ping check returned failure\n'
    exit 1
fi
ELAPSED_TIME=$(($(date +%s) - START_TIME))

if [[ "$ELAPSED_TIME" -gt 4 ]]; then
    printf 'FAIL: peer connectivity checks did not run in parallel (%ss elapsed)\n' "$ELAPSED_TIME"
    exit 1
fi

sort "$PING_TARGETS_FILE" > "$TEST_LOG_DIR/actual-targets"
printf '%s\n' \
    "pve1.example.ts.net" \
    "pve1.example.ts.net" \
    "pve2.example.ts.net" \
    "pve2.example.ts.net" \
    "pve3.example.ts.net" \
    "pve3.example.ts.net" \
    > "$TEST_LOG_DIR/expected-targets"

if ! diff -u "$TEST_LOG_DIR/expected-targets" "$TEST_LOG_DIR/actual-targets"; then
    printf 'FAIL: peer pings did not use every Tailscale DNS name\n'
    exit 1
fi

if [[ "$(grep -c -- '-c 15 -i 0.357142857 -W 0.05 -w 6' "$PING_ARGS_FILE")" -ne 6 ]]; then
    printf 'FAIL: peer pings did not use the five-second sampling options\n'
    exit 1
fi

if [[ "$(grep -c -- '-s 56 ' "$PING_ARGS_FILE")" -ne 3 ]] \
    || [[ "$(grep -c -- '-s 1272 ' "$PING_ARGS_FILE")" -ne 3 ]]; then
    printf 'FAIL: peer pings did not test 64-byte and 1280-byte ICMP packets\n'
    exit 1
fi

sort "$TAILSCALE_PING_TARGETS_FILE" > "$TEST_LOG_DIR/actual-tailscale-targets"
for peer in pve1 pve2 pve3; do
    for ((attempt = 0; attempt < 6; attempt++)); do
        printf '%s.example.ts.net\n' "$peer"
    done
done > "$TEST_LOG_DIR/expected-tailscale-targets"

if ! diff -u "$TEST_LOG_DIR/expected-tailscale-targets" "$TEST_LOG_DIR/actual-tailscale-targets"; then
    printf 'FAIL: Tailscale path checks did not use every Tailscale DNS name\n'
    exit 1
fi

if [[ "$(grep -c -- '^ping --c 1 --timeout=200ms ' "$TAILSCALE_PING_ARGS_FILE")" -ne 15 ]]; then
    printf 'FAIL: Tailscale path checks did not run five bounded DISCO pings per peer\n'
    exit 1
fi
if [[ "$(grep -c -- '^ping --c 10 --timeout=1s ' "$TAILSCALE_PING_ARGS_FILE")" -ne 3 ]]; then
    printf 'FAIL: Tailscale paths were not warmed up before sampling\n'
    exit 1
fi

for peer in pve1 pve2 pve3; do
    printf -v expected_peer_line '%b' \
        "${BLUE} - $peer ($peer.example.ts.net)${RESET}"
    if [[ "$(printf '%s\n' "$FIRST_CHECK_OUTPUT" | grep -Fxc -- "$expected_peer_line")" -ne 1 ]]; then
        printf 'FAIL: peer heading for %s was not printed once\n' "$peer"
        exit 1
    fi

done

printf -v expected_tailscale_line '%b' \
    "${GREEN}   - Tailscale path: 5 of 5 Tailscale pings succeeded (80% required; direct paths only).${RESET}"
if [[ "$(printf '%s\n' "$FIRST_CHECK_OUTPUT" | grep -Fxc -- "$expected_tailscale_line")" -ne 3 ]]; then
    printf 'FAIL: successful Tailscale path results were not reported accurately\n'
    exit 1
fi

printf -v expected_small_icmp_line '%b' \
    "${GREEN}   - 64-byte ICMP: average latency 2.000 ms; maximum latency 3.000 ms; 15 of 15 replies arrived within 50 ms; 0% packet loss.${RESET}"
printf -v expected_large_icmp_line '%b' \
    "${GREEN}   - 1280-byte ICMP: average latency 2.000 ms; maximum latency 3.000 ms; 15 of 15 replies arrived within 50 ms; 0% packet loss.${RESET}"
if [[ "$(printf '%s\n' "$FIRST_CHECK_OUTPUT" | grep -Fxc -- "$expected_small_icmp_line")" -ne 3 ]] \
    || [[ "$(printf '%s\n' "$FIRST_CHECK_OUTPUT" | grep -Fxc -- "$expected_large_icmp_line")" -ne 3 ]]; then
    printf 'FAIL: ICMP results were not nested beneath peer headings\n'
    exit 1
fi

TAILMOX_MONITOR_OUTPUT=true
MONITOR_OUTPUT=$(ensure_ping_reachability "$OTHER_PEERS" "all other Tailmox peers" false)
if [[ "$(printf '%s\n' "$MONITOR_OUTPUT" | grep -c '^__TAILMOX_MONITOR_ICMP__')" -ne 6 ]] ||
    [[ "$(printf '%s\n' "$MONITOR_OUTPUT" | grep -c $'\t64\tpassed\t15\t15\t2.000\t3.000\tunknown$')" -ne 3 ]] ||
    [[ "$(printf '%s\n' "$MONITOR_OUTPUT" | grep -c $'\t1280\tpassed\t15\t15\t2.000\t3.000\tunknown$')" -ne 3 ]]; then
    printf 'FAIL: monitor output did not include structured ICMP samples\n'
    exit 1
fi
unset TAILMOX_MONITOR_OUTPUT

printf 'PASS: all peers use Tailscale path checks and both ICMP packet sizes in parallel\n'

: > "$PING_TARGETS_FILE"
: > "$TAILSCALE_PING_TARGETS_FILE"
FAIL_TAILSCALE_PING_TARGET="pve2.example.ts.net"
FAIL_TAILSCALE_PING_COUNT=1

if ! ensure_ping_reachability >/dev/null 2>&1; then
    printf 'FAIL: 4 of 5 successful Tailscale pings did not meet the 80%% threshold\n'
    exit 1
fi

printf 'PASS: 80%% Tailscale ping success meets the path threshold\n'

: > "$TEST_LOG_DIR/tailscale-call-pve2.example.ts.net"
FAIL_TAILSCALE_PING_COUNT=2

if ensure_ping_reachability >/dev/null 2>&1; then
    printf 'FAIL: 3 of 5 successful Tailscale pings met the 80%% threshold\n'
    exit 1
fi

if [[ "$(wc -l < "$PING_TARGETS_FILE" | tr -d ' ')" -ne 12 ]] \
    || [[ "$(wc -l < "$TAILSCALE_PING_TARGETS_FILE" | tr -d ' ')" -ne 36 ]]; then
    printf 'FAIL: a failed Tailscale path check prevented other parallel checks from running\n'
    exit 1
fi

printf 'PASS: less than 80%% Tailscale ping success blocks progress after all parallel checks run\n'

FAIL_TAILSCALE_PING_TARGET=""
WARMUP_TARGET="pve2.example.ts.net"
if ! ensure_ping_reachability >/dev/null 2>&1; then
    printf 'FAIL: a path requiring warmup did not pass after becoming direct\n'
    exit 1
fi
WARMUP_TARGET=""
RELAY_TARGET="pve2.example.ts.net"
if ensure_ping_reachability >/dev/null 2>&1; then
    printf 'FAIL: relayed pings were accepted as a direct path\n'
    exit 1
fi
RELAY_TARGET=""
printf 'PASS: warmup precedes sampling and relayed paths fail closed\n'

: > "$PING_TARGETS_FILE"
FAIL_TAILSCALE_PING_TARGET=""
FAIL_PING_TARGET="pve2.example.ts.net"

if ensure_ping_reachability >/dev/null 2>&1; then
    printf 'FAIL: a missing 50 ms reply proceeded without confirmation\n'
    exit 1
fi

if [[ "$(wc -l < "$PING_TARGETS_FILE" | tr -d ' ')" -ne 6 ]]; then
    printf 'FAIL: an unreachable peer prevented other parallel probes from running\n'
    exit 1
fi

printf 'PASS: a missing 50 ms reply blocks progress after all parallel probes run\n'

if ! ensure_ping_reachability "$OTHER_PEERS" "all other Tailmox peers" false >/dev/null 2>&1; then
    printf 'FAIL: read-only ICMP warning proceeded only with confirmation\n'
    exit 1
fi

printf 'PASS: read-only ICMP warnings do not require confirmation\n'

CONFIRM_OVERRIDE_RESULT=0

if ! ensure_ping_reachability >/dev/null 2>&1; then
    printf 'FAIL: explicit confirmation did not override the ICMP warning\n'
    exit 1
fi

printf 'PASS: explicit confirmation overrides the ICMP warning\n'
