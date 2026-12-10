#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""Give target Rust crates host-independent identities in the crawler component."""
import hashlib
import json
import os
from pathlib import Path
import sys


def target_arguments(args, environment):
    if '--target' not in args or args[args.index('--target') + 1] != 'wasm32-unknown-unknown':
        return args
    metadata = next((i for i, arg in enumerate(args) if i and args[i - 1] == '-C'
                     and arg.startswith('metadata=')), None)
    if metadata is None or 'CARGO_MANIFEST_DIR' not in environment:
        return args  # Cargo also queries the compiler for target information.
    directory = str(Path(environment['CARGO_MANIFEST_DIR']).resolve())
    package = json.loads(environment['PARROT_GUEST_PACKAGES'])[directory]
    # Distinguish versions, sources, targets and feature sets within the locked
    # graph. Cargo's filenames and --extern paths continue to select its outputs.
    cfg = sorted(args[i + 1] for i, arg in enumerate(args) if arg == '--cfg')
    types = sorted(args[i + 1] for i, arg in enumerate(args) if arg == '--crate-type')
    identity = [environment['PARROT_GUEST_LOCK'], package, args[args.index('--crate-name') + 1], types, cfg]
    result = list(args)
    result[metadata] = 'metadata=' + hashlib.sha256(json.dumps(identity).encode()).hexdigest()
    for original, virtual in json.loads(environment['PARROT_GUEST_PATHS']):
        result.append('--remap-path-prefix=' + original + '=' + virtual)
    return result


if __name__ == '__main__':
    args = sys.argv[1:]
    if 'PARROT_GUEST_PROBE' in os.environ:
        # In metadata mode Cargo invokes this program as its outer wrapper.
        compiler, *args = args
        Path(os.environ['PARROT_GUEST_PROBE']).write_text(compiler)
    else:
        compiler = os.environ['PARROT_GUEST_RUSTC']
        args = target_arguments(args, os.environ)
    # macOS removes DYLD_* at the system Python interpreter boundary. rust-lld
    # and host procedural macros need the same toolchain libraries as rustc.
    if sys.platform == 'darwin' and 'PARROT_GUEST_DYLIB_PATH' in os.environ:
        os.environ['DYLD_FALLBACK_LIBRARY_PATH'] = os.environ['PARROT_GUEST_DYLIB_PATH']
    os.execvp(compiler, [compiler, *args])
