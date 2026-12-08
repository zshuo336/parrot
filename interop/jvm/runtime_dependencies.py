# SPDX-License-Identifier: AGPL-3.0-only
"""Check distributed library bytes against the BOM embedded in the gateway."""
from collections import Counter
import hashlib
import json
from pathlib import Path
import sys
import tarfile
import zipfile


BOM = 'META-INF/parrot/runtime.cdx.json'


def verify(gateway, entries):
    try:
        with zipfile.ZipFile(gateway) as jar:
            components = json.loads(jar.read(BOM))['components']
        expected = Counter((c['evidence']['occurrences'][0]['location'],
                            next(h['content'] for h in c['hashes'] if h['alg'] == 'SHA-256'))
                           for c in components)
    except (KeyError, IndexError, TypeError, RuntimeError, zipfile.BadZipFile) as error:
        raise ValueError(f'invalid runtime BOM in {gateway.name}: {error}') from error
    actual = Counter(entries)
    if not expected or actual != expected:
        missing = sorted(name for name, _ in (expected - actual).elements())
        unexpected = sorted(name for name, _ in (actual - expected).elements())
        raise ValueError(f'JVM runtime inventory mismatch: missing {missing}, unexpected {unexpected}')


def unpack(gateway, archive, directory):
    entries = []
    directory.mkdir()
    with tarfile.open(archive, 'r:gz') as libraries:
        for member in libraries:
            path = Path(member.name)
            if member.isdir() and path == Path('.'):
                continue
            if not member.isfile() or path.parts != (path.name,) or path.suffix != '.jar':
                raise ValueError(f'unexpected runtime archive entry: {member.name}')
            with libraries.extractfile(member) as source, (directory/path.name).open('xb') as target:
                digest = hashlib.sha256()
                for block in iter(lambda: source.read(1024 * 1024), b''):
                    target.write(block)
                    digest.update(block)
            entries.append((path.name, digest.hexdigest()))
    verify(gateway, entries)


if __name__ == '__main__':
    unpack(*map(Path, sys.argv[1:]))
