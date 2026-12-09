#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""List workspace libtest cases from a completed cargo test --no-run JSON stream."""
import argparse
import json
import re
import subprocess
from pathlib import Path


def list_cases(binary, ignored=False):
    command = [binary, "--list"]
    if ignored:
        command.append("--ignored")
    lines = subprocess.check_output(command, text=True, timeout=60).splitlines()
    counts = re.fullmatch(r"(\d+) tests?, (\d+) benchmarks?", lines[-1]) if lines else None
    if not counts:
        raise ValueError(f"{binary}: missing libtest summary")
    cases = {}
    for line in filter(None, lines[:-1]):
        name, _, kind = line.rpartition(": ")
        if not name or kind not in ("test", "benchmark") or name in cases:
            raise ValueError(f"{binary}: unexpected libtest entry {line!r}")
        cases[name] = kind
    if tuple(list(cases.values()).count(k) for k in ("test", "benchmark")) != tuple(map(int, counts.groups())):
        raise ValueError(f"{binary}: inconsistent libtest summary")
    return cases


def ignore_reasons(binary, names):
    if not names:
        return {}
    # Without --ignored, libtest prints the reasons without running the cases.
    output = subprocess.check_output(
        [binary, "--exact", "--test-threads=1", *sorted(names)],
        text=True, timeout=60,
    )
    reasons = {}
    for name, reason in re.findall(r"^test (.+?) \.\.\. ignored(?:, (.*))?$", output, re.MULTILINE):
        if name in reasons:
            raise ValueError(f"{binary}: duplicate ignored result for {name}")
        reasons[name] = reason or None
    summary = rf"^test result: ok\. 0 passed; 0 failed; {len(names)} ignored;"
    if reasons.keys() != names.keys() or not re.search(summary, output, re.MULTILINE):
        raise ValueError(f"{binary}: unexpected results when collecting ignore reasons")
    return reasons


def inventory(messages):
    records = [json.loads(line) for line in messages]
    if not records or records[-1] != {"reason": "build-finished", "success": True}:
        raise ValueError("a successfully finished Cargo build is required")
    if any(row["reason"] == "build-finished" for row in records[:-1]):
        raise ValueError("expected the output of a single Cargo build")
    targets = []
    seen_targets = set()
    for row in records:
        if row["reason"] != "compiler-artifact" or not row["profile"]["test"] or not row["executable"]:
            continue
        # A custom benchmark harness may run a benchmark when given --list.
        if "bench" in row["target"]["kind"]:
            raise ValueError("use cargo test --no-run without --benches or --all-targets")
        binary = row["executable"]
        identity = (row["package_id"], tuple(row["target"]["kind"]),
                    row["target"]["name"], tuple(sorted(row["features"])))
        if identity in seen_targets:
            raise ValueError(f"duplicate compiled test target {identity!r}")
        seen_targets.add(identity)
        cases = list_cases(binary)
        ignored = list_cases(binary, ignored=True)
        if not ignored.items() <= cases.items():
            raise ValueError(f"{binary}: ignored names missing from full list")
        targets.append({
            "package_id": row["package_id"], "target": row["target"]["name"],
            "kind": row["target"]["kind"], "features": row["features"],
            "tests": sorted(name for name, kind in cases.items() if kind == "test"),
            "benchmarks": sorted(name for name, kind in cases.items() if kind == "benchmark"),
            "ignored": sorted(ignored),
            "ignore_reasons": ignore_reasons(binary, ignored),
        })
    if not targets:
        raise ValueError("no compiled test targets")
    return sorted(targets, key=lambda t: (t["package_id"], t["kind"], t["target"], t["features"]))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("messages", type=Path)
    args = parser.parse_args()
    with args.messages.open() as stream:
        print(json.dumps(inventory(stream), ensure_ascii=False, indent=2))
