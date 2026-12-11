#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""Check a real interrupted SSH transfer and mTLS business delivery on two hosts.

Supply an existing SSH control socket, a Linux Docker image and the absolute
path of the compatible versioned_inbox executable on that host. Build the
local versioned_inbox example and cloud_proxy test with parrot-app/host.
"""

import argparse
from contextlib import ExitStack
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import shlex
import signal
import socket
import subprocess
import sys
import tempfile
import time
import uuid


def require(condition, detail):
    if not condition:
        raise RuntimeError(str(detail))


def run(command, data=None, *, refusal=None):
    result = subprocess.run(command, input=data, capture_output=True, timeout=30)
    if refusal is None:
        require(result.returncode == 0, result.stderr.decode(errors="replace"))
        return result.stdout
    require(result.returncode == 1 and refusal in result.stderr, result)
    return result.stderr.decode().strip()


def terminate(proc):
    if proc.poll() is None:
        proc.kill()
    proc.wait(timeout=10)


def exercise(args, root):
    ssh = ["ssh", "-T", "-S", args.control, "-o", "BatchMode=yes", "-p", str(args.port)]
    remote = lambda *cmd: [*ssh, "--", args.host, shlex.join(cmd)]
    name = "parrot-inbox-" + uuid.uuid4().hex
    inside = lambda *cmd: remote("docker", "exec", "-i", name, *cmd)
    migrate = ["/runner", "migrate-inbox", "--manifest", "remote.toml", "--component", "orders"]
    launch = ["/runner", "run", "--manifest", "remote.toml", "--bind", "127.0.0.1:0"]
    digest = lambda data: hashlib.sha256(data).hexdigest()
    report = dict(local=platform.uname()._asdict(), local_runner=digest(args.local.read_bytes()),
                  local_test=digest(args.test.read_bytes()),
                  remote=run(remote("uname", "-snrm")).decode().strip())
    with ExitStack() as stack:
        run(remote("docker", "run", "-d", "--rm", "--name", name, "--network", "host",
                   "--read-only", "--tmpfs", "/lab:mode=0700", "-w", "/lab",
                   "--mount", f"type=bind,source={args.runner},target=/runner,readonly",
                   "--entrypoint", "sleep", args.image, "300"))
        stack.callback(run, remote("docker", "rm", "-f", name))
        report["image"] = run(remote("docker", "inspect", "--format", "{{.Image}}", name)).decode().strip()
        report["remote_runner"] = run(inside("sha256sum", "/runner")).decode().split()[0]
        run(inside("mkdir", "-m", "700", "inbox"))

        listener = stack.enter_context(socket.socket(socket.AF_UNIX))
        address = str(root / "events")
        listener.bind(address)
        listener.listen(1)
        listener.settimeout(30)
        test = subprocess.Popen([args.test, "--ignored", "--exact",
                                 "application_inbox::cross_host::interrupted_upload_and_return",
                                 "--nocapture"], stdout=sys.stderr, env={
                                     **os.environ, "TMPDIR": str(root),
                                     "VERSIONED_INBOX_EXAMPLE": str(args.local),
                                     "PARROT_TEST_CROSSHOST_SOCKET": address})
        stack.callback(terminate, test)
        sock, _ = listener.accept()
        stack.enter_context(sock)
        sock.settimeout(60)
        channel = stack.enter_context(sock.makefile("rwb", buffering=0))

        def event(stage):
            value = json.loads(channel.readline())
            require(value["stage"] == stage, value)
            return value

        def reply(text):
            channel.write(text.encode() + b"\n")

        local = event("prepare")
        for file in ("remote.toml", "ca.pem", "cert.pem", "key.pem"):
            run(inside("sh", "-c", 'umask 077; cat > "$1"', "upload", file),
                (Path(local["dir"]) / file).read_bytes())
        prepared = run(inside(*migrate, "--prepare")).decode().split()
        require(len(prepared) == 2 and prepared[0] == "ticket", prepared)
        ticket = str(uuid.UUID(prepared[1]))
        reply(ticket)
        sealed = event("install")
        require((sealed["pending"], sealed["acked"]) == (1, 1) and sealed["receipt"].startswith(ticket + ":"), sealed)
        report["offline_pending"] = sealed["pending"]
        snapshot = Path(sealed["snapshot"]).read_bytes()
        prefix = snapshot[:len(snapshot) // 2]
        require(0 < len(prefix) < len(snapshot), "expected a nonempty partial file")
        upload = inside("sh", "-c", "cat > partial")
        # Withhold the tail until Linux can read the prefix, then kill the live
        # SSH upload client with stdin still open. The control session survives.
        with subprocess.Popen(upload, stdin=subprocess.PIPE) as proc:
            try:
                proc.stdin.write(prefix)
                proc.stdin.flush()
                deadline = time.monotonic() + 10
                while run(inside("sh", "-c", "test -f partial && wc -c <partial || echo 0")).strip() != str(len(prefix)).encode():
                    require(proc.poll() is None and time.monotonic() < deadline, "upload stalled")
                    time.sleep(.05)
                proc.kill()
                require(proc.wait(timeout=10) == -signal.SIGKILL, "upload was not interrupted")
            finally:
                terminate(proc)
        partial = run(inside("cat", "partial"))
        require(partial == prefix, "remote partial file differs from the transmitted prefix")
        receive = lambda file: inside(*migrate, "--receive", file, "--receipt", sealed["receipt"])
        report["transfer"] = dict(bytes=len(snapshot), sha256=digest(snapshot), prefix_bytes=len(partial),
            prefix_sha256=digest(partial), upload_exit=proc.returncode, ticket=ticket, receipt=sealed["receipt"],
            refused=run(receive("partial"), refusal=b"transfer digest mismatch"),
            refused_start=run(inside("timeout", "5", *launch), refusal=b"invalid inbox initialization marker"))
        run(inside("test", "!", "-e", "inbox/inbox.state"))
        require(run(inside(*migrate, "--prepare")).decode().split() == prepared, "ticket changed after interruption")
        run(inside("sh", "-c", "cat > complete"), snapshot)
        require(run(inside("sha256sum", "complete")).decode().split()[0] == digest(snapshot), "bad retransmit")
        report["installed"] = run(receive("complete")).decode().strip()
        require(report["installed"] == "received inbox orders at delivery revision 1", report["installed"])
        run(remote("docker", "exec", "-d", name, "sh", "-c",
                   'echo $$ > pid; exec "$@" >service.log 2>&1', "service", *launch))
        log = run(inside("timeout", "10", "sh", "-c",
                         "until grep '^PARROT_APP_READY=' service.log; do sleep .05; done")).decode()
        port = int(re.fullmatch(r"PARROT_APP_READY=127\.0\.0\.1:(\d+)\n", log)[1])
        forwarding = f"127.0.0.1:{int(local['port'])}:127.0.0.1:{port}"
        def tunnel(operation):
            run([*ssh, "-O", operation, "-L", forwarding, "--", args.host])
        with ExitStack() as route:
            tunnel("forward")
            route.callback(tunnel, "cancel")
            reply("ready")
            rollback = event("return")
            require(rollback["acked"] == 2, rollback)
            run(inside("sh", "-ec", 'pid=$(cat pid); kill -TERM "$pid"; '
                       'timeout 10 sh -c \'while kill -0 "$1" 2>/dev/null; do sleep .05; done\' stop "$pid"'))
        advanced = run(inside("sha256sum", "inbox/inbox.state"))
        report["replayed_after_delivery"] = run(receive("complete")).decode().strip()
        require(report["replayed_after_delivery"] == report["installed"], report["replayed_after_delivery"])
        require(run(inside("sha256sum", "inbox/inbox.state")) == advanced,
                "a delayed receipt retry changed the advanced inbox snapshot")
        report["advanced_sha256"] = advanced.decode().split()[0]
        latest = run(inside(*migrate, "--seal-for", rollback["ticket"])).decode()
        match = re.fullmatch(r"snapshot ([^\n]+)\nreceipt ([^\n]+)\n", latest)
        require(match and match[2].startswith(rollback["ticket"] + ":"), latest)
        body = run(inside("cat", match[1]))
        require(digest(body) == report["advanced_sha256"], "return seal differs from the advanced snapshot")
        Path(rollback["file"]).write_bytes(body)
        report["return_transfer"] = dict(bytes=len(body), sha256=digest(body), receipt=match[2])
        reply(match[2])
        report["final"] = event("verified")
        require(report["final"] == dict(stage="verified", balance=47, revision=3, streams=1, acked=3),
                report["final"])
        reply("done")
        require(test.wait(timeout=20) == 0, "local business test failed")
        report["acked"] = [sealed["acked"], rollback["acked"], report["final"]["acked"]]
    return report


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for arg in ("host", "control", "image", "runner"):
        parser.add_argument("--" + arg, required=True)
    for arg in ("test", "local"):
        parser.add_argument("--" + arg, type=lambda p: Path(p).resolve(strict=True), required=True)
    parser.add_argument("--port", type=int, default=22)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="parrot-inbox-", dir="/tmp") as scratch:
        print(json.dumps(exercise(args, Path(scratch)), indent=2))


if __name__ == "__main__":
    main()
