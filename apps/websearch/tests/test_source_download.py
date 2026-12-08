# SPDX-License-Identifier: AGPL-3.0-only
import io
from pathlib import Path
import tarfile
import tempfile
import unittest

from source_download import verify_members


class SourceVersion(unittest.TestCase):
    def test_archive_with_same_version_label_and_other_source_fails(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            app = root / "apps/websearch"
            app.mkdir(parents=True)
            listing = "644 apps/websearch/main.rs\n"
            (app / "source-files.txt").write_text(listing)
            main = app / "main.rs"
            main.write_bytes(b"fn main() {}")
            main.chmod(0o644)
            body = io.BytesIO()
            with tarfile.open(fileobj=body, mode="w:gz") as archive:
                archive.add(main, arcname="parrot-websearch/apps/websearch/main.rs")
            verify_members(body.getvalue(), root)
            main.write_bytes(b"fn main() { }")
            with self.assertRaisesRegex(ValueError, "source differs"):
                verify_members(body.getvalue(), root)
