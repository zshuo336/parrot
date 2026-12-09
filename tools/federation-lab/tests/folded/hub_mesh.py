# SPDX-License-Identifier: AGPL-3.0-only
"""Verify the 50-hub mesh and measure publication to every other cluster.

Linux, Python 3.10+, OpenSSL. Pass the directory containing parrot-node.
Use PYTHONPATH=interop/python from the repository root.
"""
import asyncio
from collections import Counter
from contextlib import AsyncExitStack
from itertools import combinations
import json
from pathlib import Path
import secrets
import ssl
import sys
import time

from parrot_protocol import wire
from parrot_protocol.admin_v2 import put_str
from full_cluster import connected_pairs, create_ca, launch_node, profile, ready, run_isolated


CLUSTERS = 50
LIMIT = 10.0


class KvConnection:
    """A client connected to exactly one authenticated node, with one outstanding ASK."""
    def __init__(self, reader, writer):
        self.reader = reader
        self.writer = writer
        self.decoder = wire.FrameDecoder()
        self.cid = 0

    async def receive(self):
        while True:
            frame = self.decoder.next_frame()
            if frame is None:
                chunk = await self.reader.read(65536)
                if not chunk:
                    raise EOFError("node closed the observer socket")
                self.decoder.feed(chunk)
            elif frame.ft == wire.FT_HEARTBEAT:
                self.writer.write(wire.build_frame(wire.FT_HEARTBEAT_ACK, frame.cid, "", "", b""))
                await self.writer.drain()
            elif frame.ft not in (wire.FT_ROUTE_HINT, wire.FT_HEARTBEAT_ACK):
                return frame

    @classmethod
    async def connect(cls, node, port, tls, stack, host="127.0.0.1"):
        reader, writer = await asyncio.open_connection(host, port, ssl=tls,
                                                       server_hostname=node)
        stack.callback(writer.close)
        conn = cls(reader, writer)
        writer.write(wire.build_frame(wire.FT_HANDSHAKE, 0, "", "", wire.handshake_body("fold-probe", 1)))
        await writer.drain()
        ack = await conn.receive()
        if ack.ft != wire.FT_HANDSHAKE_ACK:
            raise RuntimeError(f"{node} refused observer handshake")
        peer = wire.decode_handshake(ack.payload, acknowledgement=True)
        if peer["node_id"] != node or peer["chosen_codec"] != "bin":
            raise RuntimeError(f"unexpected peer {peer}")
        return conn

    async def kv(self, node, key, expected, *, write=False):
        self.cid += 1
        payload = put_str(key)
        operation = "NGet"
        if write:
            operation = "NPut"
            payload += put_str(expected)
        self.writer.write(wire.build_frame(
            wire.FT_ASK, self.cid, f"parrot://{node}/user/kv", f"bin:deploy::{operation}#v1",
            wire.with_reply_to_prefix("", payload)))
        await self.writer.drain()
        reply = await self.receive()
        if reply.cid != self.cid:
            raise RuntimeError(f"{node} unexpected correlation {reply.cid}")
        if reply.ft == wire.FT_REPLY_ERR:
            code, detail = wire.decode_err_payload(reply.payload)
            if code == wire.ERR_ROUTE_UNREACHABLE:
                return False
            raise RuntimeError(f"{node} refused {operation}: {code}, {detail}")
        if (reply.ft != wire.FT_REPLY or reply.type_key != "bin:deploy::NGot#v1"
                or reply.payload != b"\x01" + put_str(expected)):
            raise RuntimeError(f"{node} wrong {operation} receipt for {key!r}: {reply!r}")
        return True


def wait_pairs(processes, required):
    deadline = time.monotonic() + 30
    while (observed := connected_pairs(processes)) != Counter(required):
        if time.monotonic() >= deadline:
            raise RuntimeError(f"sessions missing={sum((Counter(required) - observed).values())} extra={sum((observed - Counter(required)).values())}")
        time.sleep(0.1)


async def verify_writes(hubs, workers, entries, direct):
    expected_count = len(hubs) * (len(workers) - 1)
    # A previous pass may already have written every key on these live nodes.
    generation = secrets.token_hex(16)

    def value(hub, node):
        return f"{hub}/{node}/{generation}"

    async def write_row(i):
        hub = hubs[i]
        for j, node in enumerate(workers):
            if i != j and not await entries[hub].kv(node, hub, value(hub, node), write=True):
                raise RuntimeError(f"lost route {hub} -> {node}")
    async def read_column(j):
        node = workers[j]
        for i, hub in enumerate(hubs):
            if i != j and not await direct[node].kv(node, hub, value(hub, node)):
                raise RuntimeError(f"failed destination readback for {hub} -> {node}")
    await asyncio.gather(*(write_row(i) for i in range(len(hubs))))
    await asyncio.gather(*(read_column(j) for j in range(len(workers))))
    print(f"independently_verified_writes={expected_count}", flush=True)


async def measure(binaries, root, processes, hubs, workers, endpoints, hub_pairs):
    tls = ssl.create_default_context(cafile=root / "ca.pem")
    tls.load_cert_chain(root / "fold-probe/cert.pem", root / "fold-probe/key.pem")
    async with AsyncExitStack() as stack:
        async def connect(node):
            port = int(endpoints[node].split(":")[-1])
            return await asyncio.wait_for(KvConnection.connect(node, port, tls, stack), 10)

        entries = dict(zip(hubs, await asyncio.gather(*(connect(n) for n in hubs))))
        async def absent(i):
            worker = workers[(i + 1) % len(hubs)]
            if await entries[hubs[i]].kv(worker, "identity", worker):
                raise RuntimeError(f"worker {worker} was reachable before attachment")
        await asyncio.wait_for(asyncio.gather(*(absent(i) for i in range(len(hubs)))), 10)
        print(f"unattached_route_refusals={len(hubs)}", flush=True)

        start = time.monotonic()
        for hub, worker in zip(hubs, workers):
            launch_node(binaries, root, processes, worker, "normal", [f"{hub}={endpoints[hub]}"], [])
        for node in workers:
            endpoints[node] = ready(root, node, processes[node])
        direct = dict(zip(workers, await asyncio.gather(*(connect(n) for n in workers))))
        async def prime(node):
            if not await direct[node].kv(node, "identity", node, write=True):
                raise RuntimeError(f"could not initialize {node}")
        await asyncio.gather(*(prime(node) for node in workers))
        observed_ms = {}

        async def row(i):
            hub = hubs[i]
            pending = [worker for j, worker in enumerate(workers) if j != i]
            times = observed_ms[hub] = {}
            while pending:
                remaining = []
                for node in pending:
                    if await entries[hub].kv(node, "identity", node):
                        times[node] = round((time.monotonic() - start) * 1000, 3)
                    else:
                        remaining.append(node)
                pending = remaining
                if pending:
                    await asyncio.sleep(0.1)
        try:
            await asyncio.wait_for(asyncio.gather(*(row(i) for i in range(len(hubs)))),
                                   max(0, start + LIMIT - time.monotonic()))
        except asyncio.TimeoutError as error:
            missing = {hub: [node for j, node in enumerate(workers)
                             if j != i and node not in observed_ms.get(hub, {})]
                       for i, hub in enumerate(hubs)}
            print("unobserved_routes=" + json.dumps(missing, sort_keys=True), flush=True)
            raise RuntimeError(f"route convergence exceeded {LIMIT:g} seconds") from error
        finally:
            print("observed_route_ms=" + json.dumps(observed_ms, sort_keys=True), flush=True)
        expected_count = len(hubs) * (len(workers) - 1)
        times = [t for row_times in observed_ms.values() for t in row_times.values()]
        if len(times) != expected_count or max(times) > LIMIT * 1000:
            raise RuntimeError(f"incomplete convergence: {len(times)} of {expected_count}")
        print(f"converged_directions={len(times)} last_observed_ms={max(times)}", flush=True)
        required = hub_pairs | {tuple(sorted(pair)) for pair in zip(hubs, workers)}
        wait_pairs(processes, required)
        print(f"node_tcp_pairs={len(required)}", flush=True)

        await verify_writes(hubs, workers, entries, direct)

        worker = workers[-1]
        affected = hubs[:-1]
        stopped = processes.pop(worker)
        stopped.terminate()
        if stopped.wait(timeout=20) != 0:
            raise RuntimeError("worker did not drain on termination")
        direct.pop(worker).writer.close()
        # Each remote inlet must refuse this path, and its other worker must
        # still reply. A blanket outage cannot satisfy the withdrawal check.
        async def confirm_outage(i):
            entry = entries[affected[i]]
            if await entry.kv(worker, "identity", worker):
                raise RuntimeError(f"{worker} readable after process exit")
            live = workers[(i + 1) % len(affected)]
            if not await entry.kv(live, "identity", live):
                raise RuntimeError(f"{affected[i]} lost healthy destination {live}")
        await asyncio.wait_for(asyncio.gather(*(confirm_outage(i) for i in range(len(affected)))), LIMIT)
        print(f"departed_worker_refusals={len(affected)} healthy_controls={len(affected)}", flush=True)
        directory = root / worker
        (directory / "ready").unlink()
        (directory / "node.log").rename(directory / "before-restart.log")
        restart = time.monotonic()
        launch_node(binaries, root, processes, worker, "normal", [f"{hubs[-1]}={endpoints[hubs[-1]]}"], [])
        endpoints[worker] = ready(root, worker, processes[worker])
        replacement = await connect(worker)
        marker = worker + "/replacement"
        if not await replacement.kv(worker, "identity", marker, write=True):
            raise RuntimeError("replacement initialization failed")

        async def restored(hub):
            while not await entries[hub].kv(worker, "identity", marker):
                await asyncio.sleep(0.05)
            return (time.monotonic() - restart) * 1000
        recovered = await asyncio.wait_for(asyncio.gather(*(restored(h) for h in affected)),
                                           max(0, restart + LIMIT - time.monotonic()))
        wait_pairs(processes, required)
        print(f"restored_directions={len(recovered)} last_restored_ms={max(recovered):.3f}", flush=True)


def run(binaries, root, processes):
    hubs = [f"fold-c{i}-n0" for i in range(CLUSTERS)]
    workers = [f"fold-c{i}-n1" for i in range(CLUSTERS)]
    create_ca(root)
    for serial, node in enumerate([*hubs, *workers, "fold-probe"], 1):
        profile(root, node, serial, node in hubs)
    endpoints = {}
    start = time.monotonic()
    for i, hub in enumerate(hubs):
        seeds = [f"{peer}={endpoints[peer]}" for peer in hubs[:i]]
        launch_node(binaries, root, processes, hub, "hub", seeds, [f"parrot://{workers[i]}/"])
        endpoints[hub] = ready(root, hub, processes[hub])
    hub_pairs = {tuple(sorted(pair)) for pair in combinations(hubs, 2)}
    wait_pairs(processes, hub_pairs)
    print(f"hub_tcp_pairs={len(hub_pairs)} mesh_start_to_observation_s={time.monotonic()-start:.3f}",
          flush=True)
    asyncio.run(asyncio.wait_for(measure(binaries, root, processes, hubs, workers, endpoints, hub_pairs),
                                 timeout=120))


if __name__ == "__main__":
    run_isolated(run, Path(sys.argv[1]).resolve())
