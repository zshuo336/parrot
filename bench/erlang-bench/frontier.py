#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""Measure a production Frontier over Wire, including independent FIFO readback."""
import argparse
import asyncio
import errno
import hashlib
import json
import math
import os
import random
import re
import socket
import statistics
import struct
import subprocess
import sys
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "interop/erlang"))
from test_connection import admin_v2, gateway_process, wire
from parrot_protocol.loopback_client import exchange, session

TARGET = "/user/frontier"
WARMUP = 256
COUNT = 8192
BATCH = 16
LAYERS = 8
U32 = struct.Struct("<I")


def workload(pair, offset, count):
    # Shuffle IDs independently of FIFO. Each depth has an equal number of entries.
    ids = list(range(offset, offset + count))
    random.Random((pair << 32) + offset).shuffle(ids)
    return [(i, f"https://frontier.test/{pair}/文档/{i:05d}".encode(), i % LAYERS) for i in ids]


def encode(entries, crawler):
    payload = bytearray(U32.pack(len(entries)))
    for ident, url, depth in entries:
        if crawler:
            payload.extend(struct.pack("<Q", ident))
        payload.extend(U32.pack(len(url)))
        payload.extend(url)
        payload.extend(struct.pack("<H", depth))
    return bytes(payload)


async def admin(port, cid, kind, **fields):
    payload = admin_v2.encode_admin_cmd_v2(dict(kind=kind, req_id=cid, **fields))
    reply = await exchange(port, wire.Frame(wire.FT_SYSTEM_EVENT, cid, "/admin", "", payload),
                           node_id="frontier-admin")
    if reply.ft != wire.FT_SYSTEM_EVENT:
        raise ValueError(f"{kind} returned frame type {reply.ft}")
    return admin_v2.decode_admin_reply_v2(reply.payload)


async def requests(connection, cid, key, bodies, reply_key, expected, history=None):
    writer, receive = connection
    durations = []
    start = time.perf_counter_ns()
    for i, (body, expected_payload) in enumerate(zip(bodies, expected, strict=True), cid):
        begin = time.perf_counter_ns()
        writer.write(wire.build_frame(wire.FT_ASK, i, TARGET, key, b"\0" * 4 + body))
        await writer.drain()
        reply = await receive()
        if (reply.ft, reply.cid, reply.type_key, reply.payload) != (wire.FT_REPLY, i, reply_key, expected_payload):
            raise ValueError(f"{key} request {i}: unexpected reply envelope or payload")
        durations.append(time.perf_counter_ns() - begin)
        if history is not None:
            history.update(reply.payload)
    end = time.perf_counter_ns()
    return {"elapsed_ns": end - start, "round_trips_ns": durations}


async def process_corpus(port, entries, crawler):
    prefix = "bin:crawl/Frontier" if crawler else "bin:ws/"
    ack = prefix + ("Ack" if crawler else "PushAck")
    pushes, receipts, next_batches = [], [], []
    for i in range(0, len(entries), BATCH):
        fresh = entries[i:i + BATCH]
        # Include both a within-batch duplicate and an already admitted entry.
        prior = entries[max(0, i - 1)]
        duplicates = [(ident, url, depth + LAYERS) for ident, url, depth in (fresh[0], prior)]
        pushes.append(encode(fresh + duplicates, crawler))
        receipts.append(U32.pack(1 if crawler else len(fresh)))
    ordered = sorted(entries, key=lambda item: item[2])  # Stable sort is the independent FIFO oracle.
    for i in range(0, len(ordered), BATCH):
        next_batches.append(encode(ordered[i:i + BATCH], crawler))
    reads = [U32.pack(BATCH)] * len(next_batches)
    async with session(port, node_id="frontier-producer") as producer:
        push = await requests(producer, 2, prefix + "Push", pushes, ack, receipts)
    async with session(port, node_id="frontier-consumer") as consumer:
        history = hashlib.sha256()
        take = await requests(consumer, 2, prefix + "Next", reads, prefix + "Batch", next_batches, history)
        await requests(consumer, len(reads) + 2, prefix + "Next", [U32.pack(1)], prefix + "Batch", [U32.pack(0)])
    # Seen entries must also remain de-duplicated after delivery, across reconnections.
    async with session(port, node_id="frontier-retry") as retry:
        await requests(retry, 2, prefix + "Push", [encode(entries[:BATCH], crawler)], ack,
                       [U32.pack(1 if crawler else 0)])
        await requests(retry, 3, prefix + "Next", [U32.pack(BATCH)], prefix + "Batch", [U32.pack(0)])
    for phase in (push, take):
        latencies = sorted(phase["round_trips_ns"])
        phase["entries_per_s"] = len(entries) * 1e9 / phase["elapsed_ns"]
        phase["p50_us"] = statistics.median(latencies) / 1000
        phase["p99_us"] = latencies[math.ceil(len(latencies) * .99) - 1] / 1000
    return {"push": push, "next": take, "readback_sha256": history.hexdigest()}


def memory(pid):
    fields = Path(f"/proc/{pid}/status").read_text()
    return {name: int(re.search(rf"^{name}:\s+(\d+) kB$", fields, re.M)[1]) for name in ("VmHWM", "VmRSS")}


def guest_process(snapshot):
    matches = []
    boot_path = os.fsencode(snapshot / "boot")
    for proc in Path("/proc").glob("[0-9]*"):
        try:
            if proc.joinpath("comm").read_text().strip() == "beam.smp" and boot_path in proc.joinpath("cmdline").read_bytes().split(b"\0"):
                matches.append(int(proc.name))
        except (FileNotFoundError, ProcessLookupError, PermissionError):
            continue
    if len(matches) != 1:
        raise RuntimeError(f"expected one BEAM guest for {snapshot.name}, found {matches}")
    return matches[0]


async def trial(port, gateway, artifact, app, pair):
    crawler = app == "crawler-lab"
    before = memory(gateway.pid)
    component = dict(name="frontier", version="1", instances={"kind": "singleton"},
                     artifact={"kind": "beam", "app": "frontier", "uri": artifact.as_uri()})
    if await admin(port, 2, "deploy", component=component) != dict(kind="deployed", req_id=2, instances=[TARGET]):
        raise RuntimeError("Frontier deployment failed")
    snapshot, = Path("/tmp").glob(f"parrot-beam-host-{gateway.pid}-*")
    guest = guest_process(snapshot)
    await process_corpus(port, workload(pair, 0, WARMUP), crawler)
    measured = workload(pair, WARMUP, COUNT)
    row = await process_corpus(port, measured, crawler)
    row.update(gateway_before_deploy_kib=before, gateway_kib=memory(gateway.pid), guest_kib=memory(guest),
               client_kib=memory(os.getpid()), gateway_pid=gateway.pid, guest_pid=guest, snapshot=snapshot.name,
               logical_input_sha256=hashlib.sha256(encode(measured, True)).hexdigest())
    if await admin(port, 3, "stop", path_prefix=TARGET) != dict(kind="stopped", req_id=3):
        raise RuntimeError("missing stop receipt")
    key = "bin:crawl/FrontierNext" if crawler else "bin:ws/Next"
    probe = wire.Frame(wire.FT_ASK, 4, TARGET, key, b"\0" * 4 + U32.pack(1))
    reply = await exchange(port, probe, node_id="frontier-after-stop")
    if reply.ft != wire.FT_REPLY_ERR or reply.payload[:4] != struct.pack("<HH", 1, 0):
        raise RuntimeError("stopped path should return ActorNotFound")
    if Path(f"/proc/{guest}").exists() or snapshot.exists():
        raise RuntimeError("Stop left the guest PID or its deployment snapshot behind")
    return row


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("app", choices=("websearch", "crawler-lab"))
    parser.add_argument("output", type=Path)
    parser.add_argument("--pair", type=int, default=0)
    args = parser.parse_args()
    if args.output.exists() or args.pair < 0:
        parser.error("provide a fresh output file and a nonnegative pair number")
    with tempfile.TemporaryDirectory(prefix="parrot-frontier-bench-") as tmp:
        artifact = Path(tmp)
        source = ROOT / "apps" / args.app / "erlang/frontier.erl"
        subprocess.run(["erlc", "-o", tmp, source], check=True, timeout=30)
        with gateway_process(["0", "listen=127.0.0.1"]) as (gateway, port):
            row = asyncio.run(asyncio.wait_for(trial(port, gateway, artifact, args.app, args.pair), 90))
        if gateway.returncode != 0:
            raise RuntimeError(f"gateway shutdown exited {gateway.returncode}")
        with socket.socket() as probe:
            probe.settimeout(2)
            if probe.connect_ex(("127.0.0.1", port)) != errno.ECONNREFUSED:
                raise RuntimeError("expected a refused connection to the retired gateway")
    row.update(app=args.app, pair=args.pair, warmup_unique=WARMUP, measured_unique=COUNT,
               batch_unique=BATCH, duplicates_per_push=2, layers=LAYERS, gateway_exit=gateway.returncode,
               port_closed=True, stopped_lookup_rejected=True, guest_and_snapshot_retired=True,
               cpu_affinity=sorted(os.sched_getaffinity(0)))
    with args.output.open("x") as output:
        json.dump(row, output)
        output.write("\n")


if __name__ == "__main__":
    main()
