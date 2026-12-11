# SPDX-License-Identifier: AGPL-3.0-only
"""Regression checks for the two-host fixture drivers' final libtest result."""
from pathlib import Path
import runpy
import subprocess
import tempfile
import unittest

SCRIPTS = Path(__file__).resolve().parents[1]
receipt = runpy.run_path(str(SCRIPTS / "check_component_receipts_cross_host.py"))
flow = runpy.run_path(str(SCRIPTS / "check_ordered_flow_cross_host.py"))


def result(case):
    return (f"successes:\n    {case}\n\n"
            "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 0.01s\n")


class CrossHostResults(unittest.TestCase):
    def test_receipt_requires_parent_and_business_confirmation(self):
        marker = receipt["RECOVERY"] + "\n"
        expected = "physical_source"
        check = receipt["check_case"]
        check(expected, 0, (marker + result(expected)).encode())
        nested = marker + f"test {expected} ... ok\n" + result(expected) + result("another_case")
        with self.assertRaises(subprocess.CalledProcessError):
            check(expected, 0, nested.encode())
        with self.assertRaises(RuntimeError):
            check(expected, 0, result(expected).encode())
        with self.assertRaises(RuntimeError):
            check(expected, 1, (marker + result(expected)).encode())

    def test_flow_rejects_a_nested_success_for_the_requested_case(self):
        case = "multihost::mtls_multihost"
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / "peer.log"
            path.write_text("FLOW_READY 127.0.0.1:1234\n" + result(case))
            self.assertIn("FLOW_READY 127.0.0.1:1234", flow["passed"](path, 0, case))
            with self.assertRaises(RuntimeError):
                flow["passed"](path, 1, case)
            path.write_text(f"test {case} ... ok\n" + result(case) + result("another_case"))
            with self.assertRaises(subprocess.CalledProcessError):
                flow["passed"](path, 0, case)
