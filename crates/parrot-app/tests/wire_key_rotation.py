# SPDX-License-Identifier: AGPL-3.0-only
"""Run against the Rust replay_cli example, including its Unix SIGHUP handler."""
import asyncio
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tempfile

from live_wire_protection import application, listen, TYPE
from parrot_protocol import wire
from parrot_protocol.loopback_client import _session, exchange
from parrot_protocol.wire_protection import WireProtection


def provision(path, value):
    staging = path.with_suffix(".next")
    with staging.open("xb") as output:
        os.chmod(staging, 0o600)
        output.write(value)
    staging.replace(path)


def request(cid, value):
    return wire.Frame(wire.FT_ASK, cid, "/user/counter", TYPE,
                      wire.with_reply_to_prefix("", bytes([2 * value])))


async def reload_key(host, directory, key, replacement, outcome):
    provision(key, replacement)
    host.send_signal(signal.SIGHUP)
    while outcome not in (directory / "process.log").read_text():
        assert host.poll() is None
        await asyncio.sleep(.01)


async def exercise_connection(endpoint, host, directory, live_key, old, new, reject_old):
    port = int(endpoint.rsplit(":", 1)[1])
    async with _session(port, "client", wire.CAPS_BIN_PB, WireProtection("server", old)) as session:
        writer, receive, _, limit, channel = session
        async def issue(cid, value, total):
            writer.write(channel.seal(request(cid, value), limit))
            await writer.drain()
            reply = await receive()
            assert (reply.ft, reply.cid, reply.payload) == (wire.FT_REPLY, cid, bytes([2 * total]))
        await issue(21, 2, 2)
        await reload_key(host, directory, live_key, b"incomplete", "Wire key reload rejected")
        await issue(22, 3, 5)
        await reload_key(host, directory, live_key, old.read_bytes(), "Wire key unchanged")
        await issue(23, 4, 9)
        await reload_key(host, directory, live_key, new.read_bytes(), "Wire key reloaded")
        try:
            await receive()
        except (ConnectionError, RuntimeError) as exc:
            assert isinstance(exc, ConnectionError) or "closed before reply" in str(exc)
        else:
            raise AssertionError("retired session returned an application frame")
    if reject_old:
        try:
            await exchange(port, request(24, 20), node_id="client", protection=WireProtection("server", old))
        except (ConnectionError, RuntimeError):
            pass
        else:
            raise AssertionError("old key accepted on a fresh connection")
    reply = await exchange(port, request(25, 5), node_id="client", protection=WireProtection("server", new))
    assert (reply.ft, reply.cid, reply.payload) == (wire.FT_REPLY, 25, bytes([28]))


def run(binary, root):
    old, new, live_key = [root / name for name in ("previous.key", "current.key", "live.key")]
    for path in [old, new]:
        provision(path, os.urandom(32))
    expected = ["started", "handling 2", "value 2", "handling 3", "value 5", "handling 4", "value 9",
                "handling 5", "value 14", "stopped", "disposed"]
    for name, reject_old in [("rejection", True), ("mixed", False)]:
        provision(live_key, old.read_bytes())
        directory = root / name
        with listen(binary, directory, live_key, not reject_old) as (endpoint, host):
            asyncio.run(asyncio.wait_for(exercise_connection(endpoint, host, directory, live_key,
                                                             old, new, reject_old), 15))
        assert (directory / "actor.log").read_text().splitlines() == expected
    capture = root / "mixed/capture.jsonl"
    rows = [json.loads(line) for line in capture.read_bytes().splitlines()]
    assert rows[-1]["end"]["complete"] and rows[-1]["end"]["stats"]["lost"] == 0
    acks = [line["frame"]["seq"] for line in rows[1:-1] if line["frame"]["frame_type"] == wire.FT_HANDSHAKE_ACK]
    assert len(acks) == 2
    for name, primary, extra, failure in [("old-only", old, [], acks[1]), ("new-only", new, [], acks[0]),
                                          ("both", new, ["--wire-archive-key", old], None)]:
        case = root / name
        manifest = application(case, "fresh")
        report = case / "report.json"
        result = subprocess.run([binary, "replay", "--manifest", manifest, "--input", capture, "--report", report,
                                 "--protected-wire", "server", "client", primary, *extra],
                                capture_output=True, text=True, timeout=15)
        if failure is not None:
            assert result.returncode != 0 and f"seq {failure}, 0 calls completed" in result.stderr, result.stderr
            assert not report.exists() and not (case / "actor.log").exists()
            print(name, result.stderr.strip())
        else:
            assert result.returncode == 0, result.stderr
            assert (case / "actor.log").read_text().splitlines() == expected
            receipt = json.loads(report.read_bytes())
            assert receipt["delivered"] == 4 and [r["payload_hex"] for r in receipt["replies"]] == ["04","0a","12","1c"]
    print("reload rejected / unchanged / replaced; old session closed, old reconnect rejected; mixed replay 2,5,9,14")
    if out := os.environ.get("PARROT_ROTATION_EVIDENCE"):
        destination = Path(out)
        destination.mkdir()
        for relative in ["mixed/process.log", "mixed/actor.log", "mixed/capture.jsonl", "rejection/actor.log",
                         "both/actor.log", "both/report.json"]:
            shutil.copyfile(root / relative, destination / relative.replace("/", "-"))


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("Python assertions required")
    with tempfile.TemporaryDirectory() as directory:
        run(Path(sys.argv[1]).resolve(), Path(directory))
