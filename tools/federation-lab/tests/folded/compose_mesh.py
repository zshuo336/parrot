# SPDX-License-Identifier: AGPL-3.0-only
"""Verify a generated folded deployment on a native Linux Docker bridge."""
import argparse
import asyncio
from collections import Counter
from contextlib import AsyncExitStack
from ipaddress import IPv4Interface
import json
import os
from pathlib import Path
import shutil
import signal
import ssl
import subprocess
import sys
import tempfile
import time

from full_cluster import create_ca, profile
from hub_mesh import CLUSTERS, KvConnection, gather_requests, verify_writes
from sessions import HealthcheckCapture, verify as verify_sessions


def check_bridge_capacity(clusters, containers_per_cluster):
    limit_file = Path("/proc/sys/net/ipv4/neigh/default/gc_thresh3")
    if not limit_file.exists():
        return
    limit = int(limit_file.read_text())
    peers = clusters * (clusters - 1) + 2 * clusters * (containers_per_cluster - 1)
    # check_data visits every container from the host. Both ends learn a
    # neighbour on its worker bridge, including the host-facing side of hubs.
    probe = 2 * clusters * containers_per_cluster
    required = peers + probe
    print(f"bridge_peer_neighbors={peers} host_probe_neighbors={probe} "
          f"planned_neighbors={required} host_gc_thresh3={limit}", flush=True)
    if limit < required:
        raise RuntimeError(
            f"IPv4 neighbour capacity is {limit}, below the {required} planned entries "
            f"({peers} inter-container and {probe} for host probes). Provision the Docker "
            "host with headroom for its other neighbours before this run."
        )


def service_addresses(services, project, captured_ids):
    # Container names survive replacement. Bind the business probes to the
    # same container IDs that produced the verified physical graph.
    listing = subprocess.check_output([
        "docker", "ps", "--no-trunc", "--filter", f"label=com.docker.compose.project={project}",
        "--format", '{{.ID}} {{.Label "com.docker.compose.service"}} {{.Networks}}',
    ], text=True)
    segments = {}
    memberships = Counter()
    for row in listing.splitlines():
        cid, service, attached = row.split()
        if service in segments or service not in services or captured_ids.get(service) != cid:
            raise RuntimeError(f"unexpected container for {service}: {cid}")
        declared = list(services[service].get("networks", ["default"]))
        if set(attached.split(",")) != {f"{project}_{name}" for name in declared}:
            raise RuntimeError(f"unexpected network attachments for {service}: {attached}")
        segment, = (name for name in declared if name != "hubs")
        segments[service] = f"{project}_{segment}"
        memberships.update(declared)
    if segments.keys() != services.keys():
        raise RuntimeError("running services differ from the generated deployment")

    # A single bridge inspection supplies all endpoint IPs on that segment.
    # Read each worker-facing bridge once, including those shared with hubs.
    bridges = subprocess.check_output([
        "docker", "network", "inspect", "--format", "{{.Name}} {{json .Containers}}",
        *sorted(set(segments.values())),
    ], text=True)
    endpoints = {}
    for row in bridges.splitlines():
        name, records = row.split(" ", 1)
        endpoints[name] = json.loads(records)
    addresses = {}
    for service, name in segments.items():
        endpoint = (endpoints.get(name) or {}).get(captured_ids[service])
        if not endpoint or not endpoint.get("IPv4Address"):
            raise RuntimeError(f"missing bridge IPv4 endpoint for {service} on {name}")
        addresses[service] = str(IPv4Interface(endpoint["IPv4Address"]).ip)
    print("bridge_memberships=" + json.dumps(memberships, sort_keys=True), flush=True)
    return addresses


async def check_data(root, addresses, hubs, groups, fold):
    if len(groups) != len(hubs) or not groups or not groups[0] or any(
            len(group) != len(groups[0]) for group in groups):
        raise ValueError("every cluster must supply the same nonzero number of worker destinations")
    tls = ssl.create_default_context(cafile=root / "ca.pem")
    tls.load_cert_chain(root / "fold-probe/cert.pem", root / "fold-probe/key.pem")

    async def link(node, cluster, logical, stack):
        service = f"fold-c{cluster}-n{logical // fold}"
        return await asyncio.wait_for(KvConnection.connect(
            node, 9801 + logical % fold, tls, stack, host=addresses[service]), 10)

    async with AsyncExitStack() as entries_stack:
        entries = dict(zip(hubs, await gather_requests(
            *(link(hub, i, 0, entries_stack) for i, hub in enumerate(hubs)))))
        # Hold one target connection per cluster. Every nonlocal ingress writes
        # its own key, then the actual target reads the entire column back.
        verified = 0
        for logical, workers in enumerate(zip(*groups), 1):
            async with AsyncExitStack() as worker_stack:
                direct = dict(zip(workers, await gather_requests(
                    *(link(worker, i, logical, worker_stack) for i, worker in enumerate(workers)))))
                await asyncio.wait_for(verify_writes(hubs, workers, entries, direct), 120)
                verified += len(workers) * (len(hubs) - 1)
        print(f"verified_cross_cluster_writes_total={verified}", flush=True)


def run(generator, image, root, clusters, nodes_per_cluster, fold, startup_batch=32):
    if startup_batch < 1:
        raise ValueError("startup batch must be positive")
    containers_per_cluster = (nodes_per_cluster + fold - 1) // fold
    check_bridge_capacity(clusters, containers_per_cluster)
    # Bind 7000..7049 on host loopback as specified by the generator.
    bundle = root / "deployment"
    compose_file = bundle / "compose.yaml"
    project = "parrot-" + root.name.replace("_", "-").lower()
    compose = ["docker", "compose", "--parallel", "8", "-p", project, "-f", str(compose_file)]
    env = dict(os.environ, PARROT_NODE_IMAGE=image)
    subprocess.run([generator, "composegen", "--clusters", str(clusters), "--nodes-per-cluster", str(nodes_per_cluster),
                    "--fold", str(fold), "--realm", "fold", "--node-configs", "../profiles",
                    "--out-dir", bundle], check=True)
    services = json.loads(subprocess.check_output(
        [*compose, "config", "--format", "json"], env=env))["services"]
    capture = HealthcheckCapture(root, services)
    compose.extend(["-f", str(capture.override)])
    hubs = [f"fold-c{i}-n0" for i in range(clusters)]
    groups = [[f"fold-c{i}-n{j}" for j in range(1, nodes_per_cluster)] for i in range(clusters)]
    workers = [worker for group in groups for worker in group]
    create_ca(root)
    profile(root, "fold-probe", 1, False)
    profiles = root / "profiles"
    profiles.mkdir()
    for serial, node in enumerate([*hubs, *workers], 2):
        profile(root, node, serial, node in hubs)
        directory = root / node
        config = directory / "node.toml"
        config.write_text(config.read_text().replace('"../ca.pem"', '"ca.pem"'))
        shutil.copyfile(root / "ca.pem", directory / "ca.pem")
        # The service user can only see its read-only profile mount. The host's
        # 0700 parent keeps these temporary credentials private to the lab.
        for name in ("node.toml", "ca.pem", "cert.pem", "key.pem"):
            (directory / name).chmod(0o444)
        directory.chmod(0o755)
        directory.rename(profiles / node)
    try:
        up = [*compose, "up", "-d", "--no-build", "--pull", "never", "--wait", "--wait-timeout", "120"]
        # The last hub has all earlier hubs as DNS seeds. Start it alone so the
        # missing names are deterministic, then verify the same process survives.
        late = hubs[-1]
        subprocess.run([*up, "--no-deps", late], env=env, check=True, timeout=150)
        def started_service():
            cid = subprocess.check_output([*compose, "ps", "-q", late], text=True, env=env).strip()
            return subprocess.check_output(["docker", "inspect", "--format",
                                            "{{.Id}} {{.State.StartedAt}} {{.RestartCount}}", cid], text=True)
        first = started_service()
        print(f"isolated_ready={late} absent_hub_names={len(hubs) - 1}", flush=True)
        # Admit hubs first, then distribute each wave of worker containers across clusters.
        # Compose's --parallel limits API calls, while --wait here bounds cold starts.
        remaining = [hub for hub in hubs if hub != late]
        remaining.extend(f"fold-c{c}-n{slot}" for slot in range(1, containers_per_cluster)
                         for c in range(clusters))
        if set(remaining) | {late} != set(services):
            raise RuntimeError("startup plan differs from the generated services")
        for start in range(0, len(remaining), startup_batch):
            wave = remaining[start:start + startup_batch]
            began = time.monotonic()
            subprocess.run([*up, "--no-deps", *wave], env=env, check=True, timeout=240)
            print("startup_wave=" + json.dumps({"ready": len(wave),
                                                "elapsed_s": round(time.monotonic() - began, 3)}),
                  flush=True)
        if started_service() != first:
            raise RuntimeError("initial service restarted during DNS discovery")
        deadline = time.monotonic() + 60
        while True:
            try:
                verify_sessions(project, str(compose_file), "fold", clusters, nodes_per_cluster,
                                deadline=deadline, capture=capture)
                break
            except RuntimeError:
                if time.monotonic() >= deadline:
                    raise
                time.sleep(0.25)
        addresses = service_addresses(services, project, capture.container_ids)
        asyncio.run(check_data(root, addresses, hubs, groups, fold))
    except Exception as error:
        print(f"folded deployment failed: {type(error).__name__}: {error}", file=sys.stderr, flush=True)
        for cid in subprocess.check_output([*compose, "ps", "-aq"], env=env, text=True).split():
            state = json.loads(subprocess.check_output(["docker", "inspect", "--format", "{{json .State}}", cid]))
            health = state.get("Health", {})
            if health.get("Status") != "healthy":
                print(f"health {cid} {health}", flush=True)
        subprocess.run([*compose, "logs", "--tail", "5", "--no-color"], env=env, check=False)
        raise
    finally:
        subprocess.run([*compose, "down", "--timeout", "15"], env=env, check=True, timeout=240)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("generator", type=Path)
    parser.add_argument("image")
    parser.add_argument("--clusters", type=int, default=CLUSTERS)
    parser.add_argument("--nodes-per-cluster", type=int, default=2, choices=range(2, 201), metavar="2..200")
    parser.add_argument("--fold", type=int, choices=range(1, 5), default=2)
    parser.add_argument("--startup-batch", type=int, default=32,
                        help="maximum number of services started before waiting for health")
    args = parser.parse_args()
    if not 2 <= args.clusters <= CLUSTERS:
        parser.error(f"--clusters must be between 2 and {CLUSTERS}")
    if args.startup_batch < 1:
        parser.error("--startup-batch must be positive")
    def terminate(signum, _frame):
        # Unwind the active Compose command and run project teardown on a normal TERM.
        raise SystemExit(128 + signum)
    signal.signal(signal.SIGTERM, terminate)
    with tempfile.TemporaryDirectory(prefix="folded-mesh-") as temp:
        run(args.generator.resolve(), args.image, Path(temp), args.clusters, args.nodes_per_cluster,
            args.fold, args.startup_batch)
