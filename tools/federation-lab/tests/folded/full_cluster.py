# SPDX-License-Identifier: AGPL-3.0-only
"""Linux process-level regression for a fully populated 200-node cluster.

Run with the directory containing the matching parrot-node and parrot-probe.
Creates 201 processes on ephemeral loopback ports and one temporary test CA.
"""
from collections import Counter
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import time

from sessions import connected_node_pairs, endpoint


# Allow time for setup and fresh mutual TLS handshakes throughout a 72-hour soak.
TEST_CERTIFICATE_DAYS = "7"


def openssl(directory, *args):
    subprocess.run(["openssl", *args], cwd=directory, stdout=subprocess.DEVNULL,
                   stderr=subprocess.PIPE, check=True)


def profile(root, node, serial, hub):
    directory = root / node
    directory.mkdir()
    subject = "/CN=" + node + ("/OU=parrot-role:hub" if hub else "")
    openssl(directory, "req", "-new", "-nodes", "-newkey", "ec", "-pkeyopt",
            "ec_paramgen_curve:P-256", "-subj", subject, "-keyout", "key.pem",
            "-out", "request.pem")
    (directory / "extensions").write_text(
        f"subjectAltName=DNS:{node}\nextendedKeyUsage=serverAuth,clientAuth\n"
        "basicConstraints=critical,CA:FALSE\nkeyUsage=critical,digitalSignature\n"
        "subjectKeyIdentifier=hash\nauthorityKeyIdentifier=keyid:always\n"
    )
    openssl(directory, "x509", "-req", "-in", "request.pem", "-CA", "../ca.pem",
            "-CAkey", "../ca.key", "-set_serial", str(serial), "-extfile", "extensions",
            "-days", TEST_CERTIFICATE_DAYS, "-out", "cert.pem")
    (directory / "node.toml").write_text(
        f'[remote.node]\nnode_id="{node}"\n[remote.security]\nmode="mtls"\n'
        'admin_nodes=["fold-probe"]\ncert_path="cert.pem"\nkey_path="key.pem"\nca_path="../ca.pem"\n'
    )


def connected_pairs(processes):
    owners = {}
    for node, proc in processes.items():
        for fd in Path(f"/proc/{proc.pid}/fd").iterdir():
            try:
                link = os.readlink(fd)
            except FileNotFoundError:
                continue
            if link.startswith("socket:["):
                owners[link[8:-1]] = node
    endpoints = {}
    for table in ("tcp", "tcp6"):
        path = Path("/proc/net") / table
        if table == "tcp6" and not path.exists():
            continue
        for row in path.read_text().splitlines()[1:]:
            fields = row.split()
            if fields[3] == "01" and fields[9] in owners:
                endpoints[endpoint(fields[1], "host"), endpoint(fields[2], "host")] = owners[fields[9]]
    return connected_node_pairs(endpoints)


def create_ca(root):
    openssl(root, "req", "-x509", "-nodes", "-newkey", "ec", "-pkeyopt",
            "ec_paramgen_curve:P-256", "-days", TEST_CERTIFICATE_DAYS, "-subj", "/CN=process-test-ca",
            "-addext", "basicConstraints=critical,CA:TRUE", "-addext", "keyUsage=critical,keyCertSign,cRLSign",
            "-addext", "subjectKeyIdentifier=hash", "-keyout", "ca.key", "-out", "ca.pem")


def launch_node(binaries, root, processes, node, role, seeds, prefixes, *, bind="127.0.0.1:0",
                worker_threads=None):
    config = root / node
    args = [binaries / "parrot-node"]
    for prefix in prefixes:
        args.extend(["--publish-prefix", prefix])
    env = {k: v for k, v in os.environ.items() if not k.startswith("PARROT_")}
    env.update(PARROT_CONFIG=str(config / "node.toml"), PARROT_NODE_ID=node,
               PARROT_BIND=bind, PARROT_READY_FILE=str(config / "ready"),
               PARROT_SEEDS=",".join(seeds), PARROT_TOPOLOGY_ROLE=role)
    if worker_threads is not None:
        env["PARROT_NODE_WORKER_THREADS"] = str(worker_threads)
    with (config / "node.log").open("wb") as log:
        processes[node] = subprocess.Popen(args, cwd=config, stdout=log,
                                          stderr=subprocess.STDOUT, env=env)


def ready(root, node, proc):
    config = root / node
    deadline = time.monotonic() + 20
    while not (config / "ready").is_file():
        if proc.poll() is not None or time.monotonic() >= deadline:
            raise RuntimeError(f"{node} startup: " + (config / "node.log").read_text()[-2000:])
        time.sleep(0.01)
    return (config / "ready").read_text().strip()


def run(binaries, root, processes):
    inlet, hub = "fold-c0-n0", "fold-c1-n0"
    workers = [f"fold-c1-n{i}" for i in range(1, 200)]
    create_ca(root)
    for serial, node in enumerate([inlet, hub, *workers, "fold-probe"], 1):
        profile(root, node, serial, node in (hub, inlet))
    addresses = {}
    for node in [inlet, hub, *workers]:
        seeds = [] if node == inlet else [addresses[inlet if node == hub else hub]]
        prefixes = [f"parrot://{w}/" for w in workers] if node == hub else []
        launch_node(binaries, root, processes, node, "hub" if node in (hub, inlet) else "normal",
                    seeds, prefixes)
        addresses[node] = f"{node}=" + ready(root, node, processes[node])
    required = {tuple(sorted((hub, node))) for node in [inlet, *workers]}
    deadline = time.monotonic() + 10
    expected = Counter(required)
    while True:
        pairs = connected_pairs(processes)
        if time.monotonic() >= deadline:
            raise TimeoutError(f"session inventory deadline expired: missing={expected - pairs}, extra={pairs - expected}")
        if pairs == expected:
            break
        time.sleep(0.05)
    print(f"standard_node_processes={len(processes)} established_tcp_pairs={len(pairs)}", flush=True)
    pss_kib = threads = 0
    for proc in processes.values():
        proc_dir = Path(f"/proc/{proc.pid}")
        threads += len(list((proc_dir / "task").iterdir()))
        pss_kib += int(re.search(r"^Pss:\s+(\d+) kB$", (proc_dir / "smaps_rollup").read_text(),
                                 re.MULTILINE).group(1))
    print(f"node_threads={threads} node_pss_kib={pss_kib}", flush=True)
    base_env = {k: v for k, v in os.environ.items() if not k.startswith("PARROT_")}
    probe = root / "fold-probe"
    result = subprocess.run([binaries / "parrot-probe", "--smoke", f"--via={inlet}",
                             "--config=node.toml", addresses[inlet], *(addresses[n] for n in workers)],
                            cwd=probe, env=base_env, capture_output=True, text=True, timeout=240)
    print(result.stdout, flush=True)
    print(result.stderr, file=sys.stderr, flush=True)
    result.check_returncode()
    deliveries = re.findall(r"PASS P2 cross-route (\S+) -> (\S+)", result.stdout)
    if deliveries != [(inlet, node) for node in workers]:
        raise RuntimeError("incomplete destination verification")
    print(f"verified_worker_destinations={len(deliveries)}", flush=True)


def run_isolated(scenario, binaries):
    processes = {}
    with tempfile.TemporaryDirectory(prefix="parrot-full-cluster-") as temporary:
        try:
            scenario(binaries, Path(temporary), processes)
        finally:
            for proc in processes.values():
                proc.terminate()
            deadline = time.monotonic() + 20
            statuses = []
            for proc in processes.values():
                try:
                    statuses.append(proc.wait(timeout=max(0, deadline - time.monotonic())))
                except subprocess.TimeoutExpired:
                    proc.kill()
                    statuses.append(proc.wait())
            if any(statuses) and sys.exc_info()[0] is None:
                raise RuntimeError(f"node shutdown: {statuses}")


if __name__ == "__main__":
    run_isolated(run, Path(sys.argv[1]).resolve())
