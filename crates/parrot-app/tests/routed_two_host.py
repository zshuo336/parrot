# SPDX-License-Identifier: AGPL-3.0-only
"""Two-host test. The peer command runs this file in worker mode over stdin/stdout."""
import argparse
from collections import Counter
from contextlib import contextmanager, ExitStack
import hashlib
import ipaddress
import json
import os
from pathlib import Path
import platform
import selectors
import subprocess
import sys
import tempfile

from live_wire_protection import TYPE, application
from routed_host_cli import host, manifest
from routed_replay_cli import certificates

ADDRESS = "parrot://target.test/user/counter"
LEDGER = ["started", "handling 2", "value 2", "handling 3", "value 5", "stopped", "disposed"]


def identity(stock, app):
    return {"host": platform.node(), "system": platform.system(), "machine": platform.machine(),
            "pid": os.getpid(), "sha256": {p.name: hashlib.sha256(p.read_bytes()).hexdigest()
                                            for p in (stock, app)}}


def calls(stock, source, key):
    replies = []
    for mode, payload in [("tell", "04"), ("ask", "06")]:
        result = subprocess.run([stock, "routed-call", source, "hub.test", ADDRESS, key, mode, TYPE, payload,
                                 "15000"], capture_output=True, timeout=20, text=True)
        assert result.returncode == 0, result.stderr
        replies.append(json.loads(result.stdout))
    assert replies == [{"completed": True}, {"type_key": TYPE, "payload_hex": "0a"}], replies
    return replies


def provision(root, node, envelope):
    (root/node).mkdir()
    for name in ("cert.pem", "key.pem"):
        (root/node/name).write_text(envelope[name])
    (root/"ca.pem").write_text(envelope["ca.pem"])
    key = root/"actor.key"
    key.write_bytes(bytes.fromhex(envelope["pair"]))
    return key


def worker(stock, app):
    envelope = json.loads(sys.stdin.readline())
    node, seed, scheme = (envelope[k] for k in ("node", "seed", "scheme"))
    assert node in ("source.test", "target.test") and scheme in ("tcp", "quic")
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        key = provision(root, node, envelope)
        path = manifest(root, node, scheme, seed)
        receipt = {"peer": identity(stock, app), "seed": seed, "node": node}
        if node == "source.test":
            receipt["calls"] = calls(stock, path, key)
        else:
            with host(app, path, "--routed-component", "counter", "source.test", key):
                print(json.dumps({"ready": node}), flush=True)
                if sys.stdin.readline().strip() != "stop":
                    raise RuntimeError("controller disconnected")
            receipt["ledger"] = (path.parent/"actor.log").read_text().splitlines()
        print(json.dumps(receipt), flush=True)


@contextmanager
def peer_process(command, envelope):
    proc = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
    try:
        proc.stdin.write(json.dumps(envelope) + "\n")
        proc.stdin.flush()
        yield proc
    finally:
        proc.stdin.close()
        try:
            status = proc.wait(25)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()
            raise
        finally:
            proc.stdout.close()
        if status:
            raise RuntimeError(f"peer command exited {status}")


def response(proc):
    with selectors.DefaultSelector() as selector:
        selector.register(proc.stdout, selectors.EVENT_READ)
        if not selector.select(45):
            raise TimeoutError("no response from peer")
    line = proc.stdout.readline()
    if not line:
        raise RuntimeError("peer exited without a receipt")
    return json.loads(line)


def scenario(args, root, out, scheme, node):
    out.mkdir()
    certificates(root)
    key = root/"actor.key"
    key.write_bytes(os.urandom(32))
    hub = manifest(root, "hub.test", scheme)
    hub.write_text(hub.read_text().replace("bind='127.0.0.1:0'", f"bind='{args.listen}:0'"))
    capture = out/"hub.jsonl"
    with host(args.app, hub, "--record", capture) as (addr, _):
        assert addr.rsplit(":", 1)[0] == args.listen
        seed = f"{scheme}://hub.test@{addr}"
        # Only the selected worker identity receives its private credential.
        envelope = {f: (root/node/f).read_text() for f in ("cert.pem","key.pem")}
        envelope.update(node=node, scheme=scheme, seed=seed, pair=key.read_bytes().hex())
        envelope["ca.pem"] = (root/"ca.pem").read_text()
        with ExitStack() as stack:
            if node == "source.test":
                target = manifest(root, "target.test", scheme, seed)
                stack.enter_context(host(args.app, target, "--routed-component", "counter", "source.test", key))
            proc = stack.enter_context(peer_process(args.peer_command, envelope))
            if node == "target.test":
                assert response(proc) == {"ready": node}
                replies = calls(args.stock, manifest(root,"source.test",scheme,seed), key)
                proc.stdin.write("stop\n")
                proc.stdin.flush()
            remote = response(proc)
            assert remote["node"] == node and remote["seed"] == seed
    local = identity(args.stock, args.app)
    assert remote["peer"]["host"] != local["host"], "expected two distinct hosts"
    if node == "source.test":
        replies = remote["calls"]
        ledger = (target.parent/"actor.log").read_text().splitlines()
    else:
        ledger = remote["ledger"]
    assert ledger == LEDGER
    hub_ledger = (hub.parent/"actor.log").read_text().splitlines()
    assert hub_ledger == ["started","stopped","disposed"]
    (out/"hub.log").write_text("\n".join(hub_ledger) + "\n")
    (out/"target.log").write_text("\n".join(ledger) + "\n")
    rows = [json.loads(line) for line in capture.read_bytes().splitlines()]
    end = rows[-1]["end"]
    assert end["complete"] and end["stats"]["lost"] == 0
    frames = [row["frame"] for row in rows if "frame" in row and "RoutedWire" in row["frame"]["type_key"]]
    assert len(frames) == 16 and all(f["wire"]["scheme"] == scheme for f in frames)
    legs = Counter((f["wire"]["peer_node"], f["dir"], f["frame_type"]) for f in frames)
    assert legs == {("source.test", "rx", 16): 4, ("source.test", "tx", 17): 4,
                    ("target.test", "tx", 16): 4, ("target.test", "rx", 17): 4}, legs

    for direction in ("rx","tx"):
        fresh = application(root/direction, "fresh")
        report = out/(direction + ".json")
        replay = subprocess.run([args.app,"replay","--manifest",fresh,"--input",capture,"--report",report,
                                 "--routed-wire","hub.test","source.test",ADDRESS,key,"--direction",direction],
                                capture_output=True,text=True,timeout=20)
        assert replay.returncode == 0, replay.stderr
        data = json.loads(report.read_bytes())
        assert data["delivered"] == 2 and data["status"] == "succeeded"
        assert [(r["type_key"],r["payload_hex"]) for r in data["replies"]] == [
            ("parrot:completion#v1",""),(TYPE,"0a")]
        replay_ledger = (fresh.parent/"actor.log").read_text()
        assert replay_ledger.splitlines() == ledger
        (out/(direction + ".log")).write_text(replay_ledger)
    receipt = {"controller":local,"peer":remote["peer"],"peer_node":node,"hub_endpoint":seed,
               "calls":replies,"target_ledger":ledger,"carrier_frames":len(frames),"capture_end":end}
    (out/"receipt.json").write_text(json.dumps(receipt,indent=2)+"\n")
    print(scheme, node, "target = 5; Hub carrier frames = 16; rx and tx replay matched", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--stock",type=Path,required=True)
    parser.add_argument("--app",type=Path,required=True)
    parser.add_argument("--worker",action="store_true")
    parser.add_argument("--rotate", action="store_true", help="exercise independent three-generation key rotation")
    parser.add_argument("--listen")
    parser.add_argument("--out",type=Path)
    parser.add_argument("--peer-command",nargs=argparse.REMAINDER)
    args=parser.parse_args()
    if args.rotate:
        from routed_two_host_rotation import scenario as run_scenario, worker as run_worker
    else:
        run_scenario, run_worker = scenario, worker
    if args.worker:
        run_worker(args.stock,args.app)
        return
    if not args.listen or not args.out or not args.peer_command:
        parser.error("controller requires --listen, --out and --peer-command")
    ip = ipaddress.IPv4Address(args.listen)
    if ip.is_loopback or ip.is_unspecified:
        parser.error("--listen must be the controller's peer-reachable IPv4 interface")
    args.out.mkdir()
    for scheme in ("tcp","quic"):
        for node in ("target.test","source.test"):
            with tempfile.TemporaryDirectory() as temp:
                run_scenario(args,Path(temp),args.out/(scheme+"-"+node),scheme,node)


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("Python assertions required")
    main()
