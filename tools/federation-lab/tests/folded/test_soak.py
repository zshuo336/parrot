# SPDX-License-Identifier: AGPL-3.0-only
from contextlib import ExitStack
from pathlib import Path
import os
import tempfile
from types import SimpleNamespace
import unittest

from soak import check_growth, DISK_GROWTH, GROWTH, sample


class ResourceGrowthTests(unittest.TestCase):
    def test_limits_apply_to_every_node_and_include_the_boundary(self):
        baseline = {"nodes": {"a": dict.fromkeys(GROWTH, 10), "b": dict.fromkeys(GROWTH, 10)},
                    "node_files_allocated_bytes": 4096}
        at_limit = {"nodes": {name: {k: 10 + v for k, v in GROWTH.items()} for name in ("a", "b")},
                    "node_files_allocated_bytes": 4096 + DISK_GROWTH}
        check_growth(baseline, at_limit)
        for key in GROWTH:
            with self.subTest(key=key):
                at_limit["nodes"]["b"][key] += 1
                with self.assertRaisesRegex(RuntimeError, f"b {key} grew"):
                    check_growth(baseline, at_limit)
                at_limit["nodes"]["b"][key] -= 1
        at_limit["node_files_allocated_bytes"] += 1
        with self.assertRaisesRegex(RuntimeError, "disk growth"):
            check_growth(baseline, at_limit)
        del at_limit["nodes"]["b"]
        with self.assertRaisesRegex(RuntimeError, "population changed"):
            check_growth(baseline, at_limit)

    @unittest.skipUnless(Path("/proc/self/fd").is_dir(), "Linux process resource counters")
    def test_open_descriptor_growth_is_measured_and_exited_process_is_rejected(self):
        proc = SimpleNamespace(pid=os.getpid(), poll=lambda: None)
        with tempfile.TemporaryDirectory() as tmp, ExitStack() as handles:
            root = Path(tmp)
            initial = sample(root, {"node": proc})
            for _ in range(GROWTH["fds"] + 1):
                handles.enter_context(open(os.devnull, "rb"))
            with self.assertRaisesRegex(RuntimeError, "node fds grew"):
                check_growth(initial, sample(root, {"node": proc}))
            proc.poll = lambda: 1
            proc.returncode = 1
            with self.assertRaisesRegex(RuntimeError, "node exited during load"):
                sample(root, {"node": proc})


if __name__ == "__main__":
    unittest.main()
