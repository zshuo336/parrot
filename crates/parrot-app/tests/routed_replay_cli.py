# SPDX-License-Identifier: AGPL-3.0-only
"""Replay a real two-link Hub recording through a fresh application process."""
import copy
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile

from live_wire_protection import application


def certificates(root, extra_nodes=(), extra_hubs=()):
    def openssl(*args):
        subprocess.run(["openssl", *args], cwd=root, check=True, capture_output=True, timeout=20)

    openssl("req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256",
            "-nodes", "-keyout", "ca.key", "-out", "ca.pem", "-days", "2", "-subj", "/CN=Replay CA",
            "-addext", "basicConstraints=critical,CA:TRUE")
    for node in ("source.test", "hub.test", "target.test", *extra_nodes, *extra_hubs):
        (root / node).mkdir()
        subject = "/CN=" + node + ("/OU=parrot-role:hub" if node in ("hub.test", *extra_hubs) else "")
        openssl("req", "-new", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256", "-nodes",
                "-keyout", node + "/key.pem", "-out", node + "/req.pem", "-subj", subject)
        (root / node / "ext").write_text(f"subjectAltName=DNS:{node}\nextendedKeyUsage=serverAuth,clientAuth\n")
        openssl("x509", "-req", "-in", node + "/req.pem", "-CA", "ca.pem", "-CAkey", "ca.key",
                "-CAcreateserial", "-out", node + "/cert.pem", "-days", "2", "-extfile", node + "/ext")


def run(binary, root):
    certificates(root)
    key, other = root / "active.key", root / "different.key"
    for file in (key, other):
        file.write_bytes(os.urandom(32))
    capture = root / "hub.jsonl"
    subprocess.run([binary, "capture-routed", capture, root, key], check=True, timeout=30)
    rows = [json.loads(line) for line in capture.read_bytes().splitlines()]
    carrier = [r["frame"] for r in rows if "frame" in r and "RoutedWire" in r["frame"]["type_key"]]
    assert len(carrier) == 16 and rows[-1]["end"]["complete"]
    evidence = os.environ.get("PARROT_ROUTED_REPLAY_EVIDENCE")
    if evidence:
        Path(evidence).mkdir()
        shutil.copyfile(capture, Path(evidence) / "hub.jsonl")

    def replay(name, path, direction, active_key, *, extra=(), error=None):
        work = root / name
        manifest = application(work, "fresh")
        report = work / "report.json"
        result = subprocess.run([binary, "replay", "--manifest", manifest, "--input", path,
                                 "--report", report, "--routed-wire", "hub.test", "source.test",
                                 "parrot://target.test/user/counter", active_key, "--direction", direction,
                                 *extra], capture_output=True, text=True, timeout=20)
        ledger = work / "actor.log"
        if error:
            assert result.returncode and error in result.stderr, result.stderr
            assert not ledger.exists() and not report.exists()
        else:
            assert result.returncode == 0, result.stderr
            data = json.loads(report.read_bytes())
            assert data["status"] == "succeeded" and data["delivered"] == 2
            requests = [r for r in carrier if r["dir"] == direction and r["path"].endswith("/user/counter")
                        and r["wire"]["peer_node"] == ("source.test" if direction == "rx" else "target.test")]
            assert len(requests) == 4
            assert [(r["seq"], r["cid"], r["type_key"], r["payload_hex"]) for r in data["replies"]] == [
                (requests[1]["seq"], requests[1]["cid"], "parrot:completion#v1", ""),
                (requests[3]["seq"], requests[3]["cid"], "bin:example.ReplayCount#v1", "0a"),
            ]
            assert ledger.read_text().splitlines() == ["started", "handling 2", "value 2", "handling 3",
                                                       "value 5", "stopped", "disposed"]
            if evidence:
                shutil.copyfile(report, Path(evidence) / (name + ".json"))
                shutil.copyfile(ledger, Path(evidence) / (name + ".log"))
        print(name, result.stderr.strip() if error else "2 deliveries, TELL receipt and ASK reply, counter = 5")

    replay("rx", capture, "rx", key)
    replay("tx", capture, "tx", other, extra=("--wire-archive-key", key))
    replay("wrong-key", capture, "rx", other, error="Wire")
    replay("wrong-target", capture, "rx", key, extra=("--target-node", "other.test"), error="conflicts")

    def save(name, contents):
        path = root / (name + ".jsonl")
        path.write_text("".join(json.dumps(r) + "\n" for r in contents))
        return path

    # Change both copies of the final encrypted reply. Matching legs alone must
    # not authenticate it, even though all earlier calls are intact.
    damaged = copy.deepcopy(rows)
    for row in damaged:
        frame = row.get("frame", {})
        if frame.get("seq") in [r["seq"] for r in carrier[-2:]]:
            payload = bytearray.fromhex(frame["payload_hex"])
            payload[-1] ^= 1
            frame["payload_hex"] = payload.hex()
    replay("damaged-reply", save("damaged", damaged), "rx", key, error="auth")

    # Remove an entire forwarded RPC and keep the capture envelope consistent.
    omit = {carrier[-3]["seq"], carrier[-2]["seq"]}
    missing = [copy.deepcopy(r) for r in rows if r.get("frame", {}).get("seq") not in omit]
    for n, row in enumerate(missing[1:-1], start=rows[1]["frame"]["seq"]):
        row["frame"]["seq"] = n
    end = missing[-1]["end"]
    end["written"] -= 2
    for field in ("queued", "observed"):
        end["stats"][field] -= 2
    replay("missing-leg", save("missing", missing), "rx", key, error="missing forwarded")


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("Python assertions required")
    with tempfile.TemporaryDirectory() as directory:
        run(Path(sys.argv[1]).resolve(), Path(directory))
