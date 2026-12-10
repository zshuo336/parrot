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
                "PARROT_TEST_CROSSHOST_INITIAL": "19" if name == "remote" else "11",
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


def stop_linux(inside):
    run(inside("sh", "-ec", 'p=$(cat pid); kill -TERM "$p"; timeout 10 sh -c '
        + shlex.quote('while kill -0 "$1" 2>/dev/null; do sleep .05; done') + ' stop "$p"'))


def verify_readback(member, event):
    # The two receivers apply 31 and 5 to distinct opening balances (11 and 19).
    expected = {"local": 47, "remote": 55}[member]
    require(event == dict(stage="verified", balance=expected, revision=3, streams=1, acked=3),
            f"{member} expected balance {expected} at revision 3, got {event}")


def joint_return(args, root, stack, plan, base, senders, inside, upload, remote, name, ssh):
    back_dir = root / "back"
    back_dir.mkdir()
    run(inside("mkdir", "/lab/back"))
    wrapper = root / "back-runner"
    marker = root / "no-converter"
    wrapper.write_text('#!/bin/sh\nset -e\ncd ' + shlex.quote(str(root)) + '\nif test -f no-converter; then exec '
        + shlex.quote(str(args.stock_local)) + ' "$@"; fi\nexec ' + shlex.quote(str(args.local)) + ' "$@"\n')
    wrapper.chmod(0o700)
    reverse = {}
    for key, s in senders.items():
        dest = "remote" if key == "local" else "local"
        peer = dict(plan[dest])
        group = "/lab/back" if dest == "remote" else str(back_dir)
        m = (s.source / "rollback-template.toml").read_text()
        require(m.count('"/rollback/live/orders"') == 1, m)
        m = m.replace('"/rollback/live/orders"', json.dumps(group + "/live/orders"))
        if dest == "remote":
            upload("/lab/back.toml", m.encode())
            peer.update(manifest="/lab/back.toml", transfers="/lab/return.json")
        else:
            (root / "back.toml").write_text(m)
            peer.update(manifest=str(root / "back.toml"), runner=str(wrapper), transfers=str(root / "return.json"))
        peer.update(directory=group, source={k:v for k,v in plan[key].items() if k != "transfers"})
        reverse[key] = peer
    rev_plan = root / "reverse.json"
    rev_plan.write_text(json.dumps(reverse))
    journal = root / "reverse-journal"
    journal.mkdir()
    reverse_cli = [*base, "--plan", rev_plan, "--journal", journal]
    tickets = json.loads(run([*reverse_cli, "prepare"]))
    run([*reverse_cli, "seal"], refusal=b"owner lock")
    first = Path(plan["local"]["directory"])
    require(not (first / "live/orders").exists() and (first / "members/orders/inbox.state").is_file(), "partial seal")
    require(not list((first / "members/orders").glob("inbox.sealed-*")), "sealed before all fences")
    require(json.loads((journal / "cohort.json").read_text()).get("exports") is None, "premature exports")
    run([*reverse_cli, "publish"], refusal=b"finish sealing all source groups first")
    stop_linux(inside)
    exports = json.loads(run([*reverse_cli, "seal"]))
    require(exports == json.loads(run([*reverse_cli, "seal"])), "unstable seals")
    saved = json.loads((journal / "cohort.json").read_text())
    damaged = root / "damaged-return"
    damaged.mkdir()
    for wrong, message in [({"local": exports["local"]}, b"incomplete source exports"),
                           ({"local": exports["remote"], "remote": exports["local"]}, b"invalid source transfer")]:
        (damaged / "cohort.json").write_text(json.dumps({**saved, "exports": wrong}))
        run([*reverse_cli, "--journal", damaged, "publish"], refusal=message)
    for s in senders.values():
        s.reply("queue")
        pending = s.event("pending")
        require((pending["acked"], pending["pending"]) == (2, 1), pending)
    for key, target in reverse.items():
        item = dict(exports[key]["orders"])
        require(item["receipt"].startswith(tickets[key]["orders"] + ":"), item)
        if key == "local":
            upload("/lab/return.snapshot", Path(item["snapshot"]).read_bytes())
            item["snapshot"] = "/lab/return.snapshot"
            upload(target["transfers"], json.dumps({"orders":item}).encode())
        else:
            snap = root / "return.snapshot"
            snap.write_bytes(run(inside("cat", item["snapshot"])))
            item["snapshot"] = str(snap)
            Path(target["transfers"]).write_text(json.dumps({"orders":item}))
    marker.touch()
    denied = run([*reverse_cli, "publish"], refusal=b"no state migration linked")
    run(inside("test", "-f", "/lab/back/members/orders/inbox.state"))
    run(inside("test", "!", "-d", "/lab/back/live/orders"))
    require(not (back_dir / "live/orders").exists(), "old format partially published")
    require(json.loads((journal / "cohort.json").read_text())["decision"] is None, "decided before conversion")
    marker.unlink()
    require(run([*reverse_cli, "publish"]).strip().endswith(b"cohort published"), "reverse publication failed")
    for f in ("cert.pem", "key.pem", "ca.pem"):
        upload("/lab/" + f, (senders["local"].source / f).read_bytes())
        (root / f).write_bytes((senders["remote"].source / f).read_bytes())
    mac = subprocess.Popen([args.old_local, "run", "--manifest", "back.toml", "--bind",
        f"127.0.0.1:{senders['remote'].port}"], cwd=root, stdout=subprocess.PIPE)
    stack.callback(terminate, mac)
    require(mac.stdout.readline().startswith(b"PARROT_APP_READY="), "old Mac runner failed")
    run(remote("docker", "exec", "-d", name, "sh", "-ec",
        'echo $$ > pid; exec /old run --manifest back.toml --bind 127.0.0.1:0 >back.log 2>&1'))
    line = run(inside("timeout", "10", "sh", "-c", "until grep '^PARROT_APP_READY=' back.log; do sleep .05; done"))
    port = int(line.decode().strip().rsplit(":", 1)[1])
    forward = f"127.0.0.1:{senders['local'].port}:127.0.0.1:{port}"
    with ExitStack() as routes:
        run([*ssh, "-O", "forward", "-L", forward, "--", args.host])
        routes.callback(run, [*ssh, "-O", "cancel", "-L", forward, "--", args.host])
        for s in senders.values():
            s.reply("ready")
        readback = {k:s.event("readback") for k,s in senders.items()}
        require(all(v["acked"] == 3 for v in readback.values()), readback)
    mac.terminate()
    require(mac.wait(timeout=10) == 0, "old Mac stop failed")
    stop_linux(inside)
    final = {}
    for key, s in senders.items():
        data = (run(inside("cat", "/lab/back/live/orders/inbox.state")) if key == "local"
                else (back_dir / "live/orders/inbox.state").read_bytes())
        Path(readback[key]["file"]).write_bytes(data)
        s.reply("copied")
        final[key] = s.event("verified")
        verify_readback(key, final[key])
        s.reply("done")
        require(s.proc.wait(timeout=15) == 0, key)
    return final, dict(decision=json.loads((journal/"cohort.json").read_text())["decision"],
        downgrade_refusal=denied, pending_per_wal=1, old_local=hashlib.sha256(args.old_local.read_bytes()).hexdigest(),
        old_linux=run(inside("sha256sum", "/old")).decode().split()[0])


def check(args, root, stack):
    root = root.resolve()
    ssh = ["ssh", "-S", args.control, "-o", "BatchMode=yes", "-p", str(args.port)]
    remote = lambda *cmd: [*ssh, "--", args.host, shlex.join(cmd)]
    name = "parrot-cohort-" + uuid.uuid4().hex
    inside = lambda *cmd: remote("docker", "exec", "-i", name, *cmd)
    run(remote("docker", "run", "-d", "--rm", "--name", name, "--network", "host",
        "--read-only", "--tmpfs", "/lab:mode=0700", "-w", "/lab",
        "--mount", f"type=bind,source={args.runner},target=/runner,readonly",
        *(["--mount", f"type=bind,source={args.old_runner},target=/old,readonly"] if args.old_runner else []),
        "--entrypoint", "sleep", args.image, "300"))
    stack.callback(run, remote("docker", "rm", "-f", name))
    remote_wrapper = run(remote("mktemp", "-d", args.remote_parent + "/parrot-cohort-XXXXXXXX")).decode().strip()
    wrapper = remote_wrapper + "/runner"
    stack.callback(run, remote("rmdir", remote_wrapper))
    stack.callback(run, remote("rm", "-f", wrapper))
    run(remote("sh", "-ec", 'cat > "$1"; chmod 700 "$1"', "install", wrapper),
        f'#!/bin/sh\nexec docker exec -i {name} /runner "$@"\n'.encode())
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
    ready = "cohort" if args.old_runner else "ready"
    senders["local"].reply(ready)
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
        senders["remote"].reply(ready)
        remote_back = senders["remote"].event("return")
    require(remote_back["acked"] == 2, remote_back)
    local_app.terminate()
    require(local_app.wait(timeout=10) == 0, "local stop failed")
    report = dict(local=platform.uname()._asdict(), remote=run(remote("uname", "-snrm")).decode().strip(),
        local_runner=hashlib.sha256(args.local.read_bytes()).hexdigest(),
        remote_runner=run(inside("sha256sum", "/runner")).decode().split()[0],
        refused=refused, decision_before_recovery=decision, controller_exit=controller.returncode)
    if args.old_runner:
        report["final"], report["rollback"] = joint_return(args, root, stack, plan, base, senders,
            inside, upload, remote, name, ssh)
        return report
    stop_linux(inside)
    final = {}
    for key, back in (("local", local_back), ("remote", remote_back)):
        cmd = ["migrate-inbox", "--manifest", plan[key]["manifest"], "--component", "orders", "--seal-for", back["ticket"]]
        response = run([local_runner, *cmd] if key == "local" else inside("/runner", *cmd)).decode().splitlines()
        snap = response[0].split(" ", 1)[1]
        Path(back["file"]).write_bytes(Path(snap).read_bytes() if key == "local" else run(inside("cat", snap)))
        s = senders[key]
        s.reply(response[1].split(" ", 1)[1])
        final[key] = s.event("verified")
        verify_readback(key, final[key])
        s.reply("done")
        require(s.proc.wait(timeout=15) == 0, key)
    return dict(report, final=final)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for field in ("host", "control", "image", "runner"):
        parser.add_argument("--" + field, required=True)
    for field in ("test", "local"):
        parser.add_argument("--" + field, type=lambda s: Path(s).resolve(strict=True), required=True)
    parser.add_argument("--port", type=int, default=22)
    parser.add_argument("--remote-parent", default="/tmp")
    parser.add_argument("--old-runner", help="archived old binary on the SSH host for joint rollback")
    parser.add_argument("--old-local", type=Path, help="archived old binary on the local host")
    parser.add_argument("--stock-local", type=Path, help="current stock CLI without a downgrade converter")
    args = parser.parse_args()
    if any((args.old_runner,args.old_local,args.stock_local)) and not all((args.old_runner,args.old_local,args.stock_local)):
        parser.error("joint rollback requires --old-runner, --old-local and --stock-local")
    with tempfile.TemporaryDirectory(prefix="parrot-cohort-", dir="/tmp") as scratch, ExitStack() as stack:
        print(json.dumps(check(args, Path(scratch), stack), indent=2))
