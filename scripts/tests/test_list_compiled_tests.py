# SPDX-License-Identifier: AGPL-3.0-only
"""Check the compiled test inventory against small, real Cargo builds."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

SCRIPT = Path(__file__).resolve().parents[1] / "list_compiled_tests.py"


class CompiledTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.tmp = tempfile.TemporaryDirectory(prefix="parrot-inventory-")
        cls.addClassCleanup(cls.tmp.cleanup)
        root = Path(cls.tmp.name)
        (root / "src").mkdir()
        (root / "Cargo.toml").write_text(
            '[package]\nname="fixture"\nversion="0.1.0"\nedition="2021"\n'
        )
        (root / "src/lib.rs").write_text(
            '#[test] fn ordinary() {}\n'
            '#[test] #[ignore = "manual"] fn delayed() { panic!("must only enumerate"); }\n'
        )
        cls.build = subprocess.check_output(
            ["cargo", "test", "--offline", "--no-run", "--message-format=json"],
            cwd=root, env=dict(os.environ, CARGO_TARGET_DIR=str(root / "target")), text=True,
        )
        cls.stream = root / "build.jsonl"

    def collect(self, stream):
        self.stream.write_text(stream)
        return subprocess.run([sys.executable, str(SCRIPT), str(self.stream)],
                              capture_output=True, text=True, timeout=30)

    def test_names_and_ignore_metadata(self):
        result = self.collect(self.build)
        self.assertEqual(result.returncode, 0, result.stderr)
        group, = json.loads(result.stdout)
        self.assertEqual(group["tests"], ["delayed", "ordinary"])
        self.assertEqual(group["ignore_reasons"], {"delayed": "manual"})

    def test_appended_build_cannot_mask_the_first_result(self):
        for first in (self.build, '{"reason":"build-finished","success":false}\n'):
            with self.subTest(first_success=first == self.build):
                result = self.collect(first + self.build)
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(result.stdout, "")

    def test_duplicate_artifact_cannot_double_the_case_count(self):
        artifact = next(line for line in self.build.splitlines()
                        if json.loads(line).get("executable"))
        result = self.collect(artifact + "\n" + self.build)
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(result.stdout, "")


if __name__ == "__main__":
    unittest.main()
