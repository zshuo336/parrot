# SPDX-License-Identifier: AGPL-3.0-only
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from compose_mesh import check_bridge_capacity


class BridgeCapacityTests(unittest.TestCase):
    def test_host_connections_to_all_300_containers_count_towards_capacity(self):
        with tempfile.TemporaryDirectory() as temp:
            limit = Path(temp) / "gc_thresh3"
            with patch("compose_mesh.Path", return_value=limit):
                for capacity in (1024, 1217):
                    with self.subTest(capacity=capacity):
                        limit.write_text(str(capacity))
                        with self.assertRaisesRegex(RuntimeError, "1218 planned entries"):
                            check_bridge_capacity(6, 50)
                limit.write_text("1218")
                check_bridge_capacity(6, 50)


if __name__ == "__main__":
    unittest.main()
