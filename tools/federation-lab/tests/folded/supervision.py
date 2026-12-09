# SPDX-License-Identifier: AGPL-3.0-only
"""Run the image's real folded supervisor with two children that report their exit status."""
from pathlib import Path
import subprocess
import sys
import tempfile
import time


NODE = """#!/bin/bash
set -eu
slot=${PARROT_NODE_ID##*-n}
trap 'echo "reload $slot"' HUP
trap 'echo "drain $slot"; sleep 0.15; if [[ $slot == 1 ]]; then exit "$DRAIN_STATUS"; fi; exit 0' TERM
echo "ready $slot"
if [[ -n ${EARLY_SLOT:-} ]]; then touch "/tmp/ready-$slot"; fi
if [[ ${EARLY_SLOT:-} == "$slot" ]]; then
  echo "$BASHPID" >/tmp/early.pid
  while [[ ! -e /tmp/release ]]; do sleep 0.01; done
  exit "$EARLY_STATUS"
fi
while true; do sleep 0.05; done
"""


# Force a valid scheduling order: the child is gone before Bash starts its
# first blocking wait. A surviving sibling would otherwise hide this exit.
WAIT_BARRIER = """\
kill() {
  builtin kill "$@" || return
  if [[ $0 == /usr/local/bin/parrot-fold && $1 == -TERM ]]; then echo "sent TERM $2"; fi
}
before_blocking() {
  if [[ $0 == /usr/local/bin/parrot-fold && -n ${EARLY_SLOT:-} && ! -e /tmp/release ]]; then
    while [[ ! -s /tmp/early.pid || ! -f /tmp/ready-0 || ! -f /tmp/ready-1 ]]; do sleep 0.01; done
    local early_pid
    builtin read -r early_pid </tmp/early.pid
    touch /tmp/release
    while builtin kill -0 "$early_pid" 2>/dev/null; do sleep 0.01; done
    echo "early exit before wait"
  fi
}
wait() { before_blocking; builtin wait "$@"; }
"""


def docker(*args, timeout=20):
    return subprocess.check_output(["docker", *args], text=True, timeout=timeout).strip()


def wait_both(cid, message):
    deadline = time.monotonic() + 15
    while time.monotonic() < deadline:
        lines = docker("logs", cid).splitlines()
        if all(f"{message} {slot}" in lines for slot in range(2)):
            return
        time.sleep(0.1)
    raise AssertionError(f"two children did not report {message}: {lines}")


def run(image):
    with tempfile.TemporaryDirectory(prefix="fold-supervision-") as temp:
        root = Path(temp)
        stub = root / "parrot-node"
        stub.write_text(NODE)
        stub.chmod(0o755)
        profiles = root / "nodes"
        profiles.mkdir()
        profiles.chmod(0o755)
        for slot in range(2):
            profile = profiles / f"fold-c0-n{slot}"
            profile.mkdir()
            profile.chmod(0o755)
            (profile / "node.toml").touch()
            (profile / "node.toml").chmod(0o444)
        barrier = root / "wait-barrier.sh"
        barrier.write_text(WAIT_BARRIER)
        barrier.chmod(0o444)
        common = ["run", "--detach", "--init", "--network", "none", "--read-only",
                  "--pull", "never", "--volume", f"{profiles}:/etc/parrot/nodes:ro",
                  "--volume", f"{stub}:/usr/local/bin/parrot-node:ro",
                  "--env", "BASH_ENV=/wait-barrier.sh", "--volume", f"{barrier}:/wait-barrier.sh:ro",
                  "--entrypoint", "/usr/local/bin/parrot-fold"]
        command = [image, "fold", "0", "0", "2", "2"]
        for status in (0, 42, 127):
            cid = docker(*common, "--env", f"DRAIN_STATUS={status}", *command)
            try:
                wait_both(cid, "ready")
                docker("kill", "--signal=HUP", cid)
                wait_both(cid, "reload")
                docker("kill", "--signal=TERM", cid)
                actual = int(docker("wait", cid))
                wait_both(cid, "drain")
                terms = [line for line in docker("logs", cid).splitlines() if line.startswith("sent TERM ")]
                if len(terms) != 2 or len(set(terms)) != 2:
                    raise AssertionError(f"expected one TERM per child, got {terms}")
                if actual != status:
                    raise AssertionError(f"child drain exit {status}, container exit {actual}")
                print(f"child_drain={status} container_exit={actual}", flush=True)
            finally:
                docker("rm", "--force", cid)

        for slot, status in ((0, 42), (1, 127), (1, 0)):
            cid = docker(*common, "--tmpfs", "/tmp", "--env", "DRAIN_STATUS=0",
                         "--env", f"EARLY_SLOT={slot}", "--env", f"EARLY_STATUS={status}", *command)
            try:
                try:
                    actual = int(docker("wait", cid, timeout=10))
                except subprocess.TimeoutExpired as error:
                    raise AssertionError(f"supervisor still running: {docker('logs', cid)}") from error
                lines = docker("logs", cid).splitlines()
                if actual != (status or 1) or "early exit before wait" not in lines:
                    raise AssertionError(f"early child exit {status}, container exit {actual}: {lines}")
                if f"drain {1 - slot}" not in lines:
                    raise AssertionError(f"sibling did not drain: {lines}")
                print(f"early_slot={slot} early_exit={status} container_exit={actual}", flush=True)
            finally:
                docker("rm", "--force", cid)


if __name__ == "__main__":
    run(sys.argv[1])
