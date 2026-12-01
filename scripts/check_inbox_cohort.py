#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""Exercise a journaled cutover to one local and one SSH-hosted inbox set."""

import argparse
from contextlib import ExitStack
import hashlib
import json
import os
from pathlib import Path
import platform
import shlex
import signal
import socket
import subprocess
import sys
import tempfile
import time
import uuid

from check_inbox_cross_host import require, run, terminate


class Sender:
    def __init__(self, args, root, name, stack):
        self.root = root / name
        self.root.mkdir()
        listener = stack.enter_context(socket.socket(socket.AF_UNIX))
        address = str(self.root / "sock")
        listener.bind(address)
        listener.listen(1)
        listener.settimeout(30)
        self.proc = subprocess.Popen([args.test, "--ignored", "--exact",
            "application_inbox::cross_host::interrupted_upload_and_return", "--nocapture"],
            stdout=sys.stderr, env={**os.environ, "TMPDIR": str(self.root),
                "VERSIONED_INBOX_EXAMPLE": str(args.local), "PARROT_TEST_CROSSHOST_SOCKET": address,
                "PARROT_TEST_CROSSHOST_NODE": f"{name}.test"})
        stack.callback(terminate, self.proc)
        sock, _ = listener.accept()
        stack.enter_context(sock)
        sock.settimeout(80)
        self.channel = stack.enter_context(sock.makefile("rwb", buffering=0))
        msg = self.event("prepare")
        self.source = Path(msg["dir"])
        self.port = msg["port"]

    def event(self, name):
        msg = json.loads(self.channel.readline())
        require(msg["stage"] == name, msg)
        return msg

    def reply(self, value):
        self.channel.write(value.encode() + b"\n")


def check(args, root, stack):
    root = root.resolve()
    ssh = ["ssh", "-S", args.control, "-o", "BatchMode=yes", "-p", str(args.port)]
    remote = lambda *cmd: [*ssh, "--", args.host, shlex.join(cmd)]
    name = "parrot-cohort-" + uuid.uuid4().hex
    inside = lambda *cmd: remote("docker", "exec", "-i", name, *cmd)
    run(remote("docker", "run", "-d", "--rm", "--name", name, "--network", "host",
        "--read-only", "--tmpfs", "/lab:mode=0700", "-w", "/lab",
        "--mount", f"type=bind,source={args.runner},target=/runner,readonly",
        "--entrypoint", "sleep", args.image, "300"))
    stack.callback(run, remote("docker", "rm", "-f", name))
    remote_wrapper = run(remote("mktemp", "-d", args.remote_parent + "/parrot-cohort-XXXXXXXX")).decode().strip()
    wrapper = remote_wrapper + "/runner"
    stack.callback(run, remote("rmdir", remote_wrapper))
    stack.callback(run, remote("rm", "-f", wrapper))
    run(remote("sh", "-ec", 'cat > "$1"; chmod 700 "$1"', "install", wrapper),
        f'#!/bin/sh\nexec docker exec {name} /runner "$@"\n'.encode())
    upload = lambda path, data: run(inside("sh", "-ec", 'umask 077; cat > "$1"', "upload", path), data)
    run(inside("mkdir", "/lab/target"))

    senders = {n: Sender(args, root, n, stack) for n in ("local", "remote")}
    local_dir = root / "target"
    local_dir.mkdir()
    local_runner = root / "runner"
    # Lose the first positive publication response. The marker is created
    # after the actual CLI returns, while the coordinator is still waiting.
    local_runner.write_text(
        '#!/bin/sh\nset -e\ncd ' + shlex.quote(str(root)) + '\n'
        + shlex.quote(str(args.local)) + ' "$@"\n'
        + 'for arg do if [ "$arg" = --publish ] && [ -f hold ]; then touch reply-pending; '
          'while [ -f hold ]; do sleep .05; done; fi; done\n')
    local_runner.chmod(0o700)
    plan = {}
    for key, s in senders.items():
        group = str(local_dir) if key == "local" else "/lab/target"
        m = (s.source / "remote.toml").read_text()
        require(m.count('"/lab/inbox"') == 1, m)
        m = m.replace('"/lab/inbox"', json.dumps(group + "/live/orders"))
        if key == "local":
            (root / "target.toml").write_text(m)
            for f in ("cert.pem", "key.pem", "ca.pem"):
                (root / f).write_bytes((s.source / f).read_bytes())
            plan[key] = dict(manifest=str(root / "target.toml"), runner=str(local_runner),
                transfers=str(root / "local.json"), directory=group)
        else:
            upload("/lab/target.toml", m.encode())
            for f in ("cert.pem", "key.pem", "ca.pem"):
                upload("/lab/" + f, (s.source / f).read_bytes())
            plan[key] = dict(manifest="/lab/target.toml", runner=wrapper, host=args.host,
                port=args.port, transfers="/lab/remote.json", directory=group)

    (root / "plan.json").write_text(json.dumps(plan))
    (root / "journal").mkdir()
    config = root / "ssh_config"
    config.write_text("Host *\n  ControlPath " + args.control + "\n")
    base = [sys.executable, Path(__file__).resolve().parents[1] / "tools/migrate_inbox_cohort.py",
        "--plan", root / "plan.json", "--journal", root / "journal", "--ssh-config", config]
    # A repeated JSON key would silently drop one target from the decision.
    (root / "plan.json").write_text('{"local":{},' + json.dumps(plan)[1:])
    run([*base, "prepare"], refusal=b"duplicate field")
    require(not (root / "journal/cohort.json").exists(), "started an ambiguous plan")
    (root / "plan.json").write_text(json.dumps(plan))
    tickets = json.loads(run([*base, "prepare"]))
    require(json.loads(run([*base, "prepare"])) == tickets, "unstable tickets")
    for key, s in senders.items():
        s.reply(tickets[key]["orders"])
    sealed = {k: s.event("install") for k, s in senders.items()}
    require(all((v["acked"], v["pending"]) == (1, 1) for v in sealed.values()), sealed)
    src = sealed["local"]
    (root / "local.json").write_text(json.dumps({"orders": {k: src[k] for k in ("snapshot", "receipt")}}))
    data = Path(sealed["remote"]["snapshot"]).read_bytes()
    upload("/lab/remote.json", json.dumps({"orders": dict(snapshot="/lab/input", receipt=sealed["remote"]["receipt"])}).encode())
    upload("/lab/input", data[:len(data)//2])
    refused = run([*base, "publish"], refusal=b"transfer digest mismatch")
    require((local_dir / "members/orders/inbox.state").is_file(), "local target never staged")
    require(not (local_dir / "live/orders").exists(), "early local publication")
    run(inside("test", "!", "-d", "/lab/target/live/orders"))
    journal = root / "journal/cohort.json"
    pending = json.loads(journal.read_text())
    require(pending["decision"] is None, "premature commit decision")
    member_id = str(uuid.uuid5(uuid.UUID(pending["attempt"]), "local"))
    proof = run([local_runner, "migrate-inbox-set", "--manifest", root / "target.toml", "--directory",
        local_dir, "--stage", root / "local.json", "--cohort", member_id]).decode().split()[1]
    damaged = root / "damaged-journal"
    damaged.mkdir()
    (damaged / "cohort.json").write_text(json.dumps({**pending, "decision": {"local": proof}}))
    run([*base, "--journal", damaged, "publish"], refusal=b"incomplete or invalid publication decision")
    require(not (local_dir / "live/orders").exists(), "partial decision published the first target")
    run([local_runner, "migrate-inbox-set", "--manifest", root / "target.toml", "--directory",
        local_dir, "--receive", root / "local.json"], refusal=b"different migration cohort")
    upload("/lab/input", data)
    (root / "hold").touch()
    controller = subprocess.Popen([*base, "publish"], stdout=subprocess.DEVNULL)
    stack.callback(terminate, controller)
    try:
        deadline = time.monotonic() + 20
        while not (root / "reply-pending").exists():
            require(controller.poll() is None and time.monotonic() < deadline, "missing publication")
            time.sleep(.03)
        controller.kill()
        require(controller.wait(timeout=10) == -signal.SIGKILL, "controller survived")
    finally:
        (root / "hold").unlink(missing_ok=True)
    decision = json.loads(journal.read_text())
    require(set(decision["decision"]) == set(plan) and decision["published"] == [], decision)
    require((local_dir / "live/orders/inbox.state").is_file(), "first publication missing")
    run(inside("test", "!", "-d", "/lab/target/live/orders"))
    local_app = subprocess.Popen([args.local, "run", "--manifest", "target.toml", "--bind",
        f"127.0.0.1:{senders['local'].port}"], cwd=root, stdout=subprocess.PIPE)
    stack.callback(terminate, local_app)
    require(local_app.stdout.readline().startswith(b"PARROT_APP_READY="), "local startup failed")
    senders["local"].reply("ready")
    local_back = senders["local"].event("return")
    require(local_back["acked"] == 2, local_back)
    # Recovery must use the durable decision even if source files have gone
    # and an application already owns the first published inbox.
    (root / "local.json").unlink()
    run(inside("rm", "/lab/input", "/lab/remote.json"))
    require(run([*base, "publish"]).splitlines()[-1] == b"cohort published", "resume failed")
    require(json.loads(journal.read_text())["published"] == list(plan), "missing publication")
    require(run([*base, "publish"]).strip() == b"cohort published", "replay failed")
    run(remote("docker", "exec", "-d", name, "sh", "-ec",
        'echo $$ > pid; exec /runner run --manifest target.toml --bind 127.0.0.1:0 >service.log 2>&1'))
    line = run(inside("timeout", "10", "sh", "-c", "until grep '^PARROT_APP_READY=' service.log; do sleep .05; done"))
    port = int(line.decode().strip().rsplit(":", 1)[1])
    forward = f"127.0.0.1:{senders['remote'].port}:127.0.0.1:{port}"
    tunnel = lambda op: run([*ssh, "-O", op, "-L", forward, "--", args.host])
    with ExitStack() as routes:
        tunnel("forward")
        routes.callback(tunnel, "cancel")
        senders["remote"].reply("ready")
        remote_back = senders["remote"].event("return")
    require(remote_back["acked"] == 2, remote_back)
    local_app.terminate()
    require(local_app.wait(timeout=10) == 0, "local stop failed")
    run(inside("sh", "-ec", 'p=$(cat pid); kill -TERM "$p"; timeout 10 sh -c '
        + shlex.quote('while kill -0 "$1" 2>/dev/null; do sleep .05; done') + ' stop "$p"'))
    final = {}
    for key, back in (("local", local_back), ("remote", remote_back)):
        cmd = ["migrate-inbox", "--manifest", plan[key]["manifest"], "--component", "orders", "--seal-for", back["ticket"]]
        response = run([local_runner, *cmd] if key == "local" else inside("/runner", *cmd)).decode().splitlines()
        snap = response[0].split(" ", 1)[1]
        Path(back["file"]).write_bytes(Path(snap).read_bytes() if key == "local" else run(inside("cat", snap)))
        s = senders[key]
        s.reply(response[1].split(" ", 1)[1])
        final[key] = s.event("verified")
        require(final[key] == dict(stage="verified", balance=47, revision=3, streams=1, acked=3), final)
        s.reply("done")
        require(s.proc.wait(timeout=15) == 0, key)
    return dict(local=platform.uname()._asdict(), remote=run(remote("uname", "-snrm")).decode().strip(),
        local_runner=hashlib.sha256(args.local.read_bytes()).hexdigest(),
        remote_runner=run(inside("sha256sum", "/runner")).decode().split()[0],
        refused=refused, decision_before_recovery=decision, controller_exit=controller.returncode, final=final)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for field in ("host", "control", "image", "runner"):
        parser.add_argument("--" + field, required=True)
    for field in ("test", "local"):
        parser.add_argument("--" + field, type=lambda s: Path(s).resolve(strict=True), required=True)
    parser.add_argument("--port", type=int, default=22)
    parser.add_argument("--remote-parent", default="/tmp")
    with tempfile.TemporaryDirectory(prefix="parrot-cohort-", dir="/tmp") as scratch, ExitStack() as stack:
        print(json.dumps(check(parser.parse_args(), Path(scratch), stack), indent=2))
