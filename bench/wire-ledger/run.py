#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""Compare Wire clients on an admin-deployed JVM ledger (Linux)."""
import argparse
import errno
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
sys.path.insert(0, str(ROOT / "bench/erlang-bench"))
from beam_process import guest_process, memory

TARGET = "/jvm/user/version-ledger"
WARMUP = 256
COUNT = 2048


def workload(pair, writers=1):
    stream = hashlib.shake_256(f"ledger/{pair}".encode()).digest(WARMUP + COUNT)
    # Disjoint nonzero alphabets identify each writer in the one-byte ledger.
    return bytes(1 + i % writers + writers * (b % (255 // writers)) for i, b in enumerate(stream))


def verify_history(history, expected, windows):
    writers = len(windows)
    if len(history) != len(expected):
        raise ValueError("acknowledged ledger history has the wrong length")
    for lane, intervals in enumerate(windows):
        projected = bytes(b for b in history if b and (b - 1) % writers == lane)
        if projected != expected[lane::writers]:
            raise ValueError("acknowledged ledger history differs from submitted bytes")
        if sum((b - 1) % writers == lane for b in history[:WARMUP]) != WARMUP // writers:
            raise ValueError("measured writes preceded the warmup barrier")
    positions = [0] * writers
    latest_begin = 0
    for value in history[WARMUP:]:
        lane = (value - 1) % writers
        begin, end = windows[lane][positions[lane]]
        positions[lane] += 1
        # Any write earlier in the stored order must have begun before this reply.
        latest_begin = max(latest_begin, begin)
        if latest_begin > end:
            raise ValueError("ledger history violates observed request order")


async def inspect_ledger(port, expected, destination, windows, target=TARGET):
    async def request(cid, key, value=b""):
        frame = wire.Frame(wire.FT_ASK, cid, target, key, wire.with_reply_to_prefix("", value))
        return await exchange(port, frame, node_id="ledger-inspector")

    refused = await request(40, "bin:append", b"\x00")
    if refused.ft != wire.FT_REPLY_ERR or wire.decode_err_payload(refused.payload)[0] != 5:
        raise ValueError("invalid entry was not refused with CodecError")
    history = await request(41, "bin:history")
    if history.ft != wire.FT_REPLY or history.type_key != "bin:history":
        raise ValueError("unexpected history reply")
    destination.write_bytes(history.payload)
    verify_history(history.payload, expected, windows)
    await stop_ledger(port, target)
    return hashlib.sha256(history.payload).hexdigest()


async def stop_ledger(port, target):
    stop = admin_v2.encode_admin_cmd_v2(dict(kind="stop", req_id=42, path_prefix="/user/version-ledger"))
    reply = await exchange(port, wire.Frame(wire.FT_SYSTEM_EVENT, 42, "", "", stop), node_id="ledger-admin")
    if reply.ft != wire.FT_SYSTEM_EVENT or admin_v2.decode_admin_reply_v2(reply.payload) != dict(kind="stopped",req_id=42):
        raise ValueError("component stop receipt missing")
    probe = wire.Frame(wire.FT_ASK, 43, target, "bin:history", wire.with_reply_to_prefix("", b""))
    after = await exchange(port, probe, node_id="ledger-retirement")
    if after.ft != wire.FT_REPLY_ERR or wire.decode_err_payload(after.payload)[0] != 1:
        raise ValueError("ledger still resolved after stop")


async def verify_empty_redeployment(port, target):
    probe = wire.Frame(wire.FT_ASK, 44, target, "bin:history", wire.with_reply_to_prefix("", b""))
    reply = await exchange(port, probe, node_id="ledger-new-instance")
    if (reply.ft, reply.type_key, reply.payload) != (wire.FT_REPLY, "bin:history", b""):
        raise ValueError("recreated ledger retained old history")
    await stop_ledger(port, target)


def metrics(raw, writers):
    samples = raw["samples_ns"]
    elapsed = raw["elapsed_ns"]
    windows = raw["windows_ns"]
    if type(elapsed) is not int or elapsed <= 0 or raw["client_peak_kib"] <= 0:
        raise ValueError("invalid elapsed time or RSS measurement")
    if len(windows) != writers or any(len(lane) != COUNT // writers for lane in windows):
        raise ValueError("incomplete per-writer request intervals")
    durations = []
    events = []
    for lane in windows:
        previous = 0
        for begin, end in lane:
            if type(begin) is not int or type(end) is not int or not previous <= begin < end <= elapsed:
                raise ValueError("invalid per-writer request interval")
            durations.append(end - begin)
            events.extend(((begin, 1), (end, -1)))
            previous = end
    if samples != durations:
        raise ValueError("latency samples differ from request intervals")
    active = peak = 0
    for _, change in sorted(events):
        active += change
        peak = max(active, peak)
    if peak != writers:
        raise ValueError("requested concurrency was not observed")
    ordered = sorted(samples)
    return dict(peak_in_flight=peak, throughput_per_s=COUNT * 1e9 / elapsed, p50_us=statistics.median(samples) / 1000,
                p99_us=ordered[math.ceil(COUNT * .99) - 1] / 1000)


def wait_listening(child, logfile, marker="PARROT_JVM_PORT"):
    deadline = time.monotonic() + 20
    while time.monotonic() < deadline and child.poll() is None:
        match = re.search(rf"^{marker}=(\d+)$", logfile.read_text(errors="replace"), re.M)
        if match:
            return int(match[1])
        time.sleep(.03)
    raise RuntimeError(f"gateway startup failed; see {logfile}")


def jvm_command():
    target = ROOT / "interop/jvm/target"
    cp = os.environ.get("PARROT_JVM_CP")
    if not cp:
        classpath_file = target / "cp.txt"
        dependencies = (classpath_file.read_text().strip() if classpath_file.exists()
                        else str(target / "dependencies/*"))
        cp = os.pathsep.join([str(target / "test-classes"), str(target / "parrot-protocol-jvm-0.1.0.jar"),
                              dependencies])
    return ["java", "-XX:ActiveProcessorCount=2", "-Xms64m", "-Xmx512m",
           "-cp", cp, "parrot.protocol.jvm.ParrotGatewayMain", "0", "120"]


def trial(directory, mode, pair, cpus, writers=1, shared_connection=False, *,
          beam_artifact=None, target=TARGET, check_redeployment=False):
    client_cpus = ",".join(map(str, cpus[2:]))
    server_cpus = ",".join(map(str, cpus[:2]))
    if beam_artifact is None:
        engine = "jvm"
        marker = "PARROT_JVM_PORT"
        server = jvm_command()
    else:
        engine = "erlang"
        marker = "PARROT_ERL_PORT"
        server = ["escript", str(ROOT/"interop/erlang/parrot_gw.es"), "0", "listen=127.0.0.1"]
    cmd = ["taskset", "-c", server_cpus, *server]
    env = {**os.environ, "PYTHONPATH": str(PY_LIB), "UV_THREADPOOL_SIZE": "2"}
    directory.mkdir()
    expected = workload(pair, writers)
    source = directory / "entries.bin"
    source.write_bytes(expected)
    gateway_log = directory / "gateway.log"
    with gateway_log.open("wb") as stream:
        gateway = subprocess.Popen(cmd, stdout=stream, stderr=subprocess.STDOUT, env=env)
    try:
        port = wait_listening(gateway, gateway_log, marker)
        deploy = ROOT / "interop/typescript-lite/tests/integration/deploy_order_ledger.py"
        deployment = [sys.executable, str(deploy), str(port)]
        if beam_artifact is not None:
            deployment.append(str(beam_artifact))
        subprocess.run(deployment, env=env, check=True, timeout=20)
        if beam_artifact is not None:
            snapshot, = Path("/tmp").glob(f"parrot-beam-host-{gateway.pid}-*")
            guest = guest_process(snapshot)
        driver = {"python": [sys.executable, str(HERE/"client.py")],
                  "typescript": ["node", str(HERE/"client.mjs")],
                  "cpp": [str(directory.parent.resolve()/"ledger-cpp")]}[mode]
        command = ["taskset", "-c", client_cpus, *driver, str(port), str(source), str(WARMUP), str(writers)]
        if mode == "python":
            command.append(target)
        if shared_connection and mode == "typescript":
            command.append("shared")
        output = subprocess.run(command, env=env, check=True, capture_output=True, timeout=70)
        (directory / "client.json").write_bytes(output.stdout)
        raw = json.loads(output.stdout)
        connections = 1 if shared_connection else writers
        if raw["connections"] != connections:
            raise ValueError("client used the wrong number of Wire connections")
        values = metrics(raw, writers)
        resident = {"gateway_kib": memory(gateway.pid)}
        if beam_artifact is not None:
            resident.update(guest_pid=guest, guest_kib=memory(guest), snapshot=snapshot.name)
        digest = asyncio.run(asyncio.wait_for(
            inspect_ledger(port, expected, directory / "history.bin", raw["windows_ns"], target), 15))
        if beam_artifact is not None and (Path(f"/proc/{guest}").exists() or snapshot.exists()):
            raise RuntimeError("Stop retained the measured BEAM guest or snapshot")
        if check_redeployment:
            subprocess.run(deployment, env=env, check=True, timeout=20)
            if beam_artifact is not None:
                fresh_snapshot, = Path("/tmp").glob(f"parrot-beam-host-{gateway.pid}-*")
                fresh_guest = guest_process(fresh_snapshot)
            asyncio.run(asyncio.wait_for(verify_empty_redeployment(port, target), 15))
            if beam_artifact is not None and (Path(f"/proc/{fresh_guest}").exists() or fresh_snapshot.exists()):
                raise RuntimeError("Stop retained the replacement BEAM guest or snapshot")
        hwm = memory(gateway.pid)["VmHWM"]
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
        if probe.connect_ex(("127.0.0.1", port)) != errno.ECONNREFUSED:
            raise RuntimeError("gateway still accepting connections")
    record = dict(pair=pair, engine=engine, target=target, fresh_instance_verified=check_redeployment,
                  measured_residency=resident, client=mode, writers=writers, connections=connections,
                  client_cpus=client_cpus, server_cpus=server_cpus,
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
    parser.add_argument("--clients", nargs=2, choices=("python", "typescript", "cpp"),
                        default=("python", "typescript"), help="two clients to run in alternating order")
    parser.add_argument("--writers", type=int, choices=(1, 2, 4, 8), default=1,
                        help="concurrent writers sharing one client process and one JVM ledger")
    parser.add_argument("--shared-connection", action="store_true",
                        help="multiplex C++ and TypeScript writers over one persistent TCP connection")
    args = parser.parse_args()
    cpus = sorted(os.sched_getaffinity(0))
    if len(cpus) < 4 or args.pairs < 1:
        parser.error("requires four available logical CPUs and at least one pair")
    if len(set(args.clients)) != 2:
        parser.error("select two different clients")
    if args.shared_connection and "python" in args.clients:
        parser.error("--shared-connection requires the C++ and TypeScript drivers")
    if "cpp" in args.clients and args.writers != 1 and not args.shared_connection:
        parser.error("select --shared-connection to issue concurrent C++ calls")
    args.out.mkdir()
    if "cpp" in args.clients:
        cpp = ROOT / "interop/cpp-lite"
        subprocess.run([os.environ.get("CXX", "c++"), "-std=c++17", "-pthread", "-O2",
                        "-I", str(cpp), "-I", str(cpp/"test_vendor"), str(cpp/"parrot_lite.cpp"),
                        str(HERE/"client.cpp"), "-o", str(args.out/"ledger-cpp")], check=True)
    for pair in range(args.pairs):
        modes = args.clients if pair % 2 == 0 else args.clients[::-1]
        for mode in modes:
            row = trial(args.out/f"{pair}-{mode}", mode, pair, cpus[:4], args.writers, args.shared_connection)
            print(f"{pair} {mode} {row['throughput_per_s']:.1f} ASK/s, p99 {row['p99_us']:.1f} us", flush=True)


if __name__ == "__main__":
    main()
