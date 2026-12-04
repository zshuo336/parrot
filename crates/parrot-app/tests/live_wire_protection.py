# SPDX-License-Identifier: AGPL-3.0-only
"""Exercise the protected Rust process as an accepting endpoint and a dialer."""
import asyncio
from contextlib import contextmanager
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tempfile
import time

from parrot_protocol import wire
from parrot_protocol.loopback_client import exchange
from parrot_protocol.wire_protection import WireProtection

TYPE = "bin:example.ReplayCount#v1"


def application(directory, node, seed=None):
    directory.mkdir()
    manifest = directory / "app.toml"
    manifest.write_text(
        "name='protected-counter'\nversion='1.0.0'\n[[components]]\nname='counter'\nengine='parrot'\n"
        "artifact={ Props={ factory='example.replay-counter' } }\n[components.config]\n"
        f"journal={json.dumps(str(directory / 'actor.log'))}\n[config_overlay.remote.node]\n"
        f"node_id={json.dumps(node)}\nscheme='tcp'\nbind='127.0.0.1:0'\n"
        + (f"seeds=[{json.dumps(seed)}]\n" if seed else "")
    )
    return manifest


@contextmanager
def listen(binary, directory, key, record):
    manifest = application(directory, "server")
    ready = directory / "ready"
    args = [binary, "run", "--manifest", manifest, "--wire-peer", "client", key]
    if record:
        args.extend(["--record", directory / "capture.jsonl"])
    with (directory / "process.log").open("w") as log:
        host = subprocess.Popen(args, env=dict(os.environ, PARROT_APP_READY_FILE=str(ready)),
                                stdout=log, stderr=log)
        try:
            deadline = time.monotonic() + 15
            while not ready.exists():
                assert host.poll() is None and time.monotonic() < deadline, (directory / "process.log").read_text()
                time.sleep(.02)
            yield ready.read_text().strip(), host
        finally:
            if host.poll() is None:
                host.send_signal(signal.SIGTERM)
            try:
                assert host.wait(15) == 0, (directory / "process.log").read_text()
            except subprocess.TimeoutExpired:
                host.kill()
                host.wait()
                raise


def run(binary, root):
    def command(*args):
        result = subprocess.run([binary, *args], capture_output=True, text=True, timeout=20)
        assert result.returncode == 0, result.stderr

    key = root / "pair.key"
    key.write_bytes(os.urandom(32))
    client = WireProtection("server", key)
    wrong = root / "wrong.key"
    wrong.write_bytes(os.urandom(32))
    ask = wire.Frame(wire.FT_ASK, 17, "/user/counter", TYPE, wire.with_reply_to_prefix("", b"\x06"))
    def call(endpoint, request, protection, node="client"):
        return asyncio.run(asyncio.wait_for(exchange(int(endpoint.rsplit(":", 1)[1]), request,
                           node_id=node, protection=protection), 5))

    rejected = root / "rejected"
    with listen(binary, rejected, key, False) as (endpoint, _):
        for protection, node in [(WireProtection("server", wrong), "client"), (client, "stranger"), (None, "client")]:
            try:
                call(endpoint, ask, protection, node)
            except (ConnectionError, RuntimeError, ValueError):
                pass
            else:
                raise AssertionError("unauthorized handshake returned a reply")
        assert (rejected / "actor.log").read_text() == "started\n"
    print("wrong key, wrong identity, unprotected client: zero handler calls")

    server = root / "server"
    with listen(binary, server, key, True) as (endpoint, _):
        tell = wire.Frame(wire.FT_TELL, 16, "/user/counter", TYPE, b"\x0e", wire.FLAG_TELL_ACK)
        receipt = call(endpoint, tell, client)
        assert (receipt.ft, receipt.type_key, receipt.payload) == (wire.FT_REPLY, wire.TELL_COMPLETION_KEY, b"")
        response = call(endpoint, ask, client)
        assert (response.ft, response.cid, response.payload) == (wire.FT_REPLY, 17, b"\x14")
        sender = application(root / "dialer", "client", f"tcp://server@{endpoint}")
        original = root / "original.jsonl"
        command("capture", original)
        report = root / "dialer.json"
        command("replay", "--manifest", sender, "--input", original, "--report", report,
                "--remote-node", "server", "--target-node", "capture-server", "--wire-peer", "server", key)
        replies = json.loads(report.read_bytes())
        assert replies["delivered"] == 3 and [r["payload_hex"] for r in replies["replies"]] == ["18", "1e", "26"]
    expected = ["started", "handling 7", "value 7", "handling 3", "value 10",
                "handling 2", "value 12", "handling 3", "value 15", "handling 4", "value 19", "stopped", "disposed"]
    assert (server / "actor.log").read_text().splitlines() == expected
    records = [json.loads(line) for line in (server / "capture.jsonl").read_bytes().splitlines()]
    assert records[-1]["end"]["complete"] and records[-1]["end"]["stats"]["lost"] == 0
    for entry in records[1:-1]:
        row = entry["frame"]
        protected = row["wire"]["flags"] & wire.FLAG_APP_ENCRYPTED
        assert bool(protected) == (row["frame_type"] not in (wire.FT_HANDSHAKE, wire.FT_HANDSHAKE_ACK))
    local = application(root / "fresh", "fresh")
    report = root / "local.json"
    command("replay", "--manifest", local, "--input", server / "capture.jsonl", "--report", report,
            "--target-node", "server", "--protected-wire", "server", "client", key)
    assert (root / "fresh/actor.log").read_text().splitlines() == expected
    assert json.loads(report.read_bytes())["delivered"] == 5
    if destination := os.environ.get("PARROT_LIVE_WIRE_EVIDENCE"):
        out = Path(destination)
        out.mkdir()
        for file, name in [(server / "capture.jsonl", "capture.jsonl"), (server / "actor.log", "online.log"),
                           (root / "fresh/actor.log", "replayed.log"), (rejected / "actor.log", "rejected.log"),
                           (root / "dialer.json", "dialer.json"), (report, "local.json")]:
            shutil.copyfile(file, out / name)
    print("Python to Rust and Rust to Rust: values 7, 10, 12, 15, 19; same ledger after protected local replay")


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("Python assertions required")
    with tempfile.TemporaryDirectory() as directory:
        run(Path(sys.argv[1]).resolve(), Path(directory))
