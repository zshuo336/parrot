#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""Compare persistent Python and TypeScript sessions on a fresh JVM ledger (Linux)."""
import argparse
import asyncio
import hashlib
import json
import math
import os
import re
import socket
import statistics
import subprocess
import sys
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
PY_LIB = ROOT / "interop/python"
sys.path.insert(0, str(PY_LIB))
from parrot_protocol import admin_v2, wire
from parrot_protocol.loopback_client import exchange

TARGET = "/jvm/user/version-ledger"
WARMUP = 256
COUNT = 2048


def workload(pair):
    # SHAKE gives a reproducible stream. Zero is reserved for the refusal check.
    return bytes(1 + b % 255 for b in hashlib.shake_256(f"ledger/{pair}".encode()).digest(WARMUP + COUNT))


async def inspect_ledger(port, expected, destination):
    async def request(cid, key, value=b""):
        frame = wire.Frame(wire.FT_ASK, cid, TARGET, key, wire.with_reply_to_prefix("", value))
        return await exchange(port, frame, node_id="ledger-inspector")

    refused = await request(40, "bin:append", b"\x00")
    if refused.ft != wire.FT_REPLY_ERR or wire.decode_err_payload(refused.payload)[0] != 5:
        raise ValueError("invalid entry was not refused with CodecError")
    history = await request(41, "bin:history")
    if history.ft != wire.FT_REPLY or history.type_key != "bin:history":
        raise ValueError("unexpected history reply")
    destination.write_bytes(history.payload)
    if history.payload != expected:
        raise ValueError("acknowledged ledger history differs from submitted bytes")
    stop = admin_v2.encode_admin_cmd_v2(dict(kind="stop", req_id=42, path_prefix="/user/version-ledger"))
    reply = await exchange(port, wire.Frame(wire.FT_SYSTEM_EVENT, 42, "", "", stop), node_id="ledger-admin")
    if reply.ft != wire.FT_SYSTEM_EVENT or admin_v2.decode_admin_reply_v2(reply.payload) != dict(kind="stopped",req_id=42):
        raise ValueError("component stop receipt missing")
    after = await request(43, "bin:history")
    if after.ft != wire.FT_REPLY_ERR or wire.decode_err_payload(after.payload)[0] != 1:
        raise ValueError("ledger still resolved after stop")
    return hashlib.sha256(history.payload).hexdigest()


def metrics(raw):
    samples = raw["samples_ns"]
    elapsed = raw["elapsed_ns"]
    if len(samples) != COUNT or any(type(n) is not int or n <= 0 for n in samples):
        raise ValueError("incomplete or invalid latency samples")
    if type(elapsed) is not int or elapsed < sum(samples) or raw["client_peak_kib"] <= 0:
        raise ValueError("invalid elapsed time or RSS measurement")
    ordered = sorted(samples)
    return dict(throughput_per_s=COUNT * 1e9 / elapsed, p50_us=statistics.median(samples) / 1000,
                p99_us=ordered[math.ceil(COUNT * .99) - 1] / 1000)


def wait_listening(child, logfile):
    deadline = time.monotonic() + 20
    while time.monotonic() < deadline and child.poll() is None:
        match = re.search(r"^PARROT_JVM_PORT=(\d+)$", logfile.read_text(errors="replace"), re.M)
        if match:
            return int(match[1])
        time.sleep(.03)
    raise RuntimeError(f"gateway startup failed; see {logfile}")


def trial(directory, mode, pair, cpus):
    client_cpus = ",".join(map(str, cpus[2:]))
    server_cpus = ",".join(map(str, cpus[:2]))
    target = ROOT / "interop/jvm/target"
    cp = os.environ.get("PARROT_JVM_CP")
    if not cp:
        classpath_file = target / "cp.txt"
        dependencies = (classpath_file.read_text().strip() if classpath_file.exists()
                        else str(target / "dependencies/*"))
        cp = os.pathsep.join([str(target / "test-classes"), str(target / "parrot-protocol-jvm-0.1.0.jar"),
                              dependencies])
    cmd = ["taskset", "-c", server_cpus, "java", "-XX:ActiveProcessorCount=2", "-Xms64m", "-Xmx512m",
           "-cp", cp, "parrot.protocol.jvm.ParrotGatewayMain", "0", "120"]
    env = {**os.environ, "PYTHONPATH": str(PY_LIB), "UV_THREADPOOL_SIZE": "2"}
    directory.mkdir()
    expected = workload(pair)
    source = directory / "entries.bin"
    source.write_bytes(expected)
    gateway_log = directory / "gateway.log"
    with gateway_log.open("wb") as stream:
        gateway = subprocess.Popen(cmd, stdout=stream, stderr=subprocess.STDOUT, env=env)
    try:
        port = wait_listening(gateway, gateway_log)
        deploy = ROOT / "interop/typescript-lite/tests/integration/deploy_order_ledger.py"
        subprocess.run([sys.executable, str(deploy), str(port)], env=env, check=True, timeout=20)
        driver = [sys.executable, str(HERE/"client.py")] if mode == "python" else ["node", str(HERE/"client.mjs")]
        command = ["taskset", "-c", client_cpus, *driver, str(port), str(source), str(WARMUP)]
        output = subprocess.run(command, env=env, check=True, capture_output=True, timeout=70)
        (directory / "client.json").write_bytes(output.stdout)
        raw = json.loads(output.stdout)
        values = metrics(raw)
        digest = asyncio.run(asyncio.wait_for(inspect_ledger(port, expected, directory / "history.bin"), 15))
        status = Path(f"/proc/{gateway.pid}/status").read_text()
        hwm = int(re.search(r"^VmHWM:\s+(\d+) kB$", status, re.M)[1])
        if gateway.poll() is not None or hwm <= 0:
            raise RuntimeError("gateway did not survive business verification")
    except subprocess.CalledProcessError as exc:
        if exc.stderr:
            sys.stderr.buffer.write(exc.stderr)
        raise
    finally:
        if gateway.poll() is None:
            gateway.terminate()
        try:
            gateway.wait(timeout=15)
        except subprocess.TimeoutExpired:
            gateway.kill()
            gateway.wait()
            raise
    if gateway.returncode not in (0, 143, -15):
        raise RuntimeError(f"gateway exit {gateway.returncode}")
    with socket.socket() as probe:
        probe.settimeout(1)
        if probe.connect_ex(("127.0.0.1", port)) == 0:
            raise RuntimeError("gateway still accepting connections")
    record = dict(pair=pair, client=mode, client_cpus=client_cpus, server_cpus=server_cpus,
                  warmup=WARMUP, measured=COUNT, history_bytes=WARMUP + COUNT,
                  history_sha256=digest, invalid_write_rejected=True, stopped_lookup_rejected=True,
                  gateway_exit=gateway.returncode, port_closed=True, gateway_peak_kib=hwm,
                  client_peak_kib=raw["client_peak_kib"], elapsed_ns=raw["elapsed_ns"], **values)
    (directory/"result.json").write_text(json.dumps(record) + "\n")
    return record


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("out", type=Path)
    parser.add_argument("--pairs", type=int, default=6)
    args = parser.parse_args()
    cpus = sorted(os.sched_getaffinity(0))
    if len(cpus) < 4 or args.pairs < 1:
        parser.error("requires four available logical CPUs and at least one pair")
    args.out.mkdir()
    for pair in range(args.pairs):
        modes = ("python", "typescript") if pair % 2 == 0 else ("typescript", "python")
        for mode in modes:
            row = trial(args.out/f"{pair}-{mode}", mode, pair, cpus[:4])
            print(f"{pair} {mode} {row['throughput_per_s']:.1f} ASK/s, p99 {row['p99_us']:.1f} us", flush=True)


if __name__ == "__main__":
    main()
