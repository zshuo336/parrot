# SPDX-License-Identifier: AGPL-3.0-only
"""Measure business recovery and membership convergence in a Linux TCP star.

Start with an idle window below the supplied per-node Wire TX budget. Write a
fresh value through the hub and verify it on an independent destination socket.
After process replacement, measure that path again while observing convergence.
Use PYTHONPATH=interop/python and pass the directory containing parrot-node.
"""
import argparse
import asyncio
from collections import Counter, defaultdict
from contextlib import AsyncExitStack
import hashlib
import json
from pathlib import Path
import struct
import time
import os
import signal
import secrets
from hub_mesh import KvConnection

from full_cluster import connected_pairs, launch_node, ready, run_isolated
from parrot_protocol import wire
from parrot_protocol.admin_v2 import put_str, put_varint, read_str, read_varint


def record_digest(node, address, incarnation=1, status=0):
    h = hashlib.sha256()
    host, port = address.rsplit(":", 1)
    for field in [node.encode(), b"tcp", host.encode(), b""]:
        h.update(struct.pack("<Q", len(field)))
        h.update(field)
    h.update(struct.pack("<HQB", int(port), incarnation, status))
    return int.from_bytes(h.digest()[:8], "little")


class MembershipObservations:
    """Track each sender's latest evidence and when its current digest first appeared."""

    def __init__(self):
        self.latest = {}

    def begin(self):
        self.latest.clear()
        return time.monotonic()

    def record(self, source, payload):
        data = memoryview(payload)
        events, offset = read_varint(data, 1)
        if events == 0:
            author, offset = read_str(data, offset)
            digest, offset = read_varint(data, offset)
            if author == source and data[offset:] == b"\x00":
                if source not in self.latest or self.latest[source][0] != digest:
                    self.latest[source] = (digest, time.monotonic())
                return
        # An event or full sync supersedes the previous digest-only observation.
        self.latest.pop(source, None)

    async def wait(self, nodes, accepted, since, errors, timeout=65):
        while True:
            if errors:
                raise RuntimeError(f"membership relay errors: {errors[:3]}")
            matching = {node: self.latest[node] for node in nodes
                        if node in self.latest and self.latest[node][0] in accepted
                        and since <= self.latest[node][1] <= since + timeout}
            digests = {digest for digest, _ in matching.values()}
            if len(matching) == len(nodes) and len(digests) == 1:
                return {node: (digest, at - since) for node, (digest, at) in matching.items()}
            if time.monotonic() - since >= timeout:
                raise RuntimeError(f"membership agreement timed out: missing={set(nodes)-matching.keys()}, "
                                   f"current matching digests={digests}")
            await asyncio.sleep(.02)


async def measure(binaries, root, processes, args):
    nodes = [f"bw-{i:03}" for i in range(args.nodes)]
    hub = nodes[0]
    expected = {}
    errors = []
    links = Counter()
    observed = {n: Counter() for n in nodes}
    classes = {n: defaultdict(Counter) for n in nodes}
    tasks = set()
    views = MembershipObservations()
    proxy_ports = {}
    victim = nodes[-1]
    fault_started = False
    sampling = False
    closing = False

    async def pipe(reader, writer, source, dest):
        decoder = wire.FrameDecoder()
        while chunk := await reader.read(65536):
            writer.write(chunk)
            await writer.drain()
            decoder.feed(chunk)
            while (frame := decoder.next_frame()) is not None:
                length = wire.BODY_FIXED_OVERHEAD + 4 + len(frame.path.encode()) + len(frame.type_key.encode()) + len(frame.payload)
                gossip = frame.ft == wire.FT_SYSTEM_EVENT and frame.payload[:1] == b"\x10"
                if gossip:
                    views.record(source, frame.payload)
                    if sampling and frame.payload != expected[source]:
                        errors.append(f"unexpected member view from {source}")
                if sampling:
                    kind = f"wire-{frame.ft:02x}"
                    if frame.ft == wire.FT_SYSTEM_EVENT:
                        kind = f"system-{frame.payload[:1].hex()}-{frame.path}-{frame.type_key}"
                    if frame.ft == wire.FT_SYSTEM_EVENT and frame.payload[:1] == b"\x22":
                        if frame.payload != b"\x22" + put_str(source) + b"\x00":
                            raise ValueError("unexpected nonempty directory during idle sample")
                    classes[source][kind]["frames"] += 1
                    classes[source][kind]["bytes"] += length
                    observed[source]["tx"] += length
                    observed[dest]["rx"] += length
                    if gossip:
                        observed[source]["gossip_tx"] += length
                        observed[dest]["gossip_rx"] += length
                        observed[source]["gossip_frames_tx"] += 1
                    if frame.ft in (wire.FT_TELL, wire.FT_ASK, wire.FT_REPLY, wire.FT_REPLY_ERR):
                        errors.append(f"business frame during idle interval: {source}")

    async def relay(reader, writer, leaf, port):
        peer_writer = None
        links[leaf] += 1
        try:
            peer_reader, peer_writer = await asyncio.open_connection("127.0.0.1", port)
            flows = [asyncio.create_task(pipe(reader, peer_writer, leaf, hub)),
                     asyncio.create_task(pipe(peer_reader, writer, hub, leaf))]
            try:
                complete, _ = await asyncio.wait(flows, return_when=asyncio.FIRST_COMPLETED)
                for flow in complete:
                    flow.result()
            finally:
                for flow in flows:
                    flow.cancel()
                await asyncio.gather(*flows, return_exceptions=True)
        except (ConnectionError, EOFError) as error:
            if not closing and not (fault_started and leaf == victim):
                errors.append(f"{leaf}: {error!r}")
        except Exception as error:
            errors.append(f"{leaf}: {error!r}")
        finally:
            if not closing and not (fault_started and leaf == victim):
                errors.append(f"{leaf}: link ended")
            writer.close()
            if peer_writer:
                peer_writer.close()

    async def start(node, seeds):
        directory = root / node
        directory.mkdir(exist_ok=True)
        (directory / "node.toml").write_text(
            f'[remote.node]\nnode_id="{node}"\n[remote.security]\nmode="insecure-development"\n'
            f'[swim]\nmode="{args.mode}"\n')
        if args.period_ms:
            with (directory / "node.toml").open("a") as config:
                config.write(f"probe_interval_ms={args.period_ms}\n")
        launch_node(binaries, root, processes, node, "hub" if node == hub else "normal", seeds, [])
        return await asyncio.to_thread(ready, root, node, processes[node])

    async with AsyncExitStack() as stack:
        try:
            addresses = {hub: await start(hub, [])}
            hub_port = int(addresses[hub].rsplit(":", 1)[1])
            async def attach(leaf):
                def accept(reader, writer):
                    task = asyncio.create_task(relay(reader, writer, leaf, hub_port))
                    tasks.add(task)
                    task.add_done_callback(tasks.discard)
                server = await asyncio.start_server(accept, "127.0.0.1", 0)
                await stack.enter_async_context(server)
                port = server.sockets[0].getsockname()[1]
                proxy_ports[leaf] = port
                addresses[leaf] = await start(leaf, [f"{hub}=127.0.0.1:{port}"])
            for i in range(1, len(nodes), 8):
                await asyncio.gather(*(attach(n) for n in nodes[i:i+8]))

            digest = 0
            for node, addr in addresses.items():
                digest ^= record_digest(node, addr)
            for node in nodes:
                expected[node] = b"\x10\x00" + put_str(node) + put_varint(digest) + b"\0"
            initial_at = views.begin()
            await views.wait(nodes, {digest}, initial_at, errors, timeout=150)
            if links != Counter(nodes[1:]) or connected_pairs(processes):
                raise RuntimeError("links differ from the observed star")
            start_time = time.monotonic()
            sampling = True
            await asyncio.sleep(args.seconds)
            sampling = False
            elapsed = time.monotonic() - start_time
            if links != Counter(nodes[1:]) or connected_pairs(processes):
                raise RuntimeError("unexpected direct link or reconnect")
            missing = [n for n in nodes if not observed[n]["gossip_frames_tx"]]
            if errors or missing:
                raise RuntimeError(f"invalid sample: {errors[:4]}, silent nodes: {missing}")
            metrics = ("tx", "rx", "gossip_tx", "gossip_rx")
            maxima = {metric: max(row[metric] for row in observed.values()) / elapsed
                      for metric in metrics}
            for node in nodes:
                if sum(item["bytes"] for item in classes[node].values()) != observed[node]["tx"]:
                    raise RuntimeError(f"inconsistent Wire byte counts for {node}")
            within_budget = maxima["tx"] <= args.max_tx_bps
            print(json.dumps(dict(
                phase="idle", period_ms=args.period_ms, mode=args.mode, nodes=len(nodes),
                links=len(links), expected_digest=digest, seconds=elapsed,
                wire_bytes=observed, frame_classes=classes, peak_node_bytes_per_second=maxima,
                limit_Bps=args.max_tx_bps, all_tx_within_budget=within_budget,
            )), flush=True)
            if args.fault != "none":
                fault_started = True
                await recover(args.fault, nodes, hub, victim, addresses, processes, root, views,
                              proxy_ports[victim], start, digest, errors, links)
            if not within_budget:
                raise RuntimeError(f"maximum idle TX {maxima['tx']:.2f} B/s exceeds {args.max_tx_bps} B/s")
        finally:
            closing = True
            for task in list(tasks):
                task.cancel()
            await asyncio.gather(*tasks, return_exceptions=True)


async def readback_once(addresses, hub, victim, value):
    """Write through the hub and check the exact value on a separate destination socket."""
    async def open_peer(node, identity, stack):
        host, port = addresses[node].rsplit(":", 1)
        reader, writer = await asyncio.open_connection(host, int(port))
        stack.callback(writer.close)
        conn = KvConnection(reader, writer)
        writer.write(wire.build_frame(wire.FT_HANDSHAKE, 0, "", "", wire.handshake_body(identity, 1)))
        await writer.drain()
        ack = await conn.receive()
        if ack.ft != wire.FT_HANDSHAKE_ACK:
            raise RuntimeError(f"{node} refused observer handshake")
        peer = wire.decode_handshake(ack.payload, acknowledgement=True)
        if peer["node_id"] != node or peer["chosen_codec"] != "bin":
            raise RuntimeError(f"unexpected observer peer {peer}")
        return conn

    async with AsyncExitStack() as stack:
        source = await open_peer(hub, "write-observer", stack)
        if not await source.kv(victim, "replacement-proof", value, write=True):
            return False
        direct = await open_peer(victim, "read-observer", stack)
        return await direct.kv(victim, "replacement-proof", value)


async def first_readback(addresses, hub, victim, restart_at, generation):
    attempts = []
    deadline = restart_at + 30
    while time.monotonic() < deadline:
        begin = time.monotonic()
        value = f"{generation}/{len(attempts) + 1}"
        try:
            ok = await asyncio.wait_for(readback_once(addresses, hub, victim, value),
                                        min(2, deadline - begin))
            result = "readback" if ok else "unreachable"
        except (asyncio.TimeoutError, ConnectionError, EOFError) as exc:
            result = type(exc).__name__
        end = time.monotonic()
        attempts.append(dict(start_s=begin - restart_at, end_s=end - restart_at, result=result))
        if result == "readback":
            return attempts
        await asyncio.sleep(.05)
    raise RuntimeError(f"replacement readback deadline: {attempts}")


async def recover(fault, nodes, hub, victim, addresses, processes, root, views,
                  proxy_port, start, initial_digest, errors, links):
    generation = secrets.token_hex(12)
    if not await asyncio.wait_for(readback_once(addresses, hub, victim, generation + "/before"), 8):
        raise RuntimeError("business readback failed on healthy topology")
    # Ordinary Wire clients are registered as provisional TCP peers. Their
    # closed links leave version-zero tombstones in this fresh cluster.
    initial_digest ^= record_digest("write-observer", ":0", 0, 2)
    initial_digest ^= record_digest("read-observer", ":0", 0, 2)
    baseline_at = views.begin()
    baseline = await views.wait(nodes, {initial_digest}, baseline_at, errors)
    proc = processes[victim]
    old_address = addresses[victim]
    others = initial_digest ^ record_digest(victim, old_address)
    fault_at = views.begin()
    if fault == "stop":
        os.kill(proc.pid, signal.SIGSTOP)
    else:
        proc.kill()
        if await asyncio.to_thread(proc.wait, 5) != -signal.SIGKILL:
            raise RuntimeError("old process did not exit with SIGKILL")
    dead = others ^ record_digest(victim, old_address, 1, 2)
    dead_views = {}
    if fault != "immediate":
        dead_views = await views.wait(set(nodes) - {victim}, {dead}, fault_at, errors)
    if fault == "stop":
        if proc.poll() is not None:
            raise RuntimeError("suspended node exited before replacement")
        proc.kill()
        if await asyncio.to_thread(proc.wait, 5) != -signal.SIGKILL:
            raise RuntimeError("old process did not exit with SIGKILL")

    (root / victim / "ready").unlink()
    restart_at = views.begin()
    addresses[victim] = await start(victim, [f"{hub}=127.0.0.1:{proxy_port}"])
    ready_at = time.monotonic()
    if processes[victim].pid == proc.pid or addresses[victim] == old_address:
        raise RuntimeError("replacement requires a distinct process and listening address")
    versions = {others ^ record_digest(victim, addresses[victim], version, 0): version
                for version in range(1, 33)}

    # The relays keep recording during the business probe. Check their current
    # agreement after readback so a subsequent regression cannot be hidden.
    attempts = await first_readback(addresses, hub, victim, restart_at, generation)
    print(json.dumps(dict(phase="business", fault=fault, attempts=attempts,
                          first_business_after_restart_s=attempts[-1]["end_s"],
                          first_business_after_fault_s=restart_at - fault_at + attempts[-1]["end_s"])), flush=True)
    alive = await views.wait(nodes, versions, restart_at, errors)
    expected_links = Counter(nodes[1:])
    expected_links[victim] += 1
    if links != expected_links or connected_pairs(processes) or errors:
        raise RuntimeError(f"unexpected links or relay errors during replacement: {errors[:3]}")
    print(json.dumps(dict(
        phase="recovered", fault=fault, old_pid=proc.pid, new_pid=processes[victim].pid,
        old_address=old_address, new_address=addresses[victim],
        dead_nodes=len(dead_views), hub_dead_s=dead_views[hub][1] if dead_views else None,
        last_dead_s=max((x[1] for x in dead_views.values()), default=None),
        restart_after_fault_s=restart_at - fault_at, ready_after_restart_s=ready_at - restart_at,
        observer_baseline_nodes=len(baseline), attempts=attempts, first_business_after_restart_s=attempts[-1]["end_s"],
        first_business_after_fault_s=restart_at - fault_at + attempts[-1]["end_s"],
        restored_nodes=len(alive), last_alive_s=max(x[1] for x in alive.values()),
        incarnation=versions[alive[hub][0]], healthy_readback=True, hub_write_direct_read=True,
    )), flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("binaries", type=Path)
    parser.add_argument("mode", choices=("digest", "auto"))
    parser.add_argument("nodes", type=int)
    parser.add_argument("seconds", type=float)
    parser.add_argument("period_ms", type=int)
    parser.add_argument("fault", choices=("none", "kill", "stop", "immediate"))
    parser.add_argument("--max-tx-bps", type=int, default=10000)
    args = parser.parse_args()
    if args.nodes < 2 or args.seconds <= 0 or args.period_ms < 0:
        parser.error("at least two nodes, a positive sample window and a nonnegative interval are required")
    if args.mode == "auto" and args.nodes <= 200:
        parser.error("use digest mode for 200 or fewer nodes")
    if args.max_tx_bps < 1:
        parser.error("--max-tx-bps must be positive")
    run_isolated(lambda bins, root, processes: asyncio.run(measure(bins, root, processes, args)), args.binaries.resolve())
