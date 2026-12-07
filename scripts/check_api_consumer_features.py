#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""Run the renamed public API consumer with each actual Cargo feature set."""
import json
from pathlib import Path
import subprocess

ROOT = Path(__file__).resolve().parents[1]
PACKAGE = "parrot-api-consumer-tests"
CASES = {
    "": "renamed_api_dispatches_and_extracts_replies",
    "remote": "renamed_api_registers_bincode_with_module_key",
    "remote-protobuf": "renamed_api_registers_protobuf_with_explicit_field_tag",
}


def check(feature, enabled):
    args = ["cargo", "test", "--locked", "-p", PACKAGE, "--no-default-features",
            "--test", "consumer", "--message-format=json-render-diagnostics"]
    if feature:
        args.extend(["--features", feature])
    build = subprocess.run([*args, "--no-run"], cwd=ROOT, stdout=subprocess.PIPE,
                           text=True, check=True)
    artifacts = [record for line in build.stdout.splitlines()
                 if (record := json.loads(line))["reason"] == "compiler-artifact"]
    features, = [r["features"] for r in artifacts if r["target"]["name"] == "parrot_api"]
    if set(features) != set(enabled):
        raise SystemExit(f"parrot-api enabled {features}, expected {enabled}")
    binary, = [r["executable"] for r in artifacts if r["target"]["name"] == "consumer"
               and r["profile"]["test"] and r["executable"]]
    print(f"parrot-api features = {features}", flush=True)
    # libtest exits successfully when a name filter matches zero tests.
    listing = subprocess.check_output([binary, "--list"], cwd=ROOT, text=True).splitlines()
    expected = [CASES[f] for f in ("", *enabled)]
    missing = [name for name in expected if f"{name}: test" not in listing]
    if missing:
        raise SystemExit(f"consumer test binary is missing {missing}")
    subprocess.run([binary, "--include-ignored"], cwd=ROOT, check=True)


if __name__ == "__main__":
    check("", [])
    check("remote", ["remote"])
    check("remote-protobuf", ["remote", "remote-protobuf"])
