# SPDX-License-Identifier: AGPL-3.0-only
"""Run three Wire key generations between independent hosts using routed_two_host's SSH worker."""
from contextlib import contextmanager, nullcontext
import json
import os
from pathlib import Path
import signal
import subprocess
import tempfile

from live_wire_protection import TYPE
from routed_host_cli import host, manifest, wait_for
from routed_replay_cli import certificates
from routed_two_host import ADDRESS, identity, peer_process, provision, response


@contextmanager
def endpoint(stock, app, node, path, key):
    target = node == "target.test"
    serving = host(app, path, "--routed-component", "counter", "source.test", key) if target else nullcontext()
    with serving as running:
        def operate(command):
            action = command["action"]
            if action == "replace":
                staged = key.with_suffix(".next")
                with staged.open("xb") as stream:
                    os.fchmod(stream.fileno(), 0o600)
                    stream.write(bytes.fromhex(command["material"]))
                staged.replace(key)
                if target:
                    log = path.parent / "host.log"
                    before = log.stat().st_size
                    running[1].send_signal(signal.SIGHUP)
                    outcome = command["outcome"]
                    wait_for(lambda: outcome in log.read_bytes()[before:].decode(), log.read_text)
                return {"replaced": True}
            if target and action == "ledger":
                return {"ledger": (path.parent / "actor.log").read_text().splitlines()}
            if not target and action == "call":
                result = subprocess.run([stock, "routed-call", path, "hub.test", ADDRESS, key,
                                         command["mode"], TYPE, command["payload"], "15000"],
                                        capture_output=True, text=True, timeout=25)
                if result.returncode:
                    assert "Wire handshake authentication failed" in result.stderr, result.stderr
                    return {"denied": "Wire handshake authentication failed"}
                return json.loads(result.stdout)
            raise ValueError(f"unexpected {node} action {action}")
        yield operate


def worker(stock, app):
    import sys
    envelope = json.loads(sys.stdin.readline())
    node, scheme = envelope["node"], envelope["scheme"]
    assert node in ("source.test", "target.test") and scheme in ("tcp", "quic")
    with tempfile.TemporaryDirectory() as temp:
        root = Path(temp)
        key = provision(root, node, envelope)
        path = manifest(root, node, scheme, envelope["seed"])
        with endpoint(stock, app, node, path, key) as op:
            print(json.dumps({"ready": identity(stock, app), "seed": envelope["seed"]}), flush=True)
            for line in sys.stdin:
                command = json.loads(line)
                if command["action"] == "stop":
                    break
                print(json.dumps(op(command)), flush=True)
            else:
                raise RuntimeError("controller disconnected during rotation")
        finished = (path.parent / "actor.log").read_text().splitlines() if node == "target.test" else None
        print(json.dumps({"finished": finished}), flush=True)


def exercise(source, target, initial):
    materials = [os.urandom(32), os.urandom(32)]
    ledger = ["started"]
    steps = []
    value = 0

    def switch(op, material, outcome="Wire key reloaded"):
        assert op({"action": "replace", "material": material.hex(), "outcome": outcome}) == {"replaced": True}

    def send(label, mode, delta, allowed):
        nonlocal value
        result = source({"action": "call", "mode": mode, "payload": bytes([2 * delta]).hex()})
        if allowed:
            value += delta
            assert result == ({"completed": True} if mode == "tell" else
                              {"type_key": TYPE, "payload_hex": bytes([2 * value]).hex()}), result
            ledger.extend([f"handling {delta}", f"value {value}"])
        else:
            assert result == {"denied": "Wire handshake authentication failed"}, result
        actual = target({"action": "ledger"})["ledger"]
        assert actual == ledger, (label, actual, ledger)
        steps.append({"phase": label, "mode": mode, "delta": delta, "reply": result, "ledger": actual})

    middle, last = materials
    send("original", "tell", 1, True)
    switch(source, middle)
    send("sender-first-gap", "ask", 32, False)
    switch(target, b"short", "reload rejected")
    switch(source, initial)
    send("rejected-reload-kept-original", "ask", 2, True)
    switch(source, middle)
    switch(target, middle)
    send("middle-agreed", "tell", 3, True)
    switch(source, initial)
    send("original-retired", "tell", 32, False)
    switch(source, middle)
    send("middle-resumed", "ask", 4, True)
    switch(target, last)
    send("receiver-first-gap", "tell", 32, False)
    switch(source, last)
    send("final-agreed", "ask", 5, True)
    for name, stale in (("middle", middle), ("original", initial)):
        switch(source, stale)
        send(name + "-still-retired", "ask", 32, False)
    switch(source, last)
    send("final-value", "ask", 0, True)
    return steps, ledger + ["stopped", "disposed"]


def check_capture(path, scheme, steps):
    rows = [json.loads(line) for line in path.read_bytes().splitlines()]
    assert rows[-1]["end"]["complete"] and rows[-1]["end"]["stats"]["lost"] == 0
    expected = []
    for step in steps:
        # A successful call has a handshake and an authenticated business request.
        expected.extend([0x12] if "denied" in step["reply"] else [0x11, 0x11])
    legs = []
    for peer, direction, hop in [("source.test", "rx", 0), ("target.test", "tx", 1)]:
        pending = {}
        completed = []
        for row in rows:
            frame = row.get("frame")
            if not frame or frame["wire"]["peer_node"] != peer:
                continue
            wire = frame["wire"]
            correlation = (wire["connection"], frame["cid"])
            if (frame["frame_type"] == 0x10 and frame["path"] == ADDRESS
                    and frame["type_key"] == "bin:parrot.RoutedWire#v1"):
                assert wire["local_node"] == "hub.test" and wire["scheme"] == scheme
                assert wire["hop_count"] == hop and frame["dir"] == direction
                payload = bytes.fromhex(frame["payload_hex"])
                # Each relay rewrites the Wire reply-to prefix.
                start = 4 + int.from_bytes(payload[:4], "little")
                assert 4 <= start < len(payload) and correlation not in pending
                pending[correlation] = payload[start:]
            elif frame["frame_type"] in (0x11, 0x12) and correlation in pending:
                assert frame["dir"] != direction and wire["scheme"] == scheme
                completed.append((pending.pop(correlation), frame["frame_type"], frame["payload_hex"]))
        assert not pending and [r[1] for r in completed] == expected, peer
        legs.append(completed)
    assert legs[0] == legs[1], "Hub legs disagree on requests or replies"


def scenario(args, root, out, scheme, remote_node):
    out.mkdir()
    certificates(root)
    initial = os.urandom(32)
    hub = manifest(root, "hub.test", scheme)
    hub.write_text(hub.read_text().replace("bind='127.0.0.1:0'", f"bind='{args.listen}:0'"))
    with host(args.app, hub, "--record", out / "hub.jsonl") as (addr, _):
        assert addr.rsplit(":", 1)[0] == args.listen
        seed = f"{scheme}://hub.test@{addr}"
        local_node = "target.test" if remote_node == "source.test" else "source.test"
        key = root / "actor.key"
        key.write_bytes(initial)
        path = manifest(root, local_node, scheme, seed)
        envelope = {f: (root / remote_node / f).read_text() for f in ("cert.pem", "key.pem")}
        envelope.update(node=remote_node, seed=seed, scheme=scheme, pair=initial.hex())
        envelope["ca.pem"] = (root / "ca.pem").read_text()
        with endpoint(args.stock, args.app, local_node, path, key) as local:
            with peer_process(args.peer_command, envelope) as proc:
                ready = response(proc)
                assert ready["seed"] == seed

                def remote(command):
                    proc.stdin.write(json.dumps(command) + "\n")
                    proc.stdin.flush()
                    return response(proc)

                source, target = (remote, local) if remote_node == "source.test" else (local, remote)
                steps, expected = exercise(source, target, initial)
                final = remote({"action": "stop"})["finished"]
        ledger = final if remote_node == "target.test" else (path.parent / "actor.log").read_text().splitlines()
        assert ledger == expected
    local = identity(args.stock, args.app)
    assert ready["ready"]["host"] != local["host"]
    assert (hub.parent / "actor.log").read_text().splitlines() == ["started", "stopped", "disposed"]
    check_capture(out / "hub.jsonl", scheme, steps)
    receipt = {"controller": local, "peer": ready["ready"], "remote_node": remote_node, "seed": seed,
               "steps": steps, "final_ledger": ledger}
    (out / "receipt.json").write_text(json.dumps(receipt, indent=2) + "\n")
    print(scheme, remote_node, "6 deliveries, 5 authentication failures, final value 15", flush=True)
