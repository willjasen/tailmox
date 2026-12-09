#!/usr/bin/env bash

set -Eeuo pipefail

ROOT_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
TEST_TMP=$(mktemp -d)
MONITOR_PID=""
INFLUX_PID=""
cleanup() {
    [[ -z "$MONITOR_PID" ]] || kill "$MONITOR_PID" 2>/dev/null || true
    [[ -z "$INFLUX_PID" ]] || kill "$INFLUX_PID" 2>/dev/null || true
    rm -rf "$TEST_TMP"
}
trap cleanup EXIT
MOCK_BIN="$TEST_TMP/bin"
mkdir -p "$MOCK_BIN"

cat > "$MOCK_BIN/hostname" <<'MOCK'
#!/usr/bin/env sh
printf 'node-a\n'
MOCK
cat > "$MOCK_BIN/systemctl" <<'MOCK'
#!/usr/bin/env sh
case "$1:$2" in
    is-active:corosync|is-active:pve-cluster) printf 'active\n' ;;
    is-enabled:corosync) printf 'enabled\n' ;;
    *) exit 1 ;;
esac
MOCK
cat > "$MOCK_BIN/pvecm" <<'MOCK'
#!/usr/bin/env sh
cat <<'EOF'
Name: node-a
Config Version: 1
Transport: knet
Secure auth: on
Quorate: Yes
Expected votes: 2
Total votes: 2
EOF
MOCK
cat > "$MOCK_BIN/corosync-quorumtool" <<'MOCK'
#!/usr/bin/env sh
printf 'Nodeid Votes Name\n1 1 node-a (local)\n2 1 node-b\n'
MOCK
cat > "$MOCK_BIN/corosync-cmapctl" <<'MOCK'
#!/usr/bin/env sh
case "$1" in
    -m)
        printf 'stats.knet.node2.link1.latency_ave (u64) = 2.5\n'
        printf 'stats.knet.node2.link1.tx_data_packets (u64) = 10\n'
        ;;
    nodelist)
        printf 'nodelist.node.0.nodeid (u32) = 1\n'
        printf 'nodelist.node.0.name (str) = node-a\n'
        printf 'nodelist.node.0.ring0_addr (str) = 127.0.0.1\n'
        printf 'nodelist.node.0.quorum_votes (u32) = 1\n'
        printf 'nodelist.node.1.nodeid (u32) = 2\n'
        printf 'nodelist.node.1.name (str) = node-b\n'
        printf 'nodelist.node.1.ring0_addr (str) = 127.0.0.2\n'
        printf 'nodelist.node.1.quorum_votes (u32) = 1\n'
        ;;
    runtime.members)
        printf 'runtime.members.1.status (str) = joined\n'
        printf 'runtime.members.1.ip (str) = r(0) ip(127.0.0.1)\n'
        printf 'runtime.members.1.join_count (u32) = 1\n'
        printf 'runtime.members.1.config_version (u32) = 1\n'
        printf 'runtime.members.2.status (str) = joined\n'
        printf 'runtime.members.2.ip (str) = r(0) ip(127.0.0.2)\n'
        printf 'runtime.members.2.join_count (u32) = 1\n'
        printf 'runtime.members.2.config_version (u32) = 1\n'
        ;;
    runtime.config.totem.knet_mtu)
        printf 'runtime.config.totem.knet_mtu (u32) = 1450\n'
        ;;
    *) exit 1 ;;
esac
MOCK
cat > "$MOCK_BIN/tailscale" <<'MOCK'
#!/usr/bin/env sh
if [ "$1" = ip ]; then
    printf '127.0.0.1\n'
else
    printf '{"BackendState":"Running","Self":{"DNSName":"node-a.example.ts.net"},"Peer":{"peer":{"HostName":"node-b","TailscaleIPs":["127.0.0.2"]}}}\n'
fi
MOCK
cat > "$MOCK_BIN/ping" <<'MOCK'
#!/usr/bin/env sh
printf '8 packets transmitted, 8 received, 0%% packet loss\n'
printf 'rtt min/avg/max/mdev = 1.0/2.0/3.0/0.5 ms\n'
MOCK
cat > "$MOCK_BIN/git" <<'MOCK'
#!/usr/bin/env sh
case "$*" in
    'fetch --quiet') exit 0 ;;
    'rev-parse HEAD') printf 'local-sha\n' ;;
    'rev-parse @{u}') printf 'remote-sha\n' ;;
    *) exit 1 ;;
esac
MOCK
cat > "$MOCK_BIN/journalctl" <<'MOCK'
#!/usr/bin/env sh
printf 'corosync is healthy\n'
MOCK
cat > "$MOCK_BIN/ip" <<'MOCK'
#!/usr/bin/env sh
cat <<'EOF'
[{"ifname":"eth0","addr_info":[{"family":"inet","local":"192.168.10.4","prefixlen":24}]},{"ifname":"tailscale0","addr_info":[{"family":"inet","local":"100.64.0.1","prefixlen":10}]}]
EOF
MOCK
cat > "$MOCK_BIN/curl" <<'MOCK'
#!/usr/bin/env sh
printf '%s\n' "$*" >> "$CURL_ARGV_LOG"
exec "$TAILMOX_TEST_REAL_CURL" "$@"
MOCK
cat > "$TEST_TMP/influx-mock.py" <<'MOCK'
import csv
import io
import os
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


class Handler(BaseHTTPRequestHandler):
    def log_message(self, _format, *_args):
        pass

    def reply(self, status, body=b"", content_type="application/json"):
        self.send_response(status)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        if self.path == "/health":
            if self.headers.get("Authorization"):
                self.reply(401)
                return
            try:
                with open(os.environ["INFLUX_HEALTH_STATUS_FILE"], encoding="utf-8") as status_file:
                    status = int(status_file.read())
            except FileNotFoundError:
                status = 200
            self.reply(status, b'{"status":"pass"}')
        else:
            self.reply(404)

    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("Content-Length", "0")))
        if self.headers.get("Authorization") != "Token test-influx-token":
            self.reply(401)
            return
        if self.path.startswith("/api/v2/write"):
            with open(os.environ["INFLUX_WRITE_LOG"], "ab") as output:
                output.write(body)
            try:
                with open(os.environ["INFLUX_WRITE_STATUS_FILE"], encoding="utf-8") as status_file:
                    status = int(status_file.read())
            except FileNotFoundError:
                status = 204
            self.reply(status)
            return
        if self.path.startswith("/api/v2/query"):
            query = body.decode("utf-8")
            header = [
                "", "result", "table", "_time", "_value", "_field",
                "_measurement", "host", "family", "nodeid", "link",
                "metric", "node", "port",
            ]
            if "tailmox_corosync_cmap_stat" in query:
                rows = [
                    ["", "", "0", "2026-12-08T20:00:00Z", "5", "value", "tailmox_corosync_cmap_stat", "node-a", "knet", "2", "1", "latency_ave", "", ""],
                    ["", "", "0", "2026-12-08T20:00:00Z", "100", "value", "tailmox_corosync_cmap_stat", "node-a", "knet", "2", "1", "tx_data_packets", "", ""],
                    ["", "", "0", "2026-12-08T20:01:00Z", "7", "value", "tailmox_corosync_cmap_stat", "node-a", "knet", "2", "1", "latency_ave", "", ""],
                    ["", "", "0", "2026-12-08T20:01:00Z", "110", "value", "tailmox_corosync_cmap_stat", "node-a", "knet", "2", "1", "tx_data_packets", "", ""],
                ]
            elif "tailmox_icmp" in query:
                rows = [
                    ["", "", "0", "2026-12-08T20:00:00Z", "2.5", "average_ms", "tailmox_icmp", "node-a", "", "", "", "", "node-b", ""],
                    ["", "", "0", "2026-12-08T20:00:00Z", "7", "packets_received", "tailmox_icmp", "node-a", "", "", "", "", "node-b", ""],
                ]
            else:
                rows = []
            output = io.StringIO()
            writer = csv.writer(output, lineterminator="\n")
            writer.writerow(header)
            writer.writerows(rows)
            self.reply(200, output.getvalue().encode(), "text/csv")
            return
        self.reply(404)


server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
with open(os.environ["INFLUX_PORT_FILE"], "w", encoding="utf-8") as port_file:
    port_file.write(str(server.server_port))
server.serve_forever()
MOCK
cat > "$TEST_TMP/migration-mock.py" <<'MOCK'
import sys
print("mock diagnostics", file=sys.stderr, flush=True)
print("mock dry run", flush=True)
print("Type DISABLE to apply this dry-run plan: ", end="", flush=True)
decision = sys.stdin.readline().strip()
print(f"\nmock decision: {decision}", flush=True)
MOCK
cat > "$TEST_TMP/tailmox-mock.sh" <<'MOCK'
#!/usr/bin/env sh
printf 'action: %s\n' "$*"
if [ "$1" = stage ]; then
    printf 'credential=%s\n' "$TAILMOX_AUTH_KEY"
fi
MOCK
chmod +x "$MOCK_BIN"/*
chmod +x "$TEST_TMP/tailmox-mock.sh"
(
    cd "$ROOT_DIR"
    cargo build --quiet
)

INFLUX_PORT_FILE="$TEST_TMP/influx-port" \
INFLUX_WRITE_LOG="$TEST_TMP/influx-writes.log" \
INFLUX_HEALTH_STATUS_FILE="$TEST_TMP/influx-health-status" \
INFLUX_WRITE_STATUS_FILE="$TEST_TMP/influx-write-status" \
    python3 "$TEST_TMP/influx-mock.py" &
INFLUX_PID=$!
for _ in $(seq 1 30); do
    [[ -s "$TEST_TMP/influx-port" ]] && break
    sleep 0.1
done
[[ -s "$TEST_TMP/influx-port" ]]
INFLUX_PORT=$(cat "$TEST_TMP/influx-port")
printf '%s\n' \
    "TAILMOX_INFLUXDB_URL=http://127.0.0.1:$INFLUX_PORT" \
    'TAILMOX_INFLUXDB_TOKEN=test-influx-token' \
    'TAILMOX_INFLUXDB_ORG=test-org' \
    'TAILMOX_INFLUXDB_BUCKET=test-bucket' > "$TEST_TMP/influx.env"
for _ in $(seq 1 30); do
    if curl --silent --fail "http://127.0.0.1:$INFLUX_PORT/health" >/dev/null; then
        break
    fi
    sleep 0.1
done

ORIGINAL_UMASK=$(umask)
umask 077
TAILMOX_MONITOR_HOST=127.0.0.1 \
TAILMOX_MONITOR_PORT=18088 \
TAILMOX_MONITOR_CSRF_TOKEN=test-csrf \
TAILMOX_PUBLIC_SNAPSHOT_FILE="$TEST_TMP/public-snapshot.json" \
TAILMOX_CLUSTER_STATE_FILE="$TEST_TMP/no-state.json" \
TAILMOX_MIGRATION_SCRIPT="$TEST_TMP/migration-mock.py" \
TAILMOX_COMMAND="$TEST_TMP/tailmox-mock.sh" \
TAILMOX_PVE_CONFIG_DIR="$TEST_TMP/no-pve-config" \
TAILMOX_CONFIG_DIR="$TEST_TMP/config" \
TAILMOX_LEGACY_CONFIG_FILE="$TEST_TMP/no-legacy.conf" \
TAILMOX_INFLUXDB_ENV_FILE="$TEST_TMP/influx.env" \
TAILMOX_CONFIG_FILE="$TEST_TMP/no-encrypted-config" \
TAILMOX_PROPOSALS_DIR="$TEST_TMP/no-proposals" \
TAILMOX_STATE_FILE="$TEST_TMP/no-config-state" \
TAILMOX_AGE_IDENTITY_FILE="$TEST_TMP/no-identity" \
TAILMOX_SIGNING_KEY_FILE="$TEST_TMP/no-signing-key" \
TAILMOX_SECURITY_FILE="$TEST_TMP/no-security.json" \
TAILMOX_HOSTNAME=node-a \
TAILMOX_GIT_COMMAND="$MOCK_BIN/git" \
TAILMOX_DEPLOY_DIR="$TEST_TMP" \
TAILMOX_TEST_REAL_CURL="$(command -v curl)" \
CURL_ARGV_LOG="$TEST_TMP/curl-argv.log" \
PATH="$MOCK_BIN:$PATH" \
    "$ROOT_DIR/target/debug/tailmox-monitor" >"$TEST_TMP/monitor.log" 2>&1 &
MONITOR_PID=$!
umask "$ORIGINAL_UMASK"

for _ in $(seq 1 30); do
    if curl --silent --fail http://127.0.0.1:18088/health >/dev/null; then
        break
    fi
    sleep 0.1
done

if ! curl --silent --fail http://127.0.0.1:18088/health > "$TEST_TMP/health.html"; then
    cat "$TEST_TMP/monitor.log"
    exit 1
fi
if ! grep -q '<title>Tailmox Health</title>' "$TEST_TMP/health.html"; then
    cat "$TEST_TMP/monitor.log"
    cat "$TEST_TMP/health.html"
    exit 1
fi
for _ in $(seq 1 120); do
    [[ -s "$TEST_TMP/public-snapshot.json" ]] && break
    sleep 0.1
done
if [[ ! -s "$TEST_TMP/public-snapshot.json" ]]; then
    cat "$TEST_TMP/monitor.log"
    exit 1
fi
python3 - "$TEST_TMP/public-snapshot.json" "$ROOT_DIR/tailmox-public-monitor.py" <<'PY'
import json
import os
import runpy
import stat
import sys

with open(sys.argv[1], encoding="utf-8") as snapshot_file:
    snapshot = json.load(snapshot_file)
assert stat.S_IMODE(os.stat(sys.argv[1]).st_mode) == 0o644
public_monitor = runpy.run_path(sys.argv[2])
assert public_monitor["validate_snapshot"](snapshot)
assert snapshot["schemaVersion"] == 5
assert snapshot["monitorHostname"] == "node-a"
assert snapshot["cluster"]["configuredMembers"] == 2
assert set(snapshot["graphs"]) == {"mtu", "members", "linkQuality", "cmapKnet", "tests"}
serialized = json.dumps(snapshot)
assert "127.0.0." not in serialized
assert '"nodeid"' not in serialized
assert '"raw"' not in serialized
PY
[[ "$(curl --silent --output /dev/null --write-out '%{http_code}' http://127.0.0.1:18088/api/security)" == "403" ]]
[[ "$(curl --silent --fail \
    -H 'Tailscale-User-Login: operator@example.com' \
    http://127.0.0.1:18088/api/security \
    | grep -F '"configured":false')" ]]
[[ "$(curl --silent --output /dev/null --write-out '%{http_code}' \
    -H 'Tailscale-User-Login: operator@example.com' \
    -X POST http://127.0.0.1:18088/api/security)" == "403" ]]
[[ "$(curl --silent --output /dev/null --write-out '%{http_code}' \
    -H 'Tailscale-User-Login: operator@example.com' \
    -H 'X-CSRF-Token: test-csrf' \
    -H 'Content-Type: application/json' \
    -d '{"operation":"unknown"}' \
    http://127.0.0.1:18088/api/security)" == "400" ]]
[[ "$(curl --silent --output /dev/null --write-out '%{http_code}' \
    -H 'Tailscale-User-Login: operator@example.com' \
    -H 'X-CSRF-Token: test-csrf' \
    -H 'Content-Type: application/json' \
    -d '{"operation":"import","identity":"not an age identity"}' \
    http://127.0.0.1:18088/api/security)" == "409" ]]
[[ "$(curl --silent --output /dev/null --write-out '%{http_code}' \
    -X POST http://127.0.0.1:18088/not-an-api)" == "404" ]]
[[ "$(curl --silent --output /dev/null --write-out '%{http_code}' \
    http://127.0.0.1:18088/api/migration)" == "403" ]]
[[ "$(curl --silent --output /dev/null --write-out '%{http_code}' \
    -H 'Tailscale-User-Login: operator@example.com' \
    -H 'X-CSRF-Token: test-csrf' \
    -H 'Content-Type: application/json' \
    -d '{"cidr":"192.168.10.1/24"}' \
    http://127.0.0.1:18088/api/migration/start)" == "400" ]]
[[ "$(curl --silent --output /dev/null --write-out '%{http_code}' \
    -H 'Tailscale-User-Login: operator@example.com' \
    -H 'X-CSRF-Token: test-csrf' \
    -H 'Content-Type: application/json' \
    -d '{"cidr":"192.168.10.0/24","keepTailscale":true}' \
    http://127.0.0.1:18088/api/migration/start)" == "202" ]]
for _ in $(seq 1 30); do
    migration_status=$(curl --silent --fail \
        -H 'Tailscale-User-Login: operator@example.com' \
        http://127.0.0.1:18088/api/migration |
        python3 -c 'import json,sys; print(json.load(sys.stdin)["status"])')
    [[ "$migration_status" == "awaiting_confirmation" ]] && break
    sleep 0.1
done
[[ "$migration_status" == "awaiting_confirmation" ]]
curl --silent --fail \
    -H 'Tailscale-User-Login: operator@example.com' \
    http://127.0.0.1:18088/api/migration |
    python3 -c 'import json,sys; assert "mock diagnostics" in json.load(sys.stdin)["output"]'
[[ "$(curl --silent --output /dev/null --write-out '%{http_code}' \
    -H 'Tailscale-User-Login: other@example.com' \
    http://127.0.0.1:18088/api/migration)" == "409" ]]
curl --silent --fail \
    -H 'Tailscale-User-Login: operator@example.com' \
    http://127.0.0.1:18088/api/migration/subnets |
    python3 -c 'import json,sys; d=json.load(sys.stdin); assert d["subnets"] == [{"cidr":"192.168.10.0/24","interfaces":[{"name":"eth0","address":"192.168.10.4"}]}]'
[[ "$(curl --silent --output /dev/null --write-out '%{http_code}' \
    -H 'Tailscale-User-Login: operator@example.com' \
    -H 'X-CSRF-Token: test-csrf' \
    -H 'Content-Type: application/json' \
    -d '{"authKey":"test-key"}' \
    http://127.0.0.1:18088/api/actions/stage)" == "409" ]]
migration_token=$(curl --silent --fail \
    -H 'Tailscale-User-Login: operator@example.com' \
    http://127.0.0.1:18088/api/migration |
    python3 -c 'import json,sys; print(json.load(sys.stdin)["token"])')
curl --silent --fail \
    -H 'Tailscale-User-Login: operator@example.com' \
    -H 'X-CSRF-Token: test-csrf' \
    -H 'Content-Type: application/json' \
    -d "{\"token\":\"$migration_token\",\"decision\":\"cancel\"}" \
    http://127.0.0.1:18088/api/migration/decide |
    python3 -c 'import json,sys; assert json.load(sys.stdin)["status"] == "cancelled"'
sleep 0.1
[[ "$(curl --silent --output /dev/null --write-out '%{http_code}' \
    -H 'Tailscale-User-Login: operator@example.com' \
    -H 'X-CSRF-Token: test-csrf' \
    -H 'Content-Type: application/json' \
    -d '{"authKey":"test-key"}' \
    http://127.0.0.1:18088/api/actions/stage)" == "202" ]]
for _ in $(seq 1 30); do
    action_status=$(curl --silent --fail \
        -H 'Tailscale-User-Login: operator@example.com' \
        http://127.0.0.1:18088/api/actions |
        python3 -c 'import json,sys; print(json.load(sys.stdin)["status"])')
    [[ "$action_status" == "succeeded" ]] && break
    sleep 0.1
done
[[ "$action_status" == "succeeded" ]]
curl --silent --fail \
    -H 'Tailscale-User-Login: operator@example.com' \
    http://127.0.0.1:18088/api/actions |
    python3 -c 'import json,sys; d=json.load(sys.stdin); assert "credential=[REDACTED]" in d["output"]; assert "test-key" not in d["output"]'
[[ "$(curl --silent --fail \
    -H 'CF-Ray: blocked' \
    -H 'Tailscale-User-Login: operator@example.com' \
    http://127.0.0.1:18088/api/security \
    -w '\n%{http_code}' | tail -n 1)" == "403" ]]
curl --silent --fail http://127.0.0.1:18088/api/status |
    python3 -c 'import json,sys; d=json.load(sys.stdin); assert d["services"]["corosync"]["active"]; assert d["cluster"]["quorate"] == "Yes"; assert d["corosync"]["members"][0]["name"] == "node-a"; assert d["tailscale"]["backendState"] == "Running"; assert d["webservers"]["hosts"][0]["running"]; assert d["tailmoxUpdate"]["available"]; assert d["tailmoxUpdate"]["error"] is None; assert d["influxdb"]["enabled"] and d["influxdb"]["online"]'
curl --silent --fail http://127.0.0.1:18088/api/link-quality |
    python3 -c 'import json,sys; d=json.load(sys.stdin); assert len(d["links"]) == 1; assert d["links"][0]["hostname"] == "node-b"; assert d["links"][0]["ip"] == "127.0.0.2"; assert d["links"][0]["quality"] == "good"; assert d["links"][0]["avgMs"] == 2.0'
curl --silent --fail http://127.0.0.1:18088/api/link-quality-history |
    python3 -c 'import json,sys; d=json.load(sys.stdin); assert d["series"][0]["name"] == "node-b"; assert d["series"][0]["samples"][0]["avgMs"] == 2.0'
curl --silent --fail http://127.0.0.1:18088/api/mtu-history |
    python3 -c 'import json,sys; d=json.load(sys.stdin); assert d["current"]["configuredMtu"] == 1450; assert d["current"]["displayMtu"] == 1450; assert d["history"][-1]["configuredMtu"] == 1450'
curl --silent --fail http://127.0.0.1:18088/api/member-count-history |
    python3 -c 'import json,sys; d=json.load(sys.stdin); assert d["current"]["memberCount"] == 2; assert d["current"]["configuredNodeCount"] == 2; assert len(d["history"]) >= 1'
curl --silent --fail http://127.0.0.1:18088/api/cmap-knet-history |
    python3 -c 'import json,sys; d=json.load(sys.stdin); s=d["series"][0]["samples"]; assert len(s) == 2; assert d["series"][0]["name"] == "node-a → node-b link 1"; assert s[1]["jitter"] == 2.0; assert s[1]["txPacketDelta"] == 10.0'
curl --silent --fail http://127.0.0.1:18088/api/test-history |
    python3 -c 'import json,sys; d=json.load(sys.stdin); s=d["series"][0]["samples"][0]; assert d["series"][0]["name"] == "node-a → node-b"; assert s["avgMs"] == 2.5 and s["received"] == 7'
curl --silent --fail \
    -H 'Tailscale-User-Login: operator@example.com' \
    http://127.0.0.1:18088/api/influxdb |
    python3 -c 'import json,sys; d=json.load(sys.stdin); assert d["tokenConfigured"]; assert "token" not in d'
for measurement in tailmox_corosync_cmap_stat tailmox_cluster_status tailmox_corosync_member tailmox_corosync_config tailmox_corosync_link_quality; do
    grep -q "$measurement" "$TEST_TMP/influx-writes.log"
done
! grep -q 'test-influx-token' "$TEST_TMP/monitor.log" "$TEST_TMP/influx-writes.log"
! grep -q 'test-influx-token' "$TEST_TMP/curl-argv.log"
printf '503\n' > "$TEST_TMP/influx-health-status"
curl --silent --fail http://127.0.0.1:18088/api/status |
    python3 -c 'import json,sys; d=json.load(sys.stdin); assert d["influxdb"]["online"] is False; assert d["influxdb"]["detail"] == "HTTP 503"'
rm -f "$TEST_TMP/influx-health-status"
printf '503\n' > "$TEST_TMP/influx-write-status"
curl --silent --fail http://127.0.0.1:18088/api/status >/dev/null
write_error=""
for _ in $(seq 1 10); do
    write_error=$(curl --silent --fail \
        -H 'Tailscale-User-Login: operator@example.com' \
        http://127.0.0.1:18088/api/influxdb |
        python3 -c 'import json,sys; print(json.load(sys.stdin)["lastError"])')
    [[ "$write_error" == "HTTP 503" ]] && break
    sleep 0.1
done
[[ "$write_error" == "HTTP 503" ]]

printf 'PASS: Rust private monitor serves pages, collects status, and enforces Tailscale/proxy boundaries\n'
