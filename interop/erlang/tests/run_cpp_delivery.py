# SPDX-License-Identifier: AGPL-3.0-only
"""Drive version-selected native peers against the Rust integration test's mTLS listener."""
import os
from pathlib import Path
import subprocess
import sys
import time


def run(port, root):
    ready = root / "ready"
    done = root / "sender-complete"
    receiver = subprocess.Popen([os.environ["PARROT_CPP_RECEIVER"], port, root / "cpp", ready, done])
    try:
        until = time.monotonic() + 8
        while not ready.exists():
            if receiver.poll() is not None or time.monotonic() >= until:
                raise RuntimeError(f"C++ receiver did not connect: {receiver.poll()}")
            time.sleep(0.02)
        cert = root / "erlang"
        env = dict(os.environ, PARROT_SECURITY_MODE="mtls", PARROT_NODE_ID="erlang.test",
                   PARROT_TLS_CA=str(cert / "ca.pem"), PARROT_TLS_CERT=str(cert / "cert.pem"),
                   PARROT_TLS_KEY=str(cert / "key.pem"), ERL_CRASH_DUMP=str(root / "erl.dump"))
        subprocess.run(["erl", "-noshell", "-pa", env["PARROT_ERLANG_EBIN"], "-s", "cpp_version_sender",
                        "run", "-s", "init", "stop", "-extra", port], env=env, check=True, timeout=30)
        done.touch()
        if receiver.wait(timeout=4) != 0:
            raise RuntimeError("C++ callback ledger differs from acknowledged writes")
    finally:
        if receiver.poll() is None:
            receiver.kill()
        receiver.wait()


if __name__ == "__main__":
    run(sys.argv[1], Path(sys.argv[2]))
