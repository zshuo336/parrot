# SPDX-License-Identifier: AGPL-3.0-only
"""Check the live edges of a four-process protected route through two native Hubs."""
import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import time

from live_wire_protection import TYPE, application
from routed_host_cli import host, manifest
from routed_replay_cli import certificates

ACTOR = "parrot://target.test/user/counter"
PREFIX = "parrot://target.test/user"
FIRST = "hub.test"
SECOND = "second.test"


def capture(stock, app, root, scheme, evidence):
    certificates(root, extra_nodes=("other.test",), extra_hubs=(SECOND,))
    key = root / "endpoint.key"
    key.write_bytes(os.urandom(32))
    first = manifest(root, FIRST, scheme)
    paths = [root / "first.jsonl", root / "second.jsonl"]
    with host(app, first, "--record", paths[0]) as (first_addr, _):
        first_seed = f"{scheme}://{FIRST}@{first_addr}"
        second = manifest(root, SECOND, scheme, first_seed, hub=True)
        source = manifest(root, "source.test", scheme, first_seed)
        other = manifest(root, "other.test", scheme, first_seed)
        denied = subprocess.run([app, "run", "--manifest", source, "--publish-route-prefix", PREFIX],
                                capture_output=True, text=True, timeout=15)
        assert denied.returncode and "mTLS Hub or Border" in denied.stderr, denied.stderr
        assert not (source.parent / "actor.log").exists()
        with host(app, second, "--publish-route-prefix", PREFIX, "--record", paths[1]) as (second_addr, _):
            target = manifest(root, "target.test", scheme, f"{scheme}://{SECOND}@{second_addr}")
            with host(app, target, "--routed-component", "counter", "source.test", key):
                def call(address, mode, payload, origin=source):
                    return subprocess.run([stock, "routed-call", origin, FIRST, address, key, mode,
                                           TYPE, payload], capture_output=True, text=True, timeout=15)

                # A missing actor under the same published prefix distinguishes a
                # reachable worker from a relay that does not yet have a route.
                deadline = time.monotonic() + 20
                while True:
                    probe = call(PREFIX + "/readiness", "ask", "00")
                    assert probe.returncode, probe.stdout
                    if "Actor not found:" in probe.stderr and "/readiness" in probe.stderr:
                        break
                    assert "no route to target.test" in probe.stderr and time.monotonic() < deadline, probe.stderr
                    time.sleep(.1)
                denied = call(ACTOR, "ask", "10", other)
                assert denied.returncode and "Wire" in denied.stderr, denied.stderr
                for mode, payload, expected in [
                    ("tell", "04", {"completed": True}),
                    ("ask", "06", {"type_key": TYPE, "payload_hex": "0a"}),
                ]:
                    result = call(ACTOR, mode, payload)
                    assert result.returncode == 0, result.stderr
                    assert json.loads(result.stdout) == expected, result.stdout

    for path, hub, upstream, downstream, hop in [
        (paths[0], FIRST, "source.test", SECOND, 0),
        (paths[1], SECOND, FIRST, "target.test", 1),
    ]:
        rows = [json.loads(line) for line in path.read_bytes().splitlines()]
        assert rows[-1]["end"]["complete"] and rows[-1]["end"]["stats"]["lost"] == 0
        asks = [r["frame"] for r in rows if r.get("frame", {}).get("path") == ACTOR
                and "RoutedWire" in r["frame"]["type_key"] and r["frame"]["frame_type"] == 0x10]
        observed = [(f["dir"], f["wire"]["local_node"], f["wire"]["peer_node"], f["wire"]["hop_count"])
                    for f in asks]
        foreign = "other.test" if hub == FIRST else upstream
        assert observed == [("rx", hub, foreign, hop), ("tx", hub, downstream, hop + 1)] + [
            ("rx", hub, upstream, hop), ("tx", hub, downstream, hop + 1)] * 4, observed
    ledger = target.parent / "actor.log"
    assert ledger.read_text().splitlines() == ["started", "handling 2", "value 2", "handling 3",
                                              "value 5", "stopped", "disposed"]
    for relay in (first, second):
        assert (relay.parent / "actor.log").read_text().splitlines() == ["started", "stopped", "disposed"]
    if evidence:
        evidence.mkdir()
        for path in [*paths, ledger]:
            shutil.copyfile(path, evidence / path.name)
    print(f"{scheme}: both Hubs recorded adjacent peers and hops; endpoint handled 2 and 3 exactly once")
    verify_replay(app, root, paths, key, ledger, evidence)


def verify_replay(app, root, paths, key, ledger, evidence):
    def replay(name, first, rest, direction="rx", error=None):
        dest = root / name
        fresh = application(dest, "fresh")
        report = dest / "report.json"
        result = subprocess.run([app, "replay", "--manifest", fresh, "--input", first,
                                 "--report", report, "--select-routed-wire", FIRST, "source.test",
                                 ACTOR, key, "--direction", direction, *rest],
                                text=True, capture_output=True, timeout=20)
        if error:
            assert result.returncode and error in result.stderr, result.stderr
            assert not report.exists() and not (dest / "actor.log").exists()
            print(name, result.stderr.strip())
            return
        assert result.returncode == 0, result.stderr
        data = json.loads(report.read_bytes())
        assert data["status"] == "succeeded" and data["delivered"] == 2
        assert [(r["type_key"], r["payload_hex"]) for r in data["replies"]] == [
            ("parrot:completion#v1", ""), (TYPE, "0a")]
        observed = paths[0 if direction == "rx" else 1]
        requests = [row["frame"] for line in observed.read_bytes().splitlines()
                    if (row := json.loads(line)).get("frame", {}).get("path") == ACTOR
                    and row["frame"]["dir"] == direction and row["frame"]["frame_type"] == 0x10]
        assert [(r["seq"], r["cid"]) for r in data["replies"]] == [
            (r["seq"], r["cid"]) for r in requests[-4:][1::2]]
        assert (dest / "actor.log").read_bytes() == ledger.read_bytes()
        if evidence:
            shutil.copyfile(report, evidence / (name + ".json"))
            shutil.copyfile(dest / "actor.log", evidence / (name + ".log"))
        print(name, "matched both business replies, edge identities and the online actor journal")

    args = ["--next-routed-hub", SECOND, paths[1]]
    replay("replay-rx", paths[0], args)
    replay("replay-tx", paths[0], args, "tx")
    replay("missing-hub", paths[0], [], error="routed")
    replay("swapped-files", paths[1], ["--next-routed-hub", SECOND, paths[0]], error="identity mismatch")
    # Change both halves of one second-Hub correlation. It remains internally
    # consistent; only the first Hub's observation can detect the discrepancy.
    rows = [json.loads(line) for line in paths[1].read_bytes().splitlines()]
    frames = [r["frame"] for r in rows if "frame" in r]
    request = next(f for f in reversed(frames) if f["path"] == ACTOR and f["dir"] == "rx" and f["frame_type"] == 0x10)
    pair = [f for f in frames if f["wire"]["connection"] == request["wire"]["connection"]
            and f["cid"] == request["cid"] and f["frame_type"] in (0x10, 0x11)]
    assert len(pair) == 2
    for f in pair:
        f["cid"] = 2**63 + 17
    changed = root / "changed.jsonl"
    changed.write_text("".join(json.dumps(row) + "\n" for row in rows))
    replay("different-link-cid", paths[0], ["--next-routed-hub", SECOND, changed],
           error="adjacent Hub recordings disagree")


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("Python assertions required")
    parser = argparse.ArgumentParser()
    parser.add_argument("stock", type=Path)
    parser.add_argument("app", type=Path)
    parser.add_argument("--evidence", type=Path, default=os.environ.get("PARROT_MULTIHUB_EVIDENCE"))
    args = parser.parse_args()
    if args.evidence:
        args.evidence.mkdir(parents=True, exist_ok=True)
    for scheme in ("tcp", "quic"):
        with tempfile.TemporaryDirectory() as directory:
            capture(args.stock.resolve(), args.app.resolve(), Path(directory), scheme,
                    args.evidence / scheme if args.evidence else None)
