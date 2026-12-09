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
trap 'echo "drain $slot"; if [[ $slot == 1 ]]; then exit "$DRAIN_STATUS"; fi; exit 0' TERM
echo "ready $slot"
while true; do sleep 0.05; done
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
        for status in (0, 42, 127):
            cid = docker("run", "--detach", "--init", "--network", "none", "--read-only",
                         "--pull", "never", "--volume", f"{profiles}:/etc/parrot/nodes:ro",
                         "--volume", f"{stub}:/usr/local/bin/parrot-node:ro",
                         "--env", f"DRAIN_STATUS={status}",
                         "--entrypoint", "/usr/local/bin/parrot-fold", image,
                         "fold", "0", "0", "2", "2")
            try:
                wait_both(cid, "ready")
                docker("kill", "--signal=HUP", cid)
                wait_both(cid, "reload")
                docker("kill", "--signal=TERM", cid)
                actual = int(docker("wait", cid))
                wait_both(cid, "drain")
                if actual != status:
                    raise AssertionError(f"child drain exit {status}, container exit {actual}")
                print(f"child_drain={status} container_exit={actual}", flush=True)
            finally:
                docker("rm", "--force", cid)


if __name__ == "__main__":
    run(sys.argv[1])
