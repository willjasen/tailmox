#!/bin/bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
WORK="$(mktemp -d)"
trap 'rm -f "$WORK/qm" "$WORK/curl" "$WORK/started" "$WORK/requests"; rmdir "$WORK"' EXIT
export WORK
export PATH="$WORK:$PATH"

cat > "$WORK/qm" <<'MOCK'
#!/bin/bash
case "$1" in
    status)
        if [[ -f "$WORK/started" ]]; then
            printf 'status: running\n'
        else
            printf 'status: stopped\n'
        fi
        ;;
    start) touch "$WORK/started" ;;
    rollback|agent) ;;
    *) exit 1 ;;
esac
MOCK
cat > "$WORK/curl" <<'MOCK'
#!/bin/bash
set -euo pipefail
[[ "$1 $2 $3" == '-q --config -' ]]
[[ -z "${tailscale_api_key+x}" ]]
IFS= read -r config
[[ "$config" == 'user = "fixture\"\\value:"' ]]
if IFS= read -r extra; then exit 1; fi
shift 3
case "$*" in
    '-s -w %{http_code} https://api.tailscale.com/api/v2/tailnet/-/devices')
        printf 'list\n' >> "$WORK/requests"
        printf '{"devices":[{"id":"tagged","name":"test","tags":["tag:tailmox"]},{"id":"other","tags":["tag:other"]}]}200'
        ;;
    '-fs -X DELETE https://api.tailscale.com/api/v2/device/tagged')
        printf 'delete\n' >> "$WORK/requests"
        [[ "${FAIL_DELETE:-0}" == 0 ]]
        ;;
    *) exit 1 ;;
esac
MOCK
chmod +x "$WORK/qm" "$WORK/curl"

python3 - "$ROOT/test-env/revert-test-vms.sh" <<'PY'
import errno
import os
from pathlib import Path
import pty
import select
import subprocess
import sys
import termios
import time

script = ["bash", "-ax", sys.argv[1]]
delete = "--delete-tailscale-devices"
work = Path(os.environ["WORK"])
key = b'fixture"\\value'
prompt = b"Enter Tailscale API key (input hidden): "


def noninteractive(args):
    return subprocess.run(script + args, input=key + b"\n", capture_output=True, timeout=10)


for bad_args in (["--api-key", key.decode(), "100"], ["--api-key=" + key.decode(), "100"]):
    result = noninteractive(bad_args)
    assert result.returncode != 0 and b"Unknown option" in result.stderr, result
    assert key not in result.stderr + result.stdout

result = noninteractive([delete, "100"])
assert result.returncode != 0 and b"requires interactive standard input" in result.stderr, result
assert not (work / "started").exists() and not (work / "requests").exists()

result = noninteractive(["100"])
assert result.returncode == 0 and prompt not in result.stderr + result.stdout, result
assert (work / "started").exists() and not (work / "requests").exists()
(work / "started").unlink()


def interactive(value, fail_delete=False):
    master, slave = pty.openpty()
    env = dict(os.environ, FAIL_DELETE=str(int(fail_delete)), tailscale_api_key="ignored")
    with subprocess.Popen(script + [delete, "100"], env=env,
                          stdin=slave, stdout=slave, stderr=slave) as child:
        output = b""
        sent = False
        deadline = time.monotonic() + 10
        try:
            while time.monotonic() < deadline:
                if select.select([master], [], [], 0.05)[0]:
                    try:
                        output += os.read(master, 4096)
                    except OSError as error:
                        if error.errno != errno.EIO:
                            raise
                        break
                if not sent and prompt in output and not termios.tcgetattr(slave)[3] & termios.ECHO:
                    os.write(master, value + b"\n")
                    sent = True
                if child.poll() is not None and not select.select([master], [], [], 0)[0]:
                    break
            assert sent, output
            status = child.wait(timeout=1)
        finally:
            os.close(slave)
            os.close(master)
            if child.poll() is None:
                child.kill()
    assert key not in output and b"fixture" not in output, output
    return status, output


status, output = interactive(b"")
assert status != 0 and b"key is empty" in output, output
assert not (work / "started").exists() and not (work / "requests").exists()

for fail_delete in (False, True):
    status, output = interactive(key, fail_delete)
    assert status == int(fail_delete), output
    assert (b"Failed to delete Tailscale device" in output) == fail_delete, output
    assert (work / "started").exists(), output
    assert (work / "requests").read_text() == "list\ndelete\n", output
    (work / "started").unlink()
    (work / "requests").unlink()
PY

printf 'PASS: VM revert only accepts hidden Tailscale credentials and passes them to curl on stdin\n'
