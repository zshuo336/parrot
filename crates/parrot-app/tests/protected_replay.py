# SPDX-License-Identifier: AGPL-3.0-only
"""Cross-language integration test. Pass the path to the Rust replay_cli example."""
import asyncio
import copy
import json
import os
from pathlib import Path
import struct
import subprocess
import sys
import tempfile

from parrot_protocol import wire
from parrot_protocol.loopback_client import _session, exchange
from parrot_protocol.wire_protection import WireProtection

TYPE = "bin:example.ReplayCount#v1"


async def capture(key, client_file=None):
    records = []
    finished = asyncio.get_running_loop().create_future()
    server_key = WireProtection("client", key)

    def record(raw, direction):
        frame = wire._parse_body(raw[4:])
        records.append(dict(seq=len(records), cid=frame.cid, dir=direction, frame_type=frame.ft,
                            path=frame.path, type_key=frame.type_key, payload_hex=frame.payload.hex(),
                            wire=dict(connection=1, local_node="server", peer_node="client",
                                      scheme="tcp", elapsed_micros=0, version=raw[4], flags=frame.flags,
                                      hop_count=frame.hop_count, hop_limit=frame.hop_limit,
                                      wire_seq=frame.sequence)))
        return frame

    async def serve(reader, writer):
        async def recv():
            prefix = await reader.readexactly(4)
            length, = struct.unpack("<I", prefix)
            assert length <= wire.MAX_FRAME_LEN
            return record(prefix + await reader.readexactly(length), "rx")

        async def send(raw):
            writer.write(raw)
            await writer.drain()
            record(raw, "tx")

        try:
            hello = await recv()
            assert hello.ft == wire.FT_HANDSHAKE
            server_key.verify(hello.payload, wire.decode_handshake(hello.payload)["node_id"])
            ack = server_key.sign(wire.handshake_ack_body("server"), hello.payload)
            await send(wire.build_frame(wire.FT_HANDSHAKE_ACK, hello.cid, "", "__handshake__", ack))
            channel = server_key.channel(hello.payload, ack, dialer=False)
            total = 0
            for _ in range(1 if client_file else 2):
                frame = channel.open(await recv())
                assert frame.ft == wire.FT_ASK and frame.path == "/user/counter" and frame.type_key == TYPE
                _, payload = wire.split_reply_to(frame.payload)
                total += payload[0] // 2  # bincode standard ZigZag for these small positive i64s
                if client_file:
                    ping = wire.Frame(wire.FT_HEARTBEAT, 19, "", "", b"")
                    await send(channel.seal(ping, wire.MAX_FRAME_LEN))
                    pong = channel.open(await recv())
                    assert (pong.ft, pong.cid) == (wire.FT_HEARTBEAT_ACK, ping.cid)
                reply = wire.Frame(wire.FT_REPLY, frame.cid, "", TYPE, bytes([2 * total]))
                await send(channel.seal(reply, wire.MAX_FRAME_LEN))
            finished.set_result(total)
        except Exception as exc:
            finished.set_exception(exc)
        finally:
            writer.close()
            await writer.wait_closed()

    async with await asyncio.start_server(serve, "127.0.0.1", 0) as server:
        port = server.sockets[0].getsockname()[1]
        if client_file:
            request = wire.Frame(wire.FT_ASK, 18, "/user/counter", TYPE, wire.with_reply_to_prefix("/caller", b"\x0e"))
            reply = await exchange(port, request, node_id="client", protection=WireProtection("server", key),
                                   record_to=client_file)
            assert (reply.ft, reply.cid, reply.payload) == (wire.FT_REPLY, 18, b"\x0e")
            assert await finished == 7
            return records
        async with _session(port, "client", wire.CAPS_BIN_PB, WireProtection("server", key)) as session:
            writer, receive, _, limit, channel = session
            for cid, delta, expected in [(14, 3, 3), (15, 4, 7)]:
                frame = wire.Frame(wire.FT_ASK, cid, "/user/counter", TYPE,
                                   wire.with_reply_to_prefix("/caller", bytes([2 * delta])))
                writer.write(channel.seal(frame, limit))
                await writer.drain()
                reply = await receive()
                assert (reply.ft, reply.cid, reply.type_key, reply.payload) == (
                    wire.FT_REPLY, cid, TYPE, bytes([2 * expected]))
        assert await finished == 7
    return records


def exercise(binary, directory):
    key = directory / "pair.key"
    key.write_bytes(os.urandom(32))
    records = asyncio.run(asyncio.wait_for(capture(key), 15))
    wrong = directory / "wrong.key"
    wrong.write_bytes(os.urandom(32))
    assert [row["wire"]["flags"] for row in records] == [0, 0, 32, 32, 32, 32]
    manifest = (Path(__file__).resolve().parents[1] / "examples/replay-counter.app.toml").read_text()

    def run(label, rows, *, secret=key, local="server", peer="client", direction="rx", failure=None,
            original_file=None):
        case = directory / label
        case.mkdir()
        journal = case / "actor.log"
        app = case / "app.toml"
        app.write_text(manifest + f'\n[components.config]\njournal = {json.dumps(str(journal))}\n')
        stats = dict(observed=len(rows), queued=len(rows), lost=0)
        contents = [{"start": {"version": 1}}, *[{"frame": row} for row in rows],
                    {"end": dict(written=len(rows), stats=stats, complete=True)}]
        source = original_file or case / "capture.jsonl"
        if not original_file:
            source.write_text("".join(json.dumps(line) + "\n" for line in contents))
        report = case / "report.json"
        proc = subprocess.run([binary, "replay", "--manifest", app, "--input", source,
                               "--report", report, "--direction", direction,
                               "--protected-wire", local, peer, secret],
                              capture_output=True, text=True, timeout=20)
        if failure:
            seq, reason = failure
            assert proc.returncode != 0 and f"seq {seq}, 0 calls completed: {reason}" in proc.stderr, proc.stderr
            assert not journal.exists() and not report.exists()
            print(label, proc.stderr.strip())
        else:
            assert proc.returncode == 0, proc.stderr
            receipt = json.loads(report.read_bytes())
            if original_file:
                assert receipt["status"] == "succeeded" and receipt["delivered"] == 1
                reply, = receipt["replies"]
                assert (reply["seq"], reply["cid"], reply["type_key"], reply["payload_hex"]) == (2, 18, TYPE, "0e")
                assert journal.read_text().splitlines() == ["started", "handling 7", "value 7", "stopped", "disposed"]
                print(label, "unmodified client capture replayed; ASK=7, heartbeat acknowledged, actor retired")
                return
            assert receipt["status"] == "succeeded" and receipt["delivered"] == 2
            assert [(r["seq"], r["cid"], r["type_key"], r["payload_hex"]) for r in receipt["replies"]] == [
                (2, 14, TYPE, "06"), (4, 15, TYPE, "0e")]
            assert journal.read_text().splitlines() == [
                "started", "handling 3", "value 3", "handling 4", "value 7", "stopped", "disposed"]
            print(label, "2 requests completed, values 3 and 7")

    run("receiver", records)
    original = directory / "exchange.jsonl"
    actual = asyncio.run(asyncio.wait_for(capture(key, original), 15))
    recorded = [json.loads(line)["frame"] for line in original.read_bytes().splitlines()[1:-1]]
    assert len(recorded) == len(actual) == 6
    for client, server in zip(recorded, actual):
        assert client["dir"] != server["dir"]
        for field in ("frame_type", "cid", "path", "type_key", "payload_hex"):
            assert client[field] == server[field]
    run("public-exchange", recorded, local="client", peer="server", direction="tx", original_file=original)
    mirrored = copy.deepcopy(records)
    for row in mirrored:
        row["dir"] = "tx" if row["dir"] == "rx" else "rx"
        row["wire"].update(local_node="client", peer_node="server")
    run("sender", mirrored, local="client", peer="server", direction="tx")
    run("wrong-key", records, secret=wrong, failure=(1, "Wire handshake authentication failed"))
    damaged = copy.deepcopy(records)
    tag = bytearray.fromhex(damaged[-1]["payload_hex"])
    tag[-1] ^= 1
    damaged[-1]["payload_hex"] = tag.hex()
    run("last-reply", damaged, failure=(5, "protected Wire frame authentication failed"))
    damaged[-1]["wire"]["flags"] = 0
    run("plaintext", damaged, failure=(5, "expected a protected Wire frame"))
    duplicated = copy.deepcopy(records)
    for row in duplicated:
        row["seq"] += len(records)
        row["wire"]["connection"] = 2
    run("duplicate-session", records + duplicated, failure=(7, "duplicate protected Wire transcript"))
    run("missing-ack", records[:1], failure=(0, "missing protected handshake ACK"))
    run("wrong-peer", records, peer="other", failure=(0, "protected Wire capture identity mismatch"))
    changed = copy.deepcopy(records)
    changed[4]["cid"] += 1
    run("changed-header", changed, failure=(4, "protected Wire frame authentication failed"))
    changed = copy.deepcopy(records)
    changed[4]["payload_hex"] = changed[2]["payload_hex"]
    run("old-ciphertext", changed, failure=(4, "protected Wire frame authentication failed"))


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("run the interop assertions with Python optimization disabled")
    with tempfile.TemporaryDirectory() as work:
        exercise(Path(sys.argv[1]).resolve(), Path(work))
