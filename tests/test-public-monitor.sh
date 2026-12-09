#!/usr/bin/env bash
set -Eeuo pipefail

repo_root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
cd "$repo_root"

cargo test
cargo build --release

grep -q 'ExecStart=@TAILMOX_DIR@/target/release/tailmox-public-monitor' tailmox-public-monitor.service
grep -q 'tailmox-public' tailmox-public-monitor.service
grep -q 'NoNewPrivileges=yes' tailmox-public-monitor.service
grep -q 'RuntimeDirectory=tailmox-public-monitor' tailmox-public-monitor-export.conf

printenv TAILMOX_TEST_SKIP_RUNTIME >/dev/null 2>&1 && exit 0

snapshot=$(mktemp)
trap 'rm -f "$snapshot"; test -z "${server_pid:-}" || kill "$server_pid" 2>/dev/null || true' EXIT
python3 - "$snapshot" <<'PY'
import json, sys, time
snapshot = {
    "schemaVersion": 5,
    "generatedAt": int(time.time()),
    "monitorHostname": "node-a",
    "overall": "healthy",
    "services": {"corosync": True, "proxmoxCluster": True, "tailscale": True},
    "cluster": {"quorate": True, "activeMembers": 1, "configuredMembers": 1, "offlineMembers": 0},
    "links": {"healthy": 0, "degraded": 0, "offline": 0, "unknown": 0},
    "linkQualityDetails": [],
    "web": {"online": 0, "total": 0},
    "metrics": {"configured": False, "online": None},
    "history": [],
    "graphs": {"mtu":{"series":[]}, "members":{"series":[]}, "linkQuality":{"series":[]}, "cmapKnet":{"series":[]}, "tests":{"series":[]}}
}
open(sys.argv[1], "w").write(json.dumps(snapshot))
PY

TAILMOX_PUBLIC_HOST=127.0.0.1 \
TAILMOX_PUBLIC_PORT=18089 \
TAILMOX_PUBLIC_SNAPSHOT_FILE="$snapshot" \
TAILMOX_PUBLIC_ALLOWED_HOSTS=localhost,127.0.0.1 \
./target/release/tailmox-public-monitor &
server_pid=$!

for _ in $(seq 1 30); do
    curl -fsS -H 'Host: localhost' http://127.0.0.1:18089/ >/dev/null 2>&1 && break
    sleep 0.1
done

curl -fsS -H 'Host: localhost' http://127.0.0.1:18089/ | grep -q 'tailmox'
curl -fsS -H 'Host: localhost' http://127.0.0.1:18089/snapshot.json | python3 -c 'import json,sys; assert json.load(sys.stdin)["schemaVersion"] == 5'
test "$(curl -sS -o /dev/null -w '%{http_code}' -H 'Host: evil.example' http://127.0.0.1:18089/)" = "421"
test "$(curl -sS -o /dev/null -w '%{http_code}' -X POST -H 'Host: localhost' http://127.0.0.1:18089/)" = "405"

printf 'PASS: Rust public monitor routes and limits\n'
