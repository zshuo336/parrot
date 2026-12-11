#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""Exercise release switching between a local native node and a Linux Wasm node.

Build parrot-node locally. On Linux, supply a source tree and its release build
(parrot-app/host, parrot-node/wasm and wasm_admin). Mount the source at its
compile-time path and the build at /build. SSH must permit loopback reverse forwarding.
"""

import argparse
from contextlib import ExitStack
import hashlib
import json
import os
from pathlib import Path
import platform
import shlex
import socket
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


def verify_native_inspector(args, root, inside, ssh, test):
    def wait_for(name):
        until_ready(lambda: subprocess.run(inside("test", "-f", "/exchange/" + name)).returncode == 0, test)

    wait_for("live")
    inspection = json.loads(run(inside("cat", "/exchange/inspection.json")))
    for name in ("debug-reader.test.crt", "debug-reader.test.key", "debug-scope.json"):
        (root / name).write_bytes(run(inside("cat", "/exchange/" + name)))
    (root / "debug-reader.test.key").chmod(0o600)
    for _ in range(5):
        with socket.socket() as candidate:
            candidate.bind(("127.0.0.1", 0))
            port = candidate.getsockname()[1]
        route = f"127.0.0.1:{port}:127.0.0.1:{int(inspection['port'])}"
        if subprocess.run([*ssh, "-O", "forward", "-L", route, "--", args.host]).returncode == 0:
            break
    else:
        raise RuntimeError("could not forward the target's inspection port")
    scope = json.loads((root / "debug-scope.json").read_bytes())
    require(inspection["node"] == scope["target"]["address"]["node"] == "wasm-node.test", "wrong target")
    config = root / "operator.toml"
    config.write_text(f'''[remote.node]
node_id = "debug-reader.test"
scheme = "tcp"
bind = "127.0.0.1:0"
seeds = ["tcp://wasm-node.test@127.0.0.1:{port}"]
[remote.security]
mode = "mtls"
cert_path = "debug-reader.test.crt"
key_path = "debug-reader.test.key"
ca_path = "ca.pem"
''')
    command = [str(args.local_cli.resolve()), "mirror-debug", "--config", str(config), "--scope",
               str(root / "debug-scope.json"), "inspect", inspection["view_id"]]
    live = subprocess.run(command, cwd=root, capture_output=True, check=True, timeout=15)
    reply = json.loads(live.stdout)
    require(reply["business_state"] == {"view_id": inspection["view_id"], "value": "37"}
            and reply["slot"] == scope["slot"] and reply["target"] == scope["target"], reply)
    run(inside("touch", "/exchange/live-checked"))
    wait_for("retired")
    retired = subprocess.run(command, cwd=root, capture_output=True, timeout=15)
    require(retired.returncode != 0 and b"binding is unavailable" in retired.stderr, retired.stderr)
    run(inside("touch", "/exchange/retired-checked"))
    return dict(inspection=reply, retired=retired.stderr.decode().strip(),
                local_cli_sha256=hashlib.sha256(args.local_cli.read_bytes()).hexdigest())


def exercise(args, root):
    if args.scenario == "mirror-state":
        require(args.local_cli and args.local_cli.is_file(), "mirror-state requires --local-cli")
    retirement = args.scenario != "switch"
    test_name = {"retirement": RETIRE_TEST, "typed-retirement": TYPED_RETIRE_TEST, "switch": SWITCH_TEST,
                 "mirror-state": "mirror_ledger::accepted_shadow_finishes_before_target_responsibility_is_released",
                 "mirror-playback": "mirror_ledger::playback::controls_only_the_selected_source_revision"}[args.scenario]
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
                   "-v", f"{args.source}:{args.source_mount}:ro", "-v", f"{args.build}:/build:ro",
                   "--entrypoint", "sleep", args.image, "300"))
        stack.callback(run, remote("docker", "rm", "-f", container))
        binaries = "/build/" + args.profile
        fixture = binaries + "/deps/" + args.fixture
        cli = binaries + "/parrot-app"
        report = dict(local=platform.system() + " " + platform.machine(),
                      remote=run(remote("uname", "-snm")).decode().strip(),
                      local_node=hashlib.sha256(args.local_node.read_bytes()).hexdigest(),
                      linux_binaries=run(inside("sha256sum", fixture, cli, binaries + "/parrot-node")).decode().splitlines())
        log = stack.enter_context(tempfile.TemporaryFile())
        test = subprocess.Popen(inside("env", "PARROT_NATIVE_PEER_EXCHANGE=/exchange",
                                       *(["PARROT_MIRROR_OPERATOR_EXCHANGE=/exchange"] if args.scenario == "mirror-state" else []),
                                       "PARROT_TEST_APP_BINARY=" + cli, fixture, test_name,
                                       *(["--ignored"] if args.scenario in ("retirement", "typed-retirement", "switch") else []),
                                       "--exact", "--show-output", "--color=never"), stdout=log, stderr=log)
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
            if args.scenario == "mirror-state":
                report.update(verify_native_inspector(args, root, inside, ssh, test))
            require(test.wait(timeout=120) == 0, "Linux test failed")
            require(native.poll() is None, "native target exited during test")
            native.terminate()
            require(native.wait(timeout=15) == 0, "native node shutdown failed")
        finally:
            log.seek(0)
            output = log.read()
            sys.stderr.buffer.write(output)
        markers = {
            "mirror-playback": [b"source totals 2,5,10,17,28,41; shadow commits 2,3,5,13",
                                b"stale step and replaced session refused"],
            "mirror-state": [b"remote CLI ", b"committed shadow=37; second primary reply=78; stale view refused",
                             b"retired slot refused while the original actor committed 53"],
            "switch": [b"conflicting rollback refused",
                       b"native increment=41; unaffected counter=17; rollback up=8; native resume=41; replaced candidate refused"],
            "retirement": [b"three roots on two hosts remained sealed after drain timeout",
                           b"pending handler returned 37; retry retired all roots"],
            "typed-retirement": [b"typed child returned 37; queued message returned 41; retry retired all roots",
                                 b"custom worker outlived timed out caller; queued tell returned 43; both hosts retired"],
        }[args.scenario]
        subprocess.run([sys.executable, Path(__file__).with_name("require_libtest_cases.py"),
                        "--exact", test_name], input=output, stdout=subprocess.DEVNULL, check=True)
        for marker in markers:
            require(marker in output, marker)
        return dict(passed=True, **report, transport="mTLS/TCP over SSH", test=test_name)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--host", required=True)
    parser.add_argument("--port", type=int, default=22)
    parser.add_argument("--identity")
    parser.add_argument("--local-node", required=True, type=Path)
    parser.add_argument("--local-cli", type=Path)
    parser.add_argument("--source", required=True)
    parser.add_argument("--source-mount", default="/workspace",
                        help="source directory inside the container when compiling the Linux fixture (default: /workspace)")
    parser.add_argument("--build", required=True)
    parser.add_argument("--image", required=True)
    parser.add_argument("--fixture", required=True)
    parser.add_argument("--scenario", choices=("switch", "retirement", "typed-retirement", "mirror-state", "mirror-playback"), default="switch")
    parser.add_argument("--profile", choices=("debug", "release"), default="release")
    with tempfile.TemporaryDirectory(prefix="parrot-release-", dir="/tmp") as directory:
        print(json.dumps(exercise(parser.parse_args(), Path(directory)), indent=2))
