#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""Compare deployed Erlang and JVM singleton ledgers with the same Python client."""
import argparse
import os
from pathlib import Path
import subprocess

from run import HERE, trial


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("out", type=Path)
    parser.add_argument("--pairs", type=int, default=6)
    parser.add_argument("--writers", type=int, choices=(1, 2, 4, 8), default=1)
    args = parser.parse_args()
    cpus = sorted(os.sched_getaffinity(0))[:4]
    if len(cpus) != 4 or args.pairs < 1:
        parser.error("requires four available CPUs and at least one pair")
    args.out.mkdir()
    beam = args.out / "beam"
    beam.mkdir()
    subprocess.run(["erlc", "-Werror", "-o", str(beam), str(HERE/"version_ledger.erl")], check=True)
    engines = ("erlang", "jvm")
    for pair in range(args.pairs):
        for engine in engines if pair % 2 == 0 else reversed(engines):
            row = trial(args.out/f"{pair}-{engine}", "python", pair, cpus, args.writers,
                        beam_artifact=beam if engine == "erlang" else None,
                        target="/user/version-ledger", check_redeployment=True)
            print(f"{pair} {engine} {row['throughput_per_s']:.1f} ASK/s, p99 {row['p99_us']:.1f} us", flush=True)


if __name__ == "__main__":
    main()
