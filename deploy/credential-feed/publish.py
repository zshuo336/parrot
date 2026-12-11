#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""Atomically publish one already issued node bundle on a Unix HTTPS origin."""
import argparse
import fcntl
import json
import os
from pathlib import Path
import tempfile


def pem(path):
    with path.open("rb") as source:
        data = source.read(1024 * 1024 + 1)
    if not 0 < len(data) <= 1024 * 1024:
        raise ValueError("invalid PEM size")
    return data.decode("ascii")


def publish(target, bundle):
    # A stable sibling lock serializes publishers even across target renames.
    with target.with_suffix(".lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        try:
            with target.open() as current:
                previous = json.load(current)
        except FileNotFoundError:
            previous = None
        if previous == bundle:
            return
        if previous is not None and bundle["revision"] <= previous["revision"]:
            raise ValueError("revision must increase when content changes")
        with tempfile.NamedTemporaryFile(dir=target.parent, delete=False, mode="w") as out:
            temporary = Path(out.name)
            try:
                json.dump(bundle, out)
                out.flush()
                # Publisher and HTTPS worker share a dedicated read group via
                # the setgid directory. Other users cannot read node keys.
                os.fchmod(out.fileno(), 0o640)
                os.fsync(out.fileno())
                os.replace(temporary, target)
                directory = os.open(target.parent, os.O_RDONLY)
                try:
                    os.fsync(directory)
                finally:
                    os.close(directory)
            finally:
                temporary.unlink(missing_ok=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("target", type=Path, help="node JSON path from the HTTPS server map")
    parser.add_argument("revision", type=int)
    for argument in ("cert", "key", "ca"):
        parser.add_argument(argument, type=Path)
    args = parser.parse_args()
    if args.target.suffix != ".json" or not 0 <= args.revision < 2**64:
        parser.error("expected .json target and unsigned 64-bit revision")
    publish(args.target, dict(revision=args.revision, cert_pem=pem(args.cert),
                              key_pem=pem(args.key), ca_pem=pem(args.ca)))
