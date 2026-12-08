# SPDX-License-Identifier: AGPL-3.0-only
"""Stage the pinned dependency bytes for both scalac and the component JAR."""
import hashlib
import io
import json
from pathlib import Path, PurePosixPath
import shutil
import sys
import zipfile


def stage(build):
    manifest = Path('bundled.cdx.json').read_bytes()
    components = json.loads(manifest)['components']
    expected = {f"{c['name']}-{c['version']}.jar": c['hashes'][0] for c in components}
    vendored = Path('lib')
    sources = sorted(vendored.glob('*.jar')) + sorted((build / 'config-libs').glob('*.jar'))
    names = [p.name for p in sources]
    if sorted(names) != sorted(expected) or len(expected) != len(components):
        raise SystemExit(f'bundled JAR inventory mismatch: expected {sorted(expected)}, found {names}')

    verified = build / 'verified'
    verified.mkdir()
    classes = build / 'classes'
    licenses = classes / 'META-INF/licenses'
    licenses.mkdir(parents=True)
    for source in (Path('THIRD_PARTY.md'), Path('licenses/Apache-2.0.txt'), Path('licenses/ANTLR-BSD-3-Clause.txt')):
        shutil.copyfile(source, licenses / source.name)
    for source in sources:
        data = source.read_bytes()
        digest = {'alg': 'SHA-256', 'content': hashlib.sha256(data).hexdigest()}
        if digest != expected[source.name]:
            raise SystemExit(f'bundled JAR checksum mismatch: {source.name}')
        (verified / source.name).write_bytes(data)
        with zipfile.ZipFile(io.BytesIO(data)) as jar:
            for member in jar.infolist():
                name = member.filename
                if member.is_dir():
                    continue
                if PurePosixPath(name).is_absolute() or '..' in PurePosixPath(name).parts:
                    raise SystemExit(f'unsafe dependency entry: {name}')
                if name.startswith(('com/', 'org/', 'javax/')) or name in ('dict.txt', 'prob_emit.txt'):
                    target = classes / name
                elif 'LICENSE' in name.upper() or 'NOTICE' in name.upper():
                    target = licenses / source.name / name.replace('/', '_')
                else:
                    continue
                target.parent.mkdir(parents=True, exist_ok=True)
                with target.open('xb') as out:
                    out.write(jar.read(member))
    (classes / 'META-INF/bundled.cdx.json').write_bytes(manifest)


if __name__ == '__main__':
    stage(Path(sys.argv[1]))
