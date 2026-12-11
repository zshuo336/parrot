# SPDX-License-Identifier: AGPL-3.0-only
"""Check the actual published JAR and failure behavior through build.sh."""
import hashlib
import json
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest
import zipfile

ROOT = Path(__file__).resolve().parent
COMPONENT = Path('target/websearch-jvm-1.0.0.jar')
JIEBA = Path('lib/jieba-analysis-1.0.2.jar')


class BundledDependencies(unittest.TestCase):
    def test_published_contents(self):
        manifest = (ROOT / 'bundled.cdx.json').read_bytes()
        components = json.loads(manifest)['components']
        self.assertEqual({c['name'] for c in components},
                         {'jieba-analysis', 'antlr4-runtime', 'checker-qual', 'tomlj'})
        with zipfile.ZipFile(ROOT / COMPONENT) as product:
            self.assertEqual(product.read('META-INF/bundled.cdx.json'), manifest)
            self.assertIn(b'Created-By: Parrot Websearch\r\n', product.read('META-INF/MANIFEST.MF'))
            self.assertEqual(product.read('META-INF/LICENSE'), (ROOT.parents[2] / 'LICENSE').read_bytes())
            for local in ('THIRD_PARTY.md', 'licenses/Apache-2.0.txt', 'licenses/ANTLR-BSD-3-Clause.txt'):
                self.assertEqual(product.read('META-INF/licenses/' + Path(local).name), (ROOT / local).read_bytes())
            for component in components:
                name, version = component['name'], component['version']
                filename = f'{name}-{version}.jar'
                if name == 'jieba-analysis':
                    jar = ROOT / JIEBA
                else:
                    jar = Path.home() / '.m2/repository' / component['group'].replace('.', '/') / name / version / filename
                with zipfile.ZipFile(jar) as dependency:
                    for member in dependency.namelist():
                        if member.endswith('.class') and member != 'module-info.class' and not member.startswith('META-INF/'):
                            self.assertEqual(product.read(member), dependency.read(member), member)
                    if name == 'jieba-analysis':
                        for model in ('dict.txt', 'prob_emit.txt'):
                            self.assertEqual(product.read(model), dependency.read(model))
                    if name == 'checker-qual':
                        self.assertEqual(product.read(f'META-INF/licenses/{filename}/META-INF_LICENSE.txt'),
                                         dependency.read('META-INF/LICENSE.txt'))

    def test_invalid_inputs_preserve_published_jar(self):
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            component = repo / 'apps/websearch/jvm'
            shutil.copytree(ROOT, component, ignore=shutil.ignore_patterns('target', '__pycache__'))
            (component / 'target').mkdir()
            product = component / COMPONENT
            shutil.copyfile(ROOT / COMPONENT, product)
            previous = hashlib.sha256(product.read_bytes()).digest()
            (repo / 'interop').mkdir()
            (repo / 'interop/jvm').symlink_to(ROOT.parents[2] / 'interop/jvm', target_is_directory=True)
            (repo / 'LICENSE').symlink_to(ROOT.parents[2] / 'LICENSE')

            def rejects(reason):
                result = subprocess.run(['bash', 'build.sh'], cwd=component, stdout=subprocess.PIPE,
                                        stderr=subprocess.STDOUT, text=True, check=False)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(reason, result.stdout)
                self.assertEqual(previous, hashlib.sha256(product.read_bytes()).digest())

            with zipfile.ZipFile(ROOT / JIEBA) as source, zipfile.ZipFile(component / JIEBA, 'w') as changed:
                for entry in source.infolist():
                    data = source.read(entry)
                    if entry.filename == 'dict.txt':
                        data += b'\nparrotfixture 32 n\n'
                    changed.writestr(entry, data)
            rejects('checksum mismatch: ' + JIEBA.name)
            (component / JIEBA).unlink()
            rejects('inventory mismatch')
            shutil.copyfile(ROOT / JIEBA, component / JIEBA)
            shutil.copyfile(ROOT / JIEBA, component / 'lib/unlisted.jar')
            rejects('inventory mismatch')


if __name__ == '__main__':
    unittest.main(verbosity=2)
