# SPDX-License-Identifier: AGPL-3.0-only
import unittest

from verify import PROBE, read_observation


class ProbeReceiptTest(unittest.TestCase):
    sample = 'WASM_PROBE {"counter":[0,7],"sum":32640}'
    named = f"test {PROBE} ... ok"
    summary = "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 16 filtered out; finished in 0.01s"

    def test_named_probe_with_actual_values(self):
        output = "\n".join(["running 1 test", self.sample, self.named, "", self.summary])
        self.assertEqual(read_observation(output), {"counter": [0, 7], "sum": 32640})

    def test_incomplete_or_inconsistent_output(self):
        for lines in [
            [],
            [self.summary.replace("1 passed", "0 passed")],
            [self.named, self.summary],
            [self.sample, self.summary],
            [self.sample, self.named, self.summary.replace("0 failed", "1 failed")],
            [self.sample, self.sample, self.named, self.summary],
            [self.sample, self.named, self.named, self.summary],
            [self.sample, self.named, self.summary, self.summary],
            [self.sample.replace("32640", "1"), self.named, self.summary],
            [self.sample.replace("[0,7]", "[false,7]"), self.named, self.summary],
        ]:
            with self.subTest(lines=lines), self.assertRaises(RuntimeError):
                read_observation("\n".join(lines))


if __name__ == "__main__":
    unittest.main()
