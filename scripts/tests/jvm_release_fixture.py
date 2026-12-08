# SPDX-License-Identifier: AGPL-3.0-only
"""Make a small gateway with a known dependency and notice inventory for packaging tests."""
import hashlib
import io
import json
import zipfile


def write_gateway(path, libraries, *, published_notice=b'Fixture notice', include_nested=True,
                  include_source=True):
    components = []
    for i, library in enumerate(dict.fromkeys(libraries)):
        if library.is_file():
            components.append({'purl': f'pkg:maven/fixture/library-{i}@1',
                               'evidence': {'occurrences': [{'location': library.name}]},
                               'hashes': [{'alg': 'SHA-256', 'content': hashlib.sha256(library.read_bytes()).hexdigest()}]})
    covered = [c['purl'] for c in components]
    if components:
        nested = 'pkg:maven/fixture/embedded@1'
        components[0]['components'] = [{'purl': nested}]
        if include_nested:
            covered.append(nested)
    prefix = 'META-INF/parrot/notices/'
    index = json.dumps({'fixture': {'components': covered,
                                    'files': {'LICENSE': hashlib.sha256(b'Fixture notice').hexdigest()}}}).encode()
    reference = {'type': 'license', 'url': 'pkg:maven/fixture/gateway@1#'+prefix+'index.json',
                 'hashes': [{'alg': 'SHA-256', 'content': hashlib.sha256(index).hexdigest()}]}
    bom = {'metadata': {'component': {'externalReferences': [reference]}}, 'components': components}
    with zipfile.ZipFile(path, 'w') as jar:
        jar.writestr('META-INF/LICENSE', b'Fixture license')
        if include_source:
            source = io.BytesIO()
            with zipfile.ZipFile(source, 'w') as project:
                project.writestr('LICENSE', b'Fixture license')
                for name in ('pom.xml', 'settings-central.xml',
                             'src/main/scala/parrot/protocol/jvm/ParrotGatewayMain.scala',
                             'src/main/java/parrot/protocol/jvm/InboxNative.java'):
                    project.writestr('interop/jvm/' + name, 'fixture')
            jar.writestr('META-INF/parrot/source/fixture-sources.jar', source.getvalue())
        jar.writestr('META-INF/parrot/runtime.cdx.json', json.dumps(bom))
        jar.writestr(prefix+'index.json', index)
        if published_notice is not None:
            jar.writestr(prefix+'fixture/LICENSE', published_notice)
