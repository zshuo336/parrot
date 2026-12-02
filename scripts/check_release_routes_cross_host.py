#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""Exercise release switching between a local native node and a Linux Wasm node.

Build parrot-node locally. On Linux, supply a source tree and its release build
(parrot-app/host, parrot-node/wasm and wasm_admin) compiled at /workspace and
/build respectively. SSH must permit loopback reverse forwarding.
"""

import argparse
from contextlib import ExitStack
import hashlib
import json
import os
from pathlib import Path
import platform
import shlex
import subprocess
import sys
import tempfile
import time
import uuid

from check_inbox_cross_host import require, run, terminate


SWITCH_TEST = "activation::switch::cross_host::fixed_entry_switches_between_physical_hosts"
RETIRE_TEST = "descendants::physical_root_retirement_waits_for_the_busy_dependency"
TYPED_RETIRE_TEST = "descendants::physical_manifest_waits_for_typed_child"


def until_ready(check, process):
    deadline = time.monotonic() + 45
    while not check():
        require(process.poll() is None, "process exited before readiness")
        if time.monotonic() >= deadline:
            raise TimeoutError("waiting for node readiness")
        time.sleep(0.15)


def exercise(args, root):
    retirement = args.scenario != "switch"
    test_name = {"retirement": RETIRE_TEST, "typed-retirement": TYPED_RETIRE_TEST, "switch": SWITCH_TEST}[args.scenario]
    node = "second-node.test" if retirement else "wasm-node.test"
    ssh = ["ssh", "-T", "-S", str(root / "mux"), "-o", "BatchMode=yes", "-p", str(args.port)]
    if args.identity:
        ssh += ["-i", args.identity, "-o", "IdentitiesOnly=yes"]

    def remote(*cmd):
        return [*ssh, "--", args.host, shlex.join(cmd)]

    container = "parrot-release-" + uuid.uuid4().hex

    def inside(*cmd):
        return remote("docker", "exec", "-i", container, *cmd)

    with ExitStack() as stack:
        master = subprocess.Popen([*ssh, "-M", "-N", "--", args.host], stdin=subprocess.DEVNULL)
        stack.callback(terminate, master)
        until_ready((root / "mux").is_socket, master)
        run(remote("docker", "run", "-d", "--rm", "--name", container, "--network", "host",
                   "--read-only", "--tmpfs", "/tmp:exec,mode=1777", "--tmpfs", "/exchange:mode=0700",
                   "-v", f"{args.source}:/workspace:ro", "-v", f"{args.build}:/build:ro",
                   "--entrypoint", "sleep", args.image, "300"))
        stack.callback(run, remote("docker", "rm", "-f", container))
        fixture = "/build/release/deps/" + args.fixture
        cli = "/build/release/parrot-app"
        report = dict(local=platform.system() + " " + platform.machine(),
                      remote=run(remote("uname", "-snm")).decode().strip(),
                      local_node=hashlib.sha256(args.local_node.read_bytes()).hexdigest(),
                      linux_binaries=run(inside("sha256sum", fixture, cli, "/build/release/parrot-node")).decode().splitlines())
        log = stack.enter_context(tempfile.TemporaryFile())
        test = subprocess.Popen(inside("env", "PARROT_NATIVE_PEER_EXCHANGE=/exchange",
                                       "PARROT_TEST_APP_BINARY=" + cli, fixture, test_name,
                                       "--ignored", "--exact", "--nocapture"), stdout=log, stderr=log)
        stack.callback(terminate, test)
        try:
            def remote_ready():
                result = subprocess.run(inside("test", "-f", "/exchange/ready"), timeout=10)
                require(result.returncode in (0, 1), "could not check Linux fixture")
                return result.returncode == 0

            until_ready(remote_ready, test)
            for file in ("ca.pem", f"{node}.key", f"{node}.crt"):
                (root / file).write_bytes(run(inside("cat", "/exchange/" + file)))
            acl = ('"/wiring/reader/count" = ["ordinary.test"]\n"/user/reader" = ["operator.test"]'
                   if retirement else '"/user/next-service" = ["second-node.test"]')
            (root / "acl.toml").write_text(f"[remote.security.actor_acl]\n{acl}\n")
            env = {k: v for k, v in os.environ.items() if not k.startswith("PARROT_")}
            env.update(PARROT_CONFIG="acl.toml", PARROT_NODE_ID=node, PARROT_ACTORS="",
                       PARROT_BIND="127.0.0.1:0", PARROT_SCHEME="tcp", PARROT_SECURITY_MODE="mtls",
                       PARROT_ADMIN_NODES="deploy.test,operator.test" if retirement else "deploy.test",
                       PARROT_TLS_CERT=f"{node}.crt", PARROT_TLS_KEY=f"{node}.key",
                       PARROT_TLS_CA="ca.pem", PARROT_READY_FILE="ready")
            native = subprocess.Popen([str(args.local_node.resolve())], cwd=root, env=env,
                                      stdout=sys.stderr, stderr=sys.stderr)
            stack.callback(terminate, native)
            until_ready((root / "ready").is_file, native)
            endpoint = (root / "ready").read_text().strip()
            address, port = endpoint.rsplit(":", 1)
            require(address == "127.0.0.1" and 0 < int(port) < 65536, endpoint)
            forwarded = int(run([*ssh, "-O", "forward", "-R", "127.0.0.1:0:" + endpoint, "--", args.host]))
            require(0 < forwarded < 65536, "invalid allocated port")
            run(inside("sh", "-ec", "cat >/exchange/port.tmp && mv /exchange/port.tmp /exchange/port"),
                str(forwarded).encode())
            require(test.wait(timeout=120) == 0, "Linux test failed")
            require(native.poll() is None, "native target exited during test")
            native.terminate()
            require(native.wait(timeout=15) == 0, "native node shutdown failed")
        finally:
            log.seek(0)
            output = log.read()
            sys.stderr.buffer.write(output)
        markers = {
            "switch": [b"conflicting rollback refused",
                       b"native increment=41; unaffected counter=17; rollback up=8; native resume=41; replaced candidate refused"],
            "retirement": [b"three roots on two hosts remained sealed after drain timeout",
                           b"pending handler returned 37; retry retired all roots"],
            "typed-retirement": [b"typed child returned 37; queued message returned 41; retry retired all roots",
                                 b"custom worker outlived timed out caller; queued tell returned 43; both hosts retired"],
        }[args.scenario]
        for marker in [b"test result: ok. 1 passed; 0 failed", *markers]:
            require(marker in output, marker)
        return dict(passed=True, **report, transport="mTLS/TCP over SSH", test=test_name)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--host", required=True)
    parser.add_argument("--port", type=int, default=22)
    parser.add_argument("--identity")
    parser.add_argument("--local-node", required=True, type=Path)
    parser.add_argument("--source", required=True)
    parser.add_argument("--build", required=True)
    parser.add_argument("--image", required=True)
    parser.add_argument("--fixture", required=True)
    parser.add_argument("--scenario", choices=("switch", "retirement", "typed-retirement"), default="switch")
    with tempfile.TemporaryDirectory(prefix="parrot-release-", dir="/tmp") as directory:
        print(json.dumps(exercise(parser.parse_args(), Path(directory)), indent=2))
