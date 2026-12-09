# SPDX-License-Identifier: AGPL-3.0-only
"""Run one end of cross_host_mesh.py. Control messages travel over stdio."""
import asyncio
from contextlib import AsyncExitStack
import hashlib
import json
from pathlib import Path
import ssl
import subprocess
import sys
import tempfile
import time

from full_cluster import create_ca, launch_node, profile, ready
from hub_mesh import KvConnection


def nodes(side, count):
    return [f"mesh-{side}-{n}" for n in range(count)]


def sockets(processes):
    owners = {str(proc.pid): name for name, proc in processes.items()}
    result = subprocess.run(["lsof", "-nP", "-a", "-p", ",".join(owners), "-iTCP",
                             "-sTCP:ESTABLISHED", "-Fpn"], capture_output=True, text=True)
    if result.returncode and (result.returncode != 1 or result.stderr.strip()):
        raise RuntimeError(result.stderr)
    observed = {}
    for line in result.stdout.splitlines():
        if line.startswith("p"):
            owner = owners[line[1:]]
        elif line.startswith("n"):
            src, dst = line[1:].split("->")
            if (src, dst) in observed:
                raise RuntimeError(f"duplicate socket {src} -> {dst}")
            observed[src, dst] = owner
    local = sorted([owner, observed[dst, src]] for (src, dst), owner in observed.items()
                   if (dst, src) in observed and src < dst)
    external = [(owner, src, dst) for (src, dst), owner in observed.items()
                if (dst, src) not in observed]
    return sorted(sorted(pair) for pair in local), external


class Cluster:
    def __init__(self, root, binary, side, count):
        self.root, self.binary = root, binary
        self.hub, *self.workers = nodes(side, count)
        self.processes = {}
        self.endpoints = {}
        create_ca(root)
        for serial, node in enumerate([self.hub, *self.workers, "fold-probe"], 1):
            profile(root, node, serial, node == self.hub)

    def start_node(self, name, bind, seeds):
        hub = name == self.hub
        prefixes = [f"parrot://{worker}/" for worker in self.workers] if hub else []
        (self.root / name / "ready").unlink(missing_ok=True)
        launch_node(self.binary.parent, self.root, self.processes, name, "hub" if hub else "normal",
                    seeds, prefixes, bind=bind, worker_threads=1)
        self.endpoints[name] = ready(self.root, name, self.processes[name])
        return self.endpoints[name]

    def inventory(self):
        expected = sorted(sorted((self.hub, worker)) for worker in self.workers)
        until = time.monotonic() + 30
        while True:
            local, other = sockets(self.processes)
            if local == expected and len(other) == 1 and other[0][0] == self.hub:
                return dict(workers=len(local), local_pairs=local, external=other[0])
            if time.monotonic() >= until:
                raise RuntimeError(f"expected {len(expected)} local pairs and one hub uplink, "
                                   f"observed {len(local)} local, external={other[:8]}")
            time.sleep(0.25)

    async def business(self, action, targets, generation):
        tls = ssl.create_default_context(cafile=self.root / "ca.pem")
        tls.load_cert_chain(self.root / "fold-probe/cert.pem", self.root / "fold-probe/key.pem")
        async with AsyncExitStack() as stack:
            if action in ("reachable", "write", "unreachable"):
                host, port = self.endpoints[self.hub].rsplit(":", 1)
                entry = await KvConnection.connect(self.hub, int(port), tls, stack, host=host)
                if action == "reachable":
                    retries = 0
                    start = time.monotonic()
                    for node in targets:
                        while not await entry.kv(node, generation, None):
                            retries += 1
                            await asyncio.sleep(0.05)
                    return dict(count=len(targets), route_retries=retries,
                                elapsed_s=time.monotonic() - start)
                for node in targets:
                    ok = await entry.kv(node, generation, generation + "/" + node, write=True)
                    if ok != (action == "write"):
                        raise RuntimeError(f"{self.hub} -> {node} unexpected write receipt: {ok}")
            else:
                for node in targets:
                    async with AsyncExitStack() as direct_stack:
                        host, port = self.endpoints[node].rsplit(":", 1)
                        direct = await KvConnection.connect(node, int(port), tls, direct_stack, host=host)
                        expected = None if action == "missing" else generation + "/" + node
                        if not await direct.kv(node, generation, expected):
                            raise RuntimeError(f"destination {node} did not serve its own key")
            return len(targets)

    def command(self, msg):
        op = msg["op"]
        if op == "trust":
            ssl.PEM_cert_to_DER_cert(msg["ca"])
            with (self.root / "ca.pem").open("a") as bundle:
                bundle.write(msg["ca"])
        elif op == "hub":
            addr = self.start_node(self.hub, msg["bind"], msg["seeds"])
            return dict(endpoint=addr, pid=self.processes[self.hub].pid)
        elif op == "workers":
            for node in self.workers:
                self.start_node(node, "127.0.0.1:0", [self.hub + "=" + self.endpoints[self.hub]])
            return len(self.workers)
        elif op == "inventory":
            return self.inventory()
        elif op in ("read", "write", "unreachable", "missing", "reachable"):
            return asyncio.run(asyncio.wait_for(self.business(op, msg["targets"], msg["generation"]),
                                                10 if op == "reachable" else 90))
        elif op == "stop_hub":
            proc = self.processes[self.hub]
            proc.terminate()
            if proc.wait(timeout=20) != 0:
                raise RuntimeError("hub shutdown failed")
            del self.processes[self.hub]
            return proc.pid
        else:
            raise ValueError(op)

    def close(self):
        processes = list(self.processes.values())
        for proc in processes:
            proc.terminate()
        deadline = time.monotonic() + 25
        codes = []
        for proc in processes:
            try:
                codes.append(proc.wait(timeout=max(0, deadline - time.monotonic())))
            except subprocess.TimeoutExpired:
                proc.kill()
                codes.append(proc.wait())
        if any(codes):
            raise RuntimeError(f"node shutdown codes: {codes}")


def serve(binary, side, count):
    if binary.name != "parrot-node" or not 2 <= count <= 200 or side not in ("a", "b"):
        raise ValueError("expected parrot-node, side a/b and 2..200 nodes")
    with tempfile.TemporaryDirectory(prefix="parrot-physical-mesh-") as temp:
        cluster = Cluster(Path(temp), binary, side, count)
        try:
            print(json.dumps(dict(ca=(cluster.root / "ca.pem").read_text(),
                                  sha256=hashlib.sha256(binary.read_bytes()).hexdigest())), flush=True)
            for line in sys.stdin:
                result = cluster.command(json.loads(line))
                print(json.dumps(result), flush=True)
        finally:
            cluster.close()


if __name__ == "__main__":
    serve(Path(sys.argv[1]).resolve(), sys.argv[2], int(sys.argv[3]))
