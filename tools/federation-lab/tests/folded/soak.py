# SPDX-License-Identifier: AGPL-3.0-only
"""Run the 24/72-hour folded-node workload on Linux. --smoke exercises its lifecycle."""
import argparse
import asyncio
from contextlib import AsyncExitStack
from datetime import datetime, timezone
import hashlib
from itertools import combinations
import json
import os
from pathlib import Path
import signal
import ssl
import stat
import time

from full_cluster import create_ca, launch_node, profile, ready, run_isolated
from hub_mesh import KvConnection, gather_requests, verify_writes, wait_pairs


HOUR = 3600
GROWTH = {"rss_kib": 32 * 1024, "fds": 16, "linux_tasks": 4}
DISK_GROWTH = 256 * 1024 * 1024


def now():
    return datetime.now(timezone.utc).isoformat(timespec="seconds")


def disk_usage(root, descriptors):
    allocated = {}
    for path in root.rglob("*"):
        try:
            info = path.lstat()
        except FileNotFoundError:
            continue
        if stat.S_ISREG(info.st_mode):
            allocated[info.st_dev, info.st_ino] = info.st_blocks * 512

    unlinked = {}
    prefix = os.path.join(root.resolve(), "")
    for descriptor in descriptors:
        try:
            name = os.readlink(descriptor)
            if not (name.startswith(prefix) and name.endswith(" (deleted)")):
                continue
            # A node may close and reuse the FD while we sample it. Pin the
            # object and check its location before attributing its blocks.
            held = os.open(descriptor, os.O_PATH)
        except FileNotFoundError:
            continue
        try:
            info = os.fstat(held)
            if (stat.S_ISREG(info.st_mode) and info.st_nlink == 0
                    and os.readlink(f"/proc/self/fd/{held}").startswith(prefix)):
                unlinked[info.st_dev, info.st_ino] = info.st_blocks * 512
        finally:
            os.close(held)
    allocated.update(unlinked)
    return sum(allocated.values()), sum(unlinked.values())


def sample(root, processes):
    metrics = {}
    descriptors = []
    for name, proc in processes.items():
        if proc.poll() is not None:
            raise RuntimeError(f"{name} exited during load with status {proc.returncode}")
        path = Path("/proc") / str(proc.pid)
        rss = next(row for row in (path / "status").read_text().splitlines() if row.startswith("VmRSS:"))
        fds = list((path / "fd").iterdir())
        metrics[name] = {"rss_kib": int(rss.split()[1]), "fds": len(fds),
                         "linux_tasks": len(list((path / "task").iterdir()))}
        descriptors.extend(fds)
    disk, unlinked = disk_usage(root, descriptors)
    return {"nodes": metrics, "node_files_allocated_bytes": disk, "open_unlinked_bytes": unlinked}


def check_growth(initial, current):
    if initial["nodes"].keys() != current["nodes"].keys():
        raise RuntimeError("the sampled node population changed")
    for name, values in current["nodes"].items():
        for key, limit in GROWTH.items():
            growth = values[key] - initial["nodes"][name][key]
            if growth > limit:
                raise RuntimeError(f"{name} {key} grew by {growth}, limit {limit}")
    if current["node_files_allocated_bytes"] - initial["node_files_allocated_bytes"] > DISK_GROWTH:
        raise RuntimeError("node files exceeded the disk growth limit")


async def run_load(root, processes, hubs, workers, endpoints, plan, output):
    pairs = {tuple(sorted(pair)) for pair in [*combinations(hubs, 2), *zip(hubs, workers)]}
    await wait_pairs(processes, pairs)
    tls = ssl.create_default_context(cafile=root / "ca.pem")
    tls.load_cert_chain(root / "fold-probe/cert.pem", root / "fold-probe/key.pem")

    async def round_trip(*, warm_up=False):
        async with AsyncExitStack() as stack:
            names = hubs + workers
            clients = dict(zip(names, await gather_requests(*(
                KvConnection.connect(n, int(endpoints[n].rsplit(":", 1)[1]), tls, stack) for n in names))))
            if warm_up:
                async def publish(worker):
                    if not await clients[worker].kv(worker, "soak-ready", worker, write=True):
                        raise RuntimeError(f"local readiness write failed for {worker}")

                async def observe(index, hub):
                    for other, worker in enumerate(workers):
                        if other != index:
                            while not await clients[hub].kv(worker, "soak-ready", worker):
                                await asyncio.sleep(0.05)

                await gather_requests(*(publish(worker) for worker in workers))
                await gather_requests(*(observe(i, hub) for i, hub in enumerate(hubs)))
            else:
                await verify_writes(hubs, workers, clients, clients)

    # Live TCP peers can precede the first route advertisement. Establish the
    # data-plane readiness boundary before starting the continuous load clock.
    await asyncio.wait_for(round_trip(warm_up=True), plan["route_readiness_timeout_seconds"])
    start = time.monotonic()
    baseline = None
    checkpoints = iter(plan["checkpoint_seconds"])
    checkpoint = next(checkpoints)
    number = 0
    total = 0
    with (output / "rounds.jsonl").open("x", buffering=1) as log:
        while checkpoint is not None:
            due = start + number * plan["interval_seconds"]
            await asyncio.sleep(max(0, due - time.monotonic()))
            began = time.monotonic()
            if began - due > plan["maximum_start_lag_seconds"]:
                raise RuntimeError(f"missed load interval {number}")
            await asyncio.wait_for(round_trip(), plan["round_timeout_seconds"])
            metrics = sample(root, processes)
            elapsed = time.monotonic() - start
            total += plan["writes_per_round"]
            record = {"round": number, "utc": now(), "elapsed_seconds": elapsed,
                      "start_lag_seconds": began - due, "target_readbacks": total, **metrics}
            print(json.dumps(record), file=log)
            latest_sample = due + plan["maximum_start_lag_seconds"] + plan["round_timeout_seconds"]
            if start + elapsed > latest_sample:
                raise RuntimeError(f"round {number} exceeded its sampling deadline")
            if baseline is None:
                baseline = metrics
            check_growth(baseline, metrics)
            if began - start >= checkpoint:
                await wait_pairs(processes, pairs)
                receipt = {"checkpoint_seconds": checkpoint, "utc": now(), "elapsed_seconds": elapsed,
                           "rounds": number + 1, "target_readbacks": total, "verified_pairs": len(pairs)}
                (output / f"checkpoint-{checkpoint}.json").write_text(json.dumps(receipt) + "\n")
                checkpoint = next(checkpoints, None)
            number += 1


def launch(binaries, root, processes, plan, output):
    hubs = [f"fold-c{i}-n0" for i in range(plan["clusters"])]
    workers = [f"fold-c{i}-n1" for i in range(plan["clusters"])]
    create_ca(root)
    for serial, name in enumerate(hubs + workers + ["fold-probe"], 1):
        profile(root, name, serial, name in hubs)
    endpoints = {}
    for i, hub in enumerate(hubs):
        seeds = [f"{peer}={endpoints[peer]}" for peer in hubs[:i]]
        launch_node(binaries, root, processes, hub, "hub", seeds, [f"parrot://{workers[i]}/"], worker_threads=1)
        endpoints[hub] = ready(root, hub, processes[hub])
    for hub, worker in zip(hubs, workers):
        launch_node(binaries, root, processes, worker, "normal", [f"{hub}={endpoints[hub]}"], [],
                    worker_threads=1)
        endpoints[worker] = ready(root, worker, processes[worker])
    asyncio.run(run_load(root, processes, hubs, workers, endpoints, plan, output))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binaries", type=Path)
    parser.add_argument("output", type=Path, help="new directory for plan, samples and outcome")
    parser.add_argument("--smoke", action="store_true")
    args = parser.parse_args()
    binaries = args.binaries.resolve()
    clusters = 3 if args.smoke else 50
    plan = {"mode": "smoke" if args.smoke else "72h", "clusters": clusters,
            "nodes_per_cluster": 2, "interval_seconds": 3 if args.smoke else 60,
            "maximum_start_lag_seconds": 10, "round_timeout_seconds": 45, "route_readiness_timeout_seconds": 10,
            "checkpoint_seconds": [3, 6] if args.smoke else [24 * HOUR, 72 * HOUR],
            "writes_per_round": clusters * (clusters - 1), "per_node_growth_limits": GROWTH,
            "disk_accounting": "regular deployment inodes including open unlinked files held by nodes",
            "deployment_file_growth_limit_bytes": DISK_GROWTH, "utc": now(),
            "node_sha256": hashlib.sha256((binaries / "parrot-node").read_bytes()).hexdigest()}
    output = args.output.resolve()
    output.mkdir(exist_ok=False)
    (output / "plan.json").write_text(json.dumps(plan, indent=2) + "\n")

    def terminate(signum, _frame):
        raise SystemExit(128 + signum)

    signal.signal(signal.SIGTERM, terminate)
    try:
        run_isolated(lambda b, r, p: launch(b, r, p, plan, output), binaries)
    except BaseException as error:
        (output / "outcome.json").write_text(json.dumps({"passed": False, "utc": now(),
                                                         "error": f"{type(error).__name__}: {error}"}) + "\n")
        raise
    (output / "outcome.json").write_text(json.dumps({"passed": True, "utc": now(), "mode": plan["mode"],
                                                     "orderly_shutdown": True}) + "\n")


if __name__ == "__main__":
    main()
