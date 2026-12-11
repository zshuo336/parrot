# SPDX-License-Identifier: AGPL-3.0-only
"""Compare a Rust actor's Wire/Protobuf batch with direct Ray on the same cluster."""
import argparse
from contextlib import contextmanager
import json
import os
from pathlib import Path
import re
import statistics
import subprocess
import sys
import tempfile
import time

import ray
from google.protobuf.wrappers_pb2 import UInt64Value

from parrot_protocol.ray_gw import ParrotDispatcher, _kill_and_confirm, serve
from parrot_protocol.ray_startup import graceful_sigterm
from ray_test_cluster import owned_ray_cluster


KEY = "pb:google.protobuf.UInt64Value"
COUNT = 1000


def double(key, payload):
    if key != KEY:
        raise ValueError(f"unexpected message type {key}")
    value = UInt64Value.FromString(payload).value
    return KEY, UInt64Value(value=2 * value).SerializeToString()


@ray.remote(num_cpus=0)
class Direct:
    def ask(self, key, payload):
        return double(key, payload)


def gateway(address):
    dispatcher = ParrotDispatcher()
    dispatcher.handler(KEY)(double)
    with graceful_sigterm():
        try:
            serve(0, dispatcher, ray_kwargs={"address": address, "log_to_driver": False})
        except KeyboardInterrupt:
            pass
        finally:
            ray.shutdown()


@contextmanager
def running_gateway(address, log):
    with log.open("w") as out:
        process = subprocess.Popen(
            [sys.executable, __file__, "--gateway", address], stdout=out, stderr=out
        )
        try:
            deadline = time.monotonic() + 60
            while process.poll() is None and time.monotonic() < deadline:
                match = re.search(r"^RAY_GW_PORT=(\d+)$", log.read_text(), re.M)
                if match:
                    yield int(match[1])
                    break
                time.sleep(0.05)
            else:
                raise RuntimeError(f"gateway did not start\n{log.read_text()}")
        finally:
            if process.poll() is None:
                process.terminate()
            try:
                rc = process.wait(timeout=30)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()
                raise
            if rc:
                raise RuntimeError(f"gateway exit {rc}\n{log.read_text()}")


def pure_batch(actor, first, count):
    start = time.perf_counter_ns()
    replies = ray.get([
        actor.ask.remote(KEY, UInt64Value(value=i).SerializeToString())
        for i in range(first, first + count)
    ], timeout=30)
    values = [(key, UInt64Value.FromString(data).value) for key, data in replies]
    if values != [(KEY, 2 * i) for i in range(first, first + count)]:
        raise ValueError("direct batch returned incorrect replies")
    return time.perf_counter_ns() - start


def wire_batch(driver, port, first):
    # The example times the local coordinator ASK after connection and warmup.
    run = subprocess.run([driver, str(port), str(first)], text=True,
                         stdout=subprocess.PIPE, timeout=60, check=True)
    result = json.loads(run.stdout)
    if result['replies'] != COUNT or result['elapsed_ns'] <= 0:
        raise ValueError(f"invalid coordinator receipt {result}")
    return result['elapsed_ns']


def measure(driver, directory, check_business):
    with owned_ray_cluster(ray, label="proto-batch"):
        address = ray.get_runtime_context().gcs_address
        with running_gateway(address, directory / "gateway.log") as port:
            actor = Direct.remote()
            try:
                ratios = []
                for pair in range(1 if check_business else 6):
                    first = 10000 * (pair + 1)
                    def direct():
                        pure_batch(actor, first, 32)
                        return pure_batch(actor, first, COUNT)
                    if pair % 2:
                        wire = wire_batch(driver, port, first)
                        pure = direct()
                    else:
                        pure = direct()
                        wire = wire_batch(driver, port, first)
                    ratios.append(wire / pure - 1)
                    print(json.dumps(dict(pair=pair + 1, replies=COUNT,
                                          wire_ns=wire, pure_ns=pure)), flush=True)
                if check_business:
                    return
                median = statistics.median(ratios)
                print(f"median_wire_overhead={median:.4%} limit=15%", flush=True)
                if median >= 0.15:
                    raise RuntimeError("Parrot-to-Ray protobuf batch exceeded the 15% limit")
            finally:
                _kill_and_confirm(ray, actor, actor.__ray_ready__, time.monotonic() + 10)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check-business", action="store_true",
                        help="check 1,000 correlated replies on each path once, without a timing verdict")
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--driver", type=Path)
    mode.add_argument("--gateway")
    args = parser.parse_args()
    if args.gateway:
        gateway(args.gateway)
    else:
        directory = Path(tempfile.mkdtemp(prefix="parrot-ray-proto-"))
        print(f"gateway_log={directory / 'gateway.log'}", flush=True)
        for name, default in (("PARROT_RAY_GW_MAX_PENDING_ASKS", "256"),
                              ("PARROT_RAY_GW_MAX_REPLY_FRAMES", "256"),
                              ("PARROT_RAY_GW_ASK_BATCH_SIZE", "1")):
            print(f"{name}={os.environ.get(name, default)}", flush=True)
        try:
            measure(args.driver.resolve(strict=True), directory, args.check_business)
        except BaseException:
            print(f"gateway diagnostics retained in {directory}", file=sys.stderr)
            raise
        else:
            (directory / "gateway.log").unlink()
            directory.rmdir()
