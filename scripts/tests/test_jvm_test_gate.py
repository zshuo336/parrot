# SPDX-License-Identifier: AGPL-3.0-only
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import check_jvm_tests


class JvmTestGate(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        source = self.root / 'src/test/scala/example'
        source.mkdir(parents=True)
        for name in ('FirstSpec', 'SecondSpec'):
            (source / f'{name}.scala').touch()
        self.reports = self.root / 'target/surefire-reports'
        self.reports.mkdir(parents=True)

    def report(self, directory, suite, status=''):
        (directory / f'TEST-example.{suite}.xml').write_text(
            f'<testsuite name="example.{suite}" tests="1" errors="0" failures="0">'
            f'<testcase classname="example.{suite}" name="round trip">{status}</testcase></testsuite>')

    def test_only_current_invocation_can_satisfy_required_suites(self):
        for suite in ('FirstSpec', 'SecondSpec'):
            self.report(self.reports, suite)
        with patch.object(subprocess, 'run') as run:
            with self.assertRaisesRegex(ValueError, 'FirstSpec, example.SecondSpec'):
                check_jvm_tests.main(self.root)
            def partial(command, **kwargs):
                fresh = next(arg for arg in command if arg.startswith('-Dparrot.junitxml=.,')).split(',')[1]
                self.report(self.reports / fresh, 'FirstSpec')
            run.side_effect = partial
            with self.assertRaisesRegex(ValueError, 'No successful tests reported for example.SecondSpec$'):
                check_jvm_tests.main(self.root)
        self.assertEqual(len(list(self.reports.iterdir())), 2)

    def test_failure_and_skip_override_successful_process_exit(self):
        self.report(self.reports, 'FirstSpec')
        for marker in ('<failure/>', '<error/>', '<skipped/>'):
            with self.subTest(marker=marker):
                self.report(self.reports, 'SecondSpec', marker)
                with self.assertRaisesRegex(ValueError, 'unsuccessful'):
                    check_jvm_tests.verify(self.root, self.reports)
        self.report(self.reports, 'SecondSpec')
        check_jvm_tests.verify(self.root, self.reports)


if __name__ == '__main__':
    unittest.main()
