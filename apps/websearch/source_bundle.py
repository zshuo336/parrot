# SPDX-License-Identifier: AGPL-3.0-only
"""Build the public source download from the reviewed file list, including in Git-free builds."""
import argparse
import gzip
import hashlib
import subprocess
import tarfile
from pathlib import Path

APP = Path(__file__).resolve().parent
ROOT = APP.parents[1]
LIST = APP / "source-files.txt"
PREFIX = "parrot-websearch"

# Cargo resolves the complete workspace. Include each member's Rust sources
# and manifests, the local patches, and the demo's multi-language components.
PATHS = [
    "Cargo.toml", "Cargo.lock", "LICENSE", "Makefile", "rust-toolchain.toml", "parrot.toml.example",
    "apps/websearch", "apps/test_support", "apps/test-support", "vendor", "deploy/images", "interop/jvm",
    "interop/erlang", "interop/python", "scripts/image_license.py",
    "scripts/verify_jvm_source.py", "scripts/check_jvm_tests.py", "scripts/fixtures/websearch_corpus.py",
    ":(exclude,glob)**/._*",
    ":(glob)crates/*/Cargo.toml", ":(glob)crates/*/src/**/*.rs",
    ":(glob)apps/*/Cargo.toml", ":(glob)apps/*/src/**/*.rs",
    ":(glob)crates/*/benches/**/*.rs", ":(glob)crates/*/examples/**",
    "apps/crawler-lab/core", "apps/crawler-lab/dylib",
    "tools/federation-lab", "tools/parrot-obs",
    "crates/parrot-remote/tests/raft_callback_fork.rs", "crates/parrot-api-consumer-tests/tests",
    "crates/parrot-wasm/wit", "crates/parrot-api-derive-tests/tests/attribute_contracts.md",
    "crates/parrot-node/builtin_app.toml",
]


def indexed_inputs():
    records = subprocess.check_output(["git", "ls-files", "--stage", "-z", "--", *PATHS], cwd=ROOT)
    lines = []
    for record in records.decode().split("\0")[:-1]:
        metadata, path = record.split("\t", 1)
        mode, _, stage = metadata.split()
        if mode not in ("100644", "100755") or stage != "0":
            raise ValueError(f"not a regular, resolved release input: {path}")
        lines.append(f"{mode[-3:]} {path}\n")
    return "".join(lines)


def entries():
    for line in LIST.read_text(encoding="utf-8").splitlines():
        mode, name = line.split(" ", 1)
        path = ROOT / name
        if (mode not in ("644", "755") or Path(name).is_absolute()
                or path.resolve() != path or not path.is_file()):
            raise ValueError(f"invalid or missing Websearch release input: {name}")
        yield name, path, int(mode, 8)


def pack(directory):
    out = directory / "websearch-source.tar.gz"
    with out.open("wb") as raw, gzip.GzipFile(filename="", fileobj=raw, mode="wb", mtime=0, compresslevel=6) as gz:
        with tarfile.open(fileobj=gz, mode="w|", format=tarfile.PAX_FORMAT) as tar:
            for name, path, mode in entries():
                print(f"cargo:rerun-if-changed={path}")
                member = tarfile.TarInfo(f"{PREFIX}/{name}")
                member.mode = mode
                with path.open("rb") as reader:
                    member.size = path.stat().st_size
                    tar.addfile(member, reader)
    print(f"cargo:rustc-env=WEBSEARCH_SOURCE_SHA256={hashlib.sha256(out.read_bytes()).hexdigest()}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    action = parser.add_mutually_exclusive_group(required=True)
    action.add_argument("--pack", type=Path, metavar="OUT_DIR")
    action.add_argument("--refresh", action="store_true", help="record the Git-indexed release paths and modes")
    action.add_argument("--check", action="store_true", help="check the release list against the Git index")
    options = parser.parse_args()
    if options.pack:
        pack(options.pack)
    elif options.refresh:
        LIST.write_text(indexed_inputs(), encoding="utf-8")
    elif LIST.read_text(encoding="utf-8") != indexed_inputs():
        parser.exit(1, "Websearch source list is stale. Stage new paths, then run source_bundle.py --refresh.\n")
