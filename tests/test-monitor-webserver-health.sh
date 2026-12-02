#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
ROOT_DIR="$ROOT_DIR" PYTHONDONTWRITEBYTECODE=1 python3 - <<'PY'
import os
import runpy
from threading import Barrier
from unittest.mock import patch

module = runpy.run_path(os.path.join(os.environ["ROOT_DIR"], "tailmox-monitor.py"))
nodes = [
    {"nodeid": "1", "name": "pve1", "ring0_addr": "192.0.2.1"},
    {"nodeid": "2", "name": "pve2", "ring0_addr": "192.0.2.2"},
    {"nodeid": "3", "name": "pve3"},
]
tailscale = {
    "Self": {
        "HostName": "pve1",
        "DNSName": "pve1.example.ts.net.",
        "TailscaleIPs": ["100.64.0.1"],
        "Online": True,
    },
    "Peer": {
        "pve2": {
            "HostName": "pve2",
            "DNSName": "pve2.example.ts.net.",
            "TailscaleIPs": ["100.64.0.2"],
            "Online": True,
        },
        "pve3": {
            "HostName": "pve3",
            "DNSName": "pve3.example.ts.net.",
            "TailscaleIPs": ["100.64.0.3"],
            "Online": False,
        },
    },
}

class Connection:
    def close(self):
        pass

def connect(address, timeout):
    assert address[1] == 8088
    assert timeout == module["WEBSERVER_CHECK_TIMEOUT_SECONDS"]
    if address[0] == "pve3.example.ts.net":
        raise ConnectionRefusedError("connection refused")
    return Connection()

with patch.object(module["socket"], "create_connection", side_effect=connect):
    result = module["collect_webserver_health"](nodes, tailscale)

assert result["port"] == 8088
assert [host["name"] for host in result["hosts"] if host["running"]] == ["pve1", "pve2"]
assert [host["name"] for host in result["offlineHosts"]] == ["pve3"]

members = [
    {"nodeid": "1", "ip": "192.0.2.1", "status": "joined"},
    {"nodeid": "2", "ip": "192.0.2.2", "status": "joined"},
    {"nodeid": "3", "ip": "192.0.2.3", "status": "joined"},
]
configured = [
    {"nodeid": "1", "name": "pve1", "ring0_addr": "192.0.2.1"},
    {"nodeid": "2", "name": "pve2", "ring0_addr": "192.0.2.2"},
    {"nodeid": "3", "name": "pve3", "ring0_addr": "192.0.2.3"},
]

calls = []
reply_count = 8
def tailscale_ping(command, timeout):
    calls.append(command)
    assert command == ["tailscale", "ping", "--c", "8", "--until-direct=false", "--timeout=1s", "pve2.example.ts.net"]
    assert timeout == 20
    replies = ["pong from pve2 via 192.0.2.4:41641 in 0.8ms"] * (reply_count - 1)
    replies.append("pong from pve2 via 192.0.2.4:41641 in 0s")
    return {"ok": True, "stdout": "\n".join(replies), "stderr": "", "returncode": 0}

globals_dict = module["measure_link_quality"].__globals__
with patch.dict(globals_dict, {"run_command": tailscale_ping}):
    links = module["measure_link_quality"](members, {"100.64.0.1"}, 123, tailscale, configured)
    reply_count = 6
    partial_links = module["measure_link_quality"](members, {"100.64.0.1"}, 124, tailscale, configured)

by_name = {link["hostname"]: link for link in links}
assert set(by_name) == {"pve2", "pve3"}, by_name
assert len(calls) == 2, calls
assert by_name["pve2"]["probeTarget"] == "pve2.example.ts.net"
assert abs(by_name["pve2"]["avgMs"] - 0.7) < 0.000001
assert by_name["pve2"]["packetLossPercent"] == 0
assert by_name["pve2"]["quality"] == "good"
assert by_name["pve3"]["quality"] == "unknown"
assert by_name["pve3"]["packetLossPercent"] == 100.0
partial = next(link for link in partial_links if link["hostname"] == "pve2")
assert partial["packetLossPercent"] == 25.0
assert partial["quality"] == "loss"
with patch.object(module["socket"], "gethostname", return_value="pve1.example.local"):
    assert module["is_local_link_member"]("pve1", "192.0.2.1", None, {}, set())

barrier = Barrier(2, timeout=3)
def parallel_ping(command, timeout):
    barrier.wait()
    return {"ok": True, "stdout": "\n".join(["pong from peer via direct in 1ms"] * 8), "stderr": ""}

parallel_tailscale = {
    **tailscale,
    "Peer": {
        **tailscale["Peer"],
        "pve4": {"HostName": "pve4", "DNSName": "pve4.example.ts.net.", "Online": True},
    },
}
with patch.dict(globals_dict, {"run_command": parallel_ping}):
    parallel_links = module["measure_link_quality"](
        members + [{"nodeid": "4", "ip": "192.0.2.4", "status": "joined"}],
        {"100.64.0.1"}, 125, parallel_tailscale, configured + [{"nodeid": "4", "name": "pve4"}],
    )
assert {link["hostname"] for link in parallel_links if link["quality"] == "good"} == {"pve2", "pve4"}
assert "not running the port ${data.webservers?.port||8088} webserver" not in module["HEALTH_HTML"]
assert "host.detail||" in module["HEALTH_HTML"]
assert 'add("Tailmox Tailnet endpoints are online"' in module["HEALTH_HTML"]
assert 'add("Corosync is online"' in module["HEALTH_HTML"]
assert 'add("Proxmox cluster service is online"' in module["HEALTH_HTML"]
assert 'add("All cluster hosts are online"' in module["HEALTH_HTML"]
assert 'add("Cluster has quorum"' in module["HEALTH_HTML"]
assert 'add(`Tailnet link to ${peer} is healthy`' in module["HEALTH_HTML"]
assert 'issues.querySelector(".check:not(.pass)")' in module["HEALTH_HTML"]
PY

printf 'PASS: health page identifies hosts without the port 8088 webserver\n'
