# SPDX-License-Identifier: AGPL-3.0-only
"""Verify the 50-hub mesh and measure publication to every other cluster.

Linux, Python 3.10+, OpenSSL. Pass the directory containing parrot-node.
Use PYTHONPATH=interop/python from the repository root.
"""
import argparse
import asyncio
from collections import Counter
from contextlib import AsyncExitStack
from itertools import combinations
import json
from pathlib import Path
import secrets
import ssl
from functools import partial
import time

from parrot_protocol import wire
from parrot_protocol.admin_v2 import put_str
from full_cluster import connected_pairs, create_ca, launch_node, profile, ready, run_isolated


CLUSTERS = 50
LIMIT = 10.0


class KvConnection:
    """A client connected to exactly one authenticated node, with one outstanding ASK."""
    def __init__(self, reader, writer, peer):
        self.reader = reader
        self.writer = writer
        self.peer = peer
        self.decoder = wire.FrameDecoder()
        self.cid = 0
        self.incoming = None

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
    async def connect(cls, node, port, tls, stack, host="127.0.0.1", identity="fold-probe"):
        reader, writer = await asyncio.open_connection(host, port, ssl=tls,
                                                       server_hostname=node if tls else None)
        stack.callback(writer.close)
        conn = cls(reader, writer, node)
        writer.write(wire.build_frame(wire.FT_HANDSHAKE, 0, "", "", wire.handshake_body(identity, 1)))
        await writer.drain()
        ack = await conn.receive()
        if ack.ft != wire.FT_HANDSHAKE_ACK:
            raise RuntimeError(f"{node} refused observer handshake")
        peer = wire.decode_handshake(ack.payload, acknowledgement=True)
        if peer["node_id"] != node or peer["chosen_codec"] != "bin":
            raise RuntimeError(f"unexpected peer {peer}")
        # Keep consuming control frames while a different destination or an idle
        # measurement occupies the test driver. Only one business reply is held.
        conn.incoming = asyncio.create_task(conn.receive())
        stack.push_async_callback(conn.close_reader)
        return conn

    async def close_reader(self):
        self.incoming.cancel()
        await asyncio.gather(self.incoming, return_exceptions=True)

    async def kv(self, node, key, expected, *, write=False):
        if self.incoming.done():
            unexpected = self.incoming.result()
            raise RuntimeError(f"unsolicited frame before ASK: {unexpected.ft}")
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
        reply = await self.incoming
        self.incoming = asyncio.create_task(self.receive())
        if reply.cid != self.cid:
            raise RuntimeError(f"{node} unexpected correlation {reply.cid}")
        if reply.ft == wire.FT_REPLY_ERR:
            code, detail = wire.decode_err_payload(reply.payload)
            if code == wire.ERR_ROUTE_UNREACHABLE:
                return False
            raise RuntimeError(
                f"{operation} via {self.peer} to {node} (cid={reply.cid}): {code}, {detail}"
            )
        expected_payload = b"\x00" if expected is None else b"\x01" + put_str(expected)
        if (reply.ft != wire.FT_REPLY or reply.type_key != "bin:deploy::NGot#v1"
                or reply.payload != expected_payload):
            raise RuntimeError(f"{node} wrong {operation} receipt for {key!r}: {reply!r}")
        return True


async def wait_pairs(processes, required):
    deadline = time.monotonic() + 30
    expected = Counter(required)
    while True:
        observed = await asyncio.to_thread(connected_pairs, processes)
        if time.monotonic() >= deadline:
            missing = sum((expected - observed).values())
            extra = sum((observed - expected).values())
            raise TimeoutError(f"session inventory deadline expired: missing={missing} extra={extra}")
        if observed == expected:
            return
        await asyncio.sleep(0.1)


async def gather_requests(*requests):
    """Finish this phase's socket operations before the owning scope can close."""
    tasks = [asyncio.create_task(request) for request in requests]
    try:
        return await asyncio.gather(*tasks)
    except BaseException:
        for task in tasks:
            task.cancel()
        await asyncio.gather(*tasks, return_exceptions=True)
        raise


async def verify_writes(hubs, workers, entries, direct):
    if (len(hubs) < 2 or len(workers) != len(hubs) or len(set(workers)) != len(workers)
            or len(set(hubs)) != len(hubs) or set(hubs).intersection(workers)):
        raise ValueError("a write round requires one distinct hub and worker per cluster")
    expected_count = len(hubs) * (len(hubs) - 1)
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
    await gather_requests(*(write_row(i) for i in range(len(hubs))))
    await gather_requests(*(read_column(j) for j in range(len(workers))))
    print(f"independently_verified_writes={expected_count}", flush=True)


async def measure(binaries, root, processes, hubs, worker_rows, endpoints, established, worker_threads,
                  idle_before_writes=0):
    workers = worker_rows[-1]
    tls = ssl.create_default_context(cafile=root / "ca.pem")
    tls.load_cert_chain(root / "fold-probe/cert.pem", root / "fold-probe/key.pem")
    async with AsyncExitStack() as stack:
        async def connect(node, owner=stack):
            port = int(endpoints[node].split(":")[-1])
            return await asyncio.wait_for(KvConnection.connect(node, port, tls, owner), 10)

        entries = dict(zip(hubs, await gather_requests(*(connect(n) for n in hubs))))
        async def absent(i):
            worker = workers[(i + 1) % len(hubs)]
            if await entries[hubs[i]].kv(worker, "identity", worker):
                raise RuntimeError(f"worker {worker} was reachable before attachment")
        await asyncio.wait_for(gather_requests(*(absent(i) for i in range(len(hubs)))), 10)
        print(f"unattached_route_refusals={len(hubs)}", flush=True)

        start = time.monotonic()
        for hub, worker in zip(hubs, workers):
            launch_node(binaries, root, processes, worker, "normal", [f"{hub}={endpoints[hub]}"], [],
                        worker_threads=worker_threads)
        for node in workers:
            endpoints[node] = await asyncio.to_thread(ready, root, node, processes[node])
        direct = dict(zip(workers, await gather_requests(*(connect(n) for n in workers))))
        async def prime(node):
            if not await direct[node].kv(node, "identity", node, write=True):
                raise RuntimeError(f"could not initialize {node}")
        await gather_requests(*(prime(node) for node in workers))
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
            await asyncio.wait_for(gather_requests(*(row(i) for i in range(len(hubs)))),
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
        required = established | {tuple(sorted(pair)) for pair in zip(hubs, workers)}
        await wait_pairs(processes, required)
        print(f"node_tcp_pairs={len(required)}", flush=True)

        for index, row_workers in enumerate(worker_rows):
            async with AsyncExitStack() as clients:
                observers = direct
                if row_workers is not workers:
                    links = await gather_requests(*(connect(n, clients) for n in row_workers))
                    observers = dict(zip(row_workers, links))
                if index == 0 and idle_before_writes:
                    start_idle = time.monotonic()
                    print(f"idle_before_writes_s={idle_before_writes}", flush=True)
                    await asyncio.sleep(idle_before_writes)
                    print(f"idle_elapsed_s={time.monotonic() - start_idle:.3f}", flush=True)
                await asyncio.wait_for(verify_writes(hubs, row_workers, entries, observers), 120)
        print(f"verified_cross_cluster_writes_total={expected_count * len(worker_rows)}", flush=True)

        worker = workers[-1]
        affected = hubs[:-1]
        stopped = processes[worker]
        stopped.terminate()
        if await asyncio.to_thread(stopped.wait, timeout=20) != 0:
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
        await asyncio.wait_for(gather_requests(*(confirm_outage(i) for i in range(len(affected)))), LIMIT)
        print(f"departed_worker_refusals={len(affected)} healthy_controls={len(affected)}", flush=True)
        directory = root / worker

        async def replace_at(home, generation, start, expected_pairs):
            (directory / "ready").unlink()
            (directory / "node.log").rename(directory / f"before-{generation}.log")
            launch_node(binaries, root, processes, worker, "normal",
                        [f"{home}={endpoints[home]}"], [], worker_threads=worker_threads)
            endpoints[worker] = await asyncio.to_thread(ready, root, worker, processes[worker])
            replacement = await connect(worker)
            marker = f"{worker}/{generation}/{secrets.token_hex(16)}"
            if not await replacement.kv(worker, "identity", marker, write=True):
                raise RuntimeError("replacement initialization failed")

            times = {}
            async def observe(hub):
                while not await entries[hub].kv(worker, "identity", marker):
                    await asyncio.sleep(0.05)
                times[hub] = (time.monotonic() - start) * 1000

            remote_hubs = [hub for hub in hubs if hub != home]
            try:
                await asyncio.wait_for(gather_requests(*(observe(hub) for hub in remote_hubs)),
                                       max(0, start + LIMIT - time.monotonic()))
            except asyncio.TimeoutError as error:
                missing = sorted(set(remote_hubs) - times.keys())
                raise RuntimeError(f"{generation} to {home} exceeded {LIMIT:g}s; missing={missing}") from error
            finally:
                print(f"{generation}_route_ms=" + json.dumps(times, sort_keys=True), flush=True)
            if max(times.values()) > LIMIT * 1000:
                raise RuntimeError(f"{generation} exceeded {LIMIT:g} seconds")
            await wait_pairs(processes, expected_pairs)
            return replacement, times

        same_home, recovered = await replace_at(hubs[-1], "restart", time.monotonic(), required)
        print(f"restored_directions={len(recovered)} last_restored_ms={max(recovered.values()):.3f}",
              flush=True)

        # Move the same certified identity to another live hub. Include the old
        # process shutdown in the deadline. The old home must now route remotely.
        old_home, new_home = hubs[-1], hubs[0]
        moved_pairs = required - {tuple(sorted((old_home, worker)))}
        moved_pairs.add(tuple(sorted((new_home, worker))))
        moved_at = time.monotonic()
        processes[worker].terminate()
        if await asyncio.to_thread(processes[worker].wait, timeout=LIMIT) != 0:
            raise RuntimeError("old attachment did not stop cleanly")
        same_home.writer.close()
        moved, times = await replace_at(new_home, "move", moved_at, moved_pairs)

        receipts = {hub: secrets.token_hex(16) for hub in hubs if hub != new_home}
        async def write_from(hub):
            if not await entries[hub].kv(worker, hub, receipts[hub], write=True):
                raise RuntimeError(f"lost moved route {hub} -> {worker}")
        await gather_requests(*(write_from(hub) for hub in receipts))
        for hub, value in receipts.items():
            if not await moved.kv(worker, hub, value):
                raise RuntimeError(f"moved destination lost the write from {hub}")
        await wait_pairs(processes, moved_pairs)
        print(f"moved_worker={worker} old_home={old_home} new_home={new_home} "
              f"moved_directions={len(times)} last_moved_ms={max(times.values()):.3f} "
              f"moved_write_readbacks={len(receipts)} node_tcp_pairs={len(moved_pairs)}", flush=True)


def run(binaries, root, processes, *, nodes_per_cluster=2, worker_threads=None, idle_before_writes=0):
    if idle_before_writes < 0:
        raise ValueError("idle duration must be nonnegative")
    hubs = [f"fold-c{i}-n0" for i in range(CLUSTERS)]
    worker_rows = [[f"fold-c{i}-n{slot}" for i in range(CLUSTERS)]
                   for slot in range(1, nodes_per_cluster)]
    create_ca(root)
    for serial, node in enumerate([*hubs, *(n for row in worker_rows for n in row), "fold-probe"], 1):
        profile(root, node, serial, node in hubs)
    endpoints = {}
    start = time.monotonic()
    for i, hub in enumerate(hubs):
        seeds = [f"{peer}={endpoints[peer]}" for peer in hubs[:i]]
        prefixes = [f"parrot://{row[i]}/" for row in worker_rows]
        if i == 0:
            # Only a direct attachment makes this standby publication eligible.
            prefixes.append(f"parrot://{worker_rows[-1][-1]}/")
        launch_node(binaries, root, processes, hub, "hub", seeds, prefixes, worker_threads=worker_threads)
        endpoints[hub] = ready(root, hub, processes[hub])
    hub_pairs = {tuple(sorted(pair)) for pair in combinations(hubs, 2)}
    asyncio.run(wait_pairs(processes, hub_pairs))
    print(f"hub_tcp_pairs={len(hub_pairs)} mesh_start_to_observation_s={time.monotonic()-start:.3f}",
          flush=True)
    established = set(hub_pairs)
    for row in worker_rows[:-1]:
        for hub, worker in zip(hubs, row):
            launch_node(binaries, root, processes, worker, "normal", [f"{hub}={endpoints[hub]}"], [],
                        worker_threads=worker_threads)
            established.add(tuple(sorted((hub, worker))))
        for worker in row:
            endpoints[worker] = ready(root, worker, processes[worker])
        print(f"started_nodes={len(processes)}", flush=True)
    if len(worker_rows) > 1:
        asyncio.run(wait_pairs(processes, established))
    # Each extra full-mesh write/read round has its own deadline. The final
    # attachment wave and worker handover retain their ten-second deadlines.
    asyncio.run(asyncio.wait_for(measure(binaries, root, processes, hubs, worker_rows,
                                         endpoints, established, worker_threads, idle_before_writes),
                                 timeout=120 * len(worker_rows) + idle_before_writes))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binaries", type=Path)
    parser.add_argument("--nodes-per-cluster", type=int, choices=range(2, 201),
                        metavar="2..200", default=2)
    parser.add_argument("--worker-threads", type=int)
    parser.add_argument("--idle-before-writes", type=int, default=0, metavar="SECONDS",
                        help="idle once with the observation sockets open before the first write round")
    args = parser.parse_args()
    if args.idle_before_writes < 0:
        parser.error("--idle-before-writes must be nonnegative")
    scenario = partial(run, nodes_per_cluster=args.nodes_per_cluster, worker_threads=args.worker_threads,
                       idle_before_writes=args.idle_before_writes)
    run_isolated(scenario, args.binaries.resolve())
