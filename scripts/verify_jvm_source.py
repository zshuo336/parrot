#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""Rebuild the distributed JVM gateway from the source inside its own JAR."""
import argparse
import hashlib
import io
from pathlib import Path
import subprocess
import sys
import tempfile
import zipfile

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / 'interop/jvm'))
from runtime_dependencies import gateway_sources, verify_source


def rebuild(gateway):
    with tempfile.TemporaryDirectory(prefix='parrot-jvm-source-') as tmp:
        root = Path(tmp)
        with zipfile.ZipFile(gateway) as jar:
            verify_source(jar)
            with zipfile.ZipFile(io.BytesIO(gateway_sources(jar))) as sources:
                for member in sources.infolist():
                    if member.is_dir() or member.filename.startswith('META-INF/'):
                        continue
                    path = root / member.filename
                    if not path.resolve().is_relative_to(root.resolve()):
                        raise ValueError('source path leaves extraction directory')
                    path.parent.mkdir(parents=True, exist_ok=True)
                    with path.open('xb') as target:
                        target.write(sources.read(member))
        project = root / 'interop/jvm'
        subprocess.run(['mvn', '-q', '-s', 'settings-central.xml', 'package'],
                       cwd=project, check=True)
        rebuilt = project / 'target/parrot-protocol-jvm-0.1.0.jar'
        digest = hashlib.sha256(rebuilt.read_bytes()).hexdigest()
        if digest != hashlib.sha256(gateway.read_bytes()).hexdigest():
            raise ValueError('rebuilt gateway differs from the distributed JAR')
        print(f'Rebuilt JVM gateway SHA-256 {digest}')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('gateway', type=Path)
    rebuild(parser.parse_args().gateway)
