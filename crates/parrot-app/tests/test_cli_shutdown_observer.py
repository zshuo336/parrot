# SPDX-License-Identifier: AGPL-3.0-only
import unittest

from run_cli_shutdown import require_case_listeners


class CaseListeners(unittest.TestCase):
    def setUp(self):
        self.cases = [dict(jvm_pid=12, port=45001), dict(jvm_pid=14, port=45002)]
        self.jvms = [
            dict(pid=12, created=100, listeners=[(2, '127.0.0.1', 45001)]),
            dict(pid=14, created=101, listeners=[(2, '127.0.0.1', 45002)]),
        ]

    def test_distinct_processes_own_their_listeners(self):
        require_case_listeners(self.cases, self.jvms)

    def test_swapping_two_observed_ports_invalidates_both_cases(self):
        for case, other in zip(self.cases, reversed(self.jvms)):
            case['port'] = other['listeners'][0][2]
        with self.assertRaisesRegex(RuntimeError, 'missing or ambiguous'):
            require_case_listeners(self.cases, self.jvms)

    def test_duplicate_case_cannot_borrow_another_process_count(self):
        with self.assertRaisesRegex(RuntimeError, 'reused'):
            require_case_listeners(self.cases[:1] * 2, self.jvms)

    def test_pid_and_port_reused_by_two_generations_is_ambiguous(self):
        reused = dict(self.jvms[0], created=150)
        with self.assertRaisesRegex(RuntimeError, 'missing or ambiguous'):
            require_case_listeners(self.cases, self.jvms + [reused])


if __name__ == '__main__':
    unittest.main()
