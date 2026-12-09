# SPDX-License-Identifier: AGPL-3.0-only
"""Test the generated 50-cluster, two-node-per-container deployment on Linux."""
import argparse
import asyncio
from contextlib import AsyncExitStack
import json
import os
from pathlib import Path
import shutil
import ssl
import subprocess
import tempfile
import time

from full_cluster import create_ca, profile
from hub_mesh import CLUSTERS, KvConnection, verify_writes
from sessions import verify as verify_sessions


async def check_data(root, containers, hubs, workers, project):
    tls = ssl.create_default_context(cafile=root / "ca.pem")
    tls.load_cert_chain(root / "fold-probe/cert.pem", root / "fold-probe/key.pem")
    addresses = {c["Config"]["Labels"]["com.docker.compose.service"]:
                 c["NetworkSettings"]["Networks"][project + "_default"]["IPAddress"] for c in containers}
    async with AsyncExitStack() as stack:
        async def link(node, hub, port):
            return await KvConnection.connect(node, port, tls, stack, host=addresses[hub])
        entries = dict(zip(hubs, await asyncio.gather(*(link(h, h, 9801) for h in hubs))))
        direct = dict(zip(workers, await asyncio.gather(*(link(w, h, 9802) for h, w in zip(hubs, workers)))))
        await verify_writes(hubs, workers, entries, direct)


def run(generator, image, root, clusters):
    # Bind 7000..7049 on host loopback as specified by the generator.
    compose_file = root / "compose.json"
    project = "parrot-" + root.name.replace("_", "-").lower()
    compose = ["docker", "compose", "--parallel", "8", "-p", project, "-f", str(compose_file)]
    env = dict(os.environ, PARROT_NODE_IMAGE=image)
    subprocess.run([generator, "composegen", "--clusters", str(clusters), "--nodes-per-cluster", "2",
                    "--fold", "2", "--realm", "fold", "--node-configs", "./profiles",
                    "--out", compose_file], check=True)
    hubs = [f"fold-c{i}-n0" for i in range(clusters)]
    workers = [f"fold-c{i}-n1" for i in range(clusters)]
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
        subprocess.run(up, env=env, check=True, timeout=240)
        if started_service() != first:
            raise RuntimeError("initial service restarted during DNS discovery")
        deadline = time.monotonic() + 60
        while True:
            try:
                verify_sessions(project, str(compose_file), "fold", clusters, 2)
                break
            except RuntimeError:
                if time.monotonic() >= deadline:
                    raise
                time.sleep(0.25)
        ids = subprocess.check_output([*compose, "ps", "-q"], text=True, env=env).split()
        if len(ids) != clusters:
            raise RuntimeError(f"expected {clusters} containers, got {len(ids)}")
        containers = json.loads(subprocess.check_output(["docker", "inspect", *ids]))
        asyncio.run(asyncio.wait_for(check_data(root, containers, hubs, workers, project), 120))
    except Exception:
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
    args = parser.parse_args()
    if not 2 <= args.clusters <= CLUSTERS:
        parser.error(f"--clusters must be between 2 and {CLUSTERS}")
    with tempfile.TemporaryDirectory(prefix="folded-mesh-") as temp:
        run(args.generator.resolve(), args.image, Path(temp), args.clusters)
