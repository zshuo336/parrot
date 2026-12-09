# SPDX-License-Identifier: AGPL-3.0-only
"""Exercise actual Make recipes and failure propagation on the selected GNU Make.

PARROT_MAKE selects another make executable; PARROT_MAKEFILE selects a frozen
baseline. Tool shims inject process failures, without running gateways or builds.
"""
import os
import shlex
import sys
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[2]
MAKEFILE = Path(os.environ.get("PARROT_MAKEFILE", ROOT / "Makefile"))
MAKE = shutil.which(os.environ.get("PARROT_MAKE", "make"))


class MakeContracts(unittest.TestCase):
    def setUp(self):
        self.assertIsNotNone(MAKE, "GNU Make is required; missing tools are not skips")
        self.temporary = tempfile.TemporaryDirectory(prefix="parrot-make-contract-")
        self.addCleanup(self.temporary.cleanup)
        self.directory = Path(self.temporary.name)
        # Recursive $(MAKE) reads this same, unmodified production Makefile.
        shutil.copyfile(MAKEFILE, self.directory / "Makefile")
        self.events = self.directory / "events"
        self.bin = self.directory / "bin"
        self.bin.mkdir()
        self.environment = dict(os.environ)
        for key in ["MAKEFLAGS", "MFLAGS", "GNUMAKEFLAGS", "MAKELEVEL", "MAKEOVERRIDES",
                    "PARROT_UNDEFINED_MAKE_CONTRACT"]:
            self.environment.pop(key, None)
        self.environment.update(
            PATH=str(self.bin) + os.pathsep + os.environ.get("PATH", ""),
            PARROT_MAKE_TEST_EVENTS=str(self.events),
            PARROT_MAKE_FAIL_TOOL="", PARROT_MAKE_FAIL_ARG="",
        )
        for directory in ['interop/erlang', 'interop/jvm', 'apps/crawler-lab/erlang', 'apps/crawler-lab/jvm']:
            (self.directory / directory).mkdir(parents=True)
        for name in ["cargo", "erl", "erlc", "mvn", "java", "node", "python3", "launcher"]:
            path = self.bin / name
            path.write_text(
                '#!/bin/sh\n'
                'printf "%s\\n" "${0##*/}:$*" >> "$PARROT_MAKE_TEST_EVENTS"\n'
                'if [ "${0##*/}" = "$PARROT_MAKE_FAIL_TOOL" ] && '
                '{ [ "$1" = "$PARROT_MAKE_FAIL_ARG" ] || [ "$*" = "$PARROT_MAKE_FAIL_ARG" ]; }; then exit 23; fi\n'
                'exit 0\n'
            )
            path.chmod(0o755)
        shutil.copyfile(self.bin / "launcher", self.directory / "launcher")
        (self.directory / "launcher").chmod(0o755)
        (self.directory / "probes.mk").write_text(
            ".PHONY: contract-compound contract-pipeline contract-undefined contract-handled\n"
            "contract-compound:\n\t@false; echo FALSE_SUCCESS\n"
            "contract-pipeline:\n\t@false | cat; echo FALSE_SUCCESS\n"
            "contract-undefined:\n\t@echo \"$$PARROT_UNDEFINED_MAKE_CONTRACT\"; echo FALSE_SUCCESS\n"
            "contract-handled:\n\t@if false; then exit 1; fi; false || true; printf ok | cat\n"
        )

    def run_make(self, target, *args, fail_tool="", fail_arg=""):
        environment = dict(self.environment, PARROT_MAKE_FAIL_TOOL=fail_tool,
                           PARROT_MAKE_FAIL_ARG=fail_arg)
        result = subprocess.run(
            [MAKE, "--no-print-directory", "-f", "Makefile", "-f", "probes.mk",
             target, "CARGO=" + str(self.bin / "cargo"), "LAB_SCRIPT=launcher", *args],
            # This is a hang watchdog, not a recipe performance threshold.
            cwd=self.directory, env=environment, text=True, capture_output=True, timeout=60,
        )
        events = self.events.read_text().splitlines() if self.events.exists() else []
        return result, events

    def failed(self, result):
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertNotIn("FALSE_SUCCESS", result.stdout)
        self.assertNotIn("五运行时全链场景通过", result.stdout)
        self.assertNotIn("crawler 场景通过", result.stdout)
        self.assertNotIn("快速模式完成", result.stdout)

    def test_compound_recipe_stops_after_failed_command(self):
        result, _ = self.run_make("contract-compound")
        self.failed(result)

    def test_pipeline_propagates_failure_from_an_earlier_process(self):
        result, _ = self.run_make("contract-pipeline")
        self.failed(result)

    def test_undefined_recipe_variable_is_an_error(self):
        result, _ = self.run_make("contract-undefined")
        self.failed(result)
        self.assertIn("PARROT_UNDEFINED_MAKE_CONTRACT", result.stderr)

    def test_handled_errors_and_successful_pipelines_remain_valid(self):
        result, _ = self.run_make("contract-handled")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "ok")

    def test_lab_build_failure_does_not_launch_stale_binary_or_print_success(self):
        result, events = self.run_make("test-lab", fail_tool="cargo", fail_arg="build")
        self.failed(result)
        self.assertTrue(any(line.startswith("cargo:build") for line in events), events)
        self.assertFalse(any(line.startswith("launcher:") for line in events), events)

    def test_lab_scenario_failure_is_not_success(self):
        result, events = self.run_make("test-lab", fail_tool="launcher", fail_arg="--pages")
        self.failed(result)
        self.assertTrue(any(line.startswith("launcher:--pages 200") for line in events), events)

    def test_lab_success_requires_both_build_and_scenario(self):
        result, events = self.run_make("test-lab")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        steps = [line.split(":", 1)[0] for line in events if line.startswith(("cargo:", "launcher:"))]
        self.assertEqual(steps, ["cargo", "launcher"])
        self.assertIn("crawler 场景通过", result.stdout)

    def test_lab_gateway_build_failure_does_not_launch(self):
        result, events = self.run_make("test-lab", fail_tool="erlc", fail_arg="parrot_gw.erl")
        self.failed(result)
        self.assertTrue(any(line.startswith("erlc:parrot_gw.erl") for line in events), events)
        self.assertFalse(any(line.startswith("launcher:") for line in events), events)

    def test_lab_component_build_failure_does_not_launch(self):
        result, events = self.run_make("test-lab", fail_tool="erlc", fail_arg="frontier.erl")
        self.failed(result)
        self.assertTrue(any(line.startswith("erlc:frontier.erl") for line in events), events)
        self.assertFalse(any(line.startswith("launcher:") for line in events), events)

    def test_recursive_test_target_preserves_build_failure(self):
        result, events = self.run_make("test", "MODE=fast", fail_tool="cargo", fail_arg="build")
        self.failed(result)
        self.assertTrue(any(line.startswith("cargo:build") for line in events), events)
        self.assertFalse(any(line.startswith("cargo:test") for line in events), events)

    def test_recursive_test_target_preserves_test_failure(self):
        result, events = self.run_make("test", "MODE=fast", fail_tool="cargo", fail_arg="test")
        self.failed(result)
        self.assertEqual([line.split(":", 1)[0] for line in events], ["cargo", "python3", "cargo"])
        self.assertTrue(events[-1].startswith("cargo:test"), events)


    def test_erlang_compile_failure_prevents_runtime_tests_and_cleans_temporary_beams(self):
        temporary_beams = self.directory / "temporary-beams"
        temporary_beams.mkdir()
        self.environment["TMPDIR"] = str(temporary_beams)
        for target in ["erl", "check-erl"]:
            with self.subTest(target=target):
                if self.events.exists():
                    self.events.unlink()
                result, events = self.run_make(target, fail_tool="erlc", fail_arg="-Werror")
                self.failed(result)
                self.assertTrue(any(line.startswith("erlc:-Werror") for line in events), events)
                self.assertFalse(any(line.startswith(("erl:", "python3:")) for line in events), events)
                # macOS developer-tool shims may materialize their own
                # xcrun_db cache beside the command's temporary output.
                remaining = [path for path in temporary_beams.iterdir()
                             if not (sys.platform == 'darwin' and path.name == 'xcrun_db')]
                self.assertEqual(remaining, [])

    def test_component_preparation_failure_prevents_cargo_tests(self):
        for target in ['test-fast', 'test-stress']:
            with self.subTest(target=target):
                self.events.unlink(missing_ok=True)
                result, events = self.run_make(target, fail_tool='python3',
                                               fail_arg='scripts/crawler_business_artifacts.py')
                self.failed(result)
                self.assertTrue(any(line.startswith('python3:scripts/crawler_business_artifacts.py build') for line in events), events)
                self.assertFalse(any(line.startswith('cargo:test') for line in events), events)

    def test_erlang_targets_execute_lease_activation_once(self):
        expected = 'erl:lease-activation-contract'
        for target in ['erl', 'check-erl']:
            with self.subTest(target=target):
                self.events.unlink(missing_ok=True)
                result, events = self.run_make(target, 'ERL_LEASE_RUN=erl lease-activation-contract')
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertEqual(events.count(expected), 1, events)

    def test_erlang_targets_execute_shared_fixture_contracts_once(self):
        for target in ['erl', 'check-erl']:
            with self.subTest(target=target):
                self.events.unlink(missing_ok=True)
                result, events = self.run_make(target, 'ERL_VECTOR_RUN=python3 shared-fixture-contract')
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertEqual(events.count('python3:shared-fixture-contract'), 1, events)

    def test_erlang_shared_fixture_failure_stops_runtime_tests(self):
        for target in ['erl', 'check-erl']:
            with self.subTest(target=target):
                self.events.unlink(missing_ok=True)
                result, events = self.run_make(target, 'ERL_VECTOR_RUN=python3 shared-fixture-contract',
                                               fail_tool='python3', fail_arg='shared-fixture-contract')
                self.failed(result)
                self.assertEqual(events.count('python3:shared-fixture-contract'), 1, events)
                self.assertFalse(any(line.startswith('erl:') for line in events), events)
                self.assertEqual(events[-1], 'python3:shared-fixture-contract', events)

    def test_erlang_lease_activation_failure_stops_later_tests(self):
        expected = 'erl:lease-activation-contract'
        for target in ['erl', 'check-erl']:
            with self.subTest(target=target):
                self.events.unlink(missing_ok=True)
                result, events = self.run_make(target, 'ERL_LEASE_RUN=erl lease-activation-contract',
                                               fail_tool='erl', fail_arg='lease-activation-contract')
                self.failed(result)
                self.assertEqual(events.count(expected), 1, events)
                self.assertEqual(events[-1], expected, events)

    def test_erlang_targets_execute_boundary_suites_once(self):
        for target in ['erl', 'check-erl']:
            with self.subTest(target=target):
                self.events.unlink(missing_ok=True)
                result, events = self.run_make(target)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                for script in ['test_negotiated_limits.py', 'test_heartbeat_envelopes.py']:
                    self.assertEqual(events.count('python3:interop/erlang/' + script), 1, events)

    def test_erlang_boundary_suite_failure_stops_later_tests(self):
        for target in ['erl', 'check-erl']:
            for script in ['test_negotiated_limits.py', 'test_heartbeat_envelopes.py']:
                with self.subTest(target=target, script=script):
                    self.events.unlink(missing_ok=True)
                    path = 'interop/erlang/' + script
                    expected = 'python3:' + path
                    result, events = self.run_make(target, fail_tool='python3', fail_arg=path)
                    self.failed(result)
                    self.assertEqual(events.count(expected), 1, events)
                    self.assertEqual(events[-1], expected, events)

    def test_unrelated_crate_scope_does_not_require_business_components(self):
        result, events = self.run_make('test-fast', 'CRATE=parrot', fail_tool='python3',
                                       fail_arg='scripts/crawler_business_artifacts.py')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse(any(line.startswith('python3:') for line in events), events)
        self.assertTrue(any(line.startswith('cargo:test -p parrot') for line in events), events)

    def test_crawler_scope_prepares_receipt_before_tests(self):
        result, events = self.run_make('test-fast', 'CRATE=crawler-lab')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual([line.split(':', 1)[0] for line in events], ['cargo', 'python3', 'cargo'])
        self.assertTrue(events[-1].startswith('cargo:test -p crawler-lab'), events)


    def performance_failure(self, name):
        # Model only test selection, not performance: the chosen contract fails
        # deterministically if the actual recipe asks Cargo to execute it.
        self.environment['PARROT_PERF_FAILURE'] = name
        self.environment['PARROT_PERF_NO_TESTS'] = ''
        (self.bin / 'cargo').write_text(
            '#!' + sys.executable + '\n' + r'''
import os, sys
from pathlib import Path
args = sys.argv[1:]
with Path(os.environ['PARROT_MAKE_TEST_EVENTS']).open('a') as out:
    out.write('cargo:' + ' '.join(args) + '\n')
if not args or args[0] != 'test' or '--release' not in args:
    sys.exit(0)
current = 'a5_herd_spawn_throughput_thread'
stretch = current + '_stretch'
a1 = 'a1_dedicated_thread_isolation'
m4 = 'm4_static_track_matches_pure_actix'
names = {current, stretch, a1, m4}
if '--test' in args and args[args.index('--test') + 1] == 'test_thread_advantages':
    names.remove(m4)
if '--exact' in args:
    names.intersection_update(args)
if '--include-ignored' not in args and '--ignored' not in args:
    names.clear()
for index, arg in enumerate(args[:-1]):
    if arg == '--skip':
        names = {name for name in names if args[index + 1] not in name}
if os.environ.get('PARROT_PERF_NO_TESTS'):
    names.clear()
if '--list' in args:
    for name in sorted(names):
        print(name + ': test')
    sys.exit(0)
sys.exit(23 if os.environ['PARROT_PERF_FAILURE'] in names else 0)
''')
        (self.bin / 'cargo').chmod(0o755)

    def assert_current_performance_selection(self, events):
        selected = [e for e in events if e.startswith('cargo:test ') and '--release' in e]
        self.assertTrue(selected, events)
        for line in selected:
            args = shlex.split(line[len('cargo:'):])
            self.assertIn('--include-ignored', args)
            skips = [args[i + 1] for i, a in enumerate(args[:-1]) if a == '--skip']
            expected = ['a5_herd_spawn_throughput_thread_stretch']
            if '--lib' in args and '--tests' in args:
                expected.insert(0, 'thread_exhaustion_')
            self.assertEqual(skips, expected, line)
            self.assertEqual([a for a in args if a.startswith('--test-threads=')], ['--test-threads=1'])

    def test_full_acceptance_excludes_only_a5_stretch(self):
        self.performance_failure('a5_herd_spawn_throughput_thread_stretch')
        result, events = self.run_make('test-full')
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assert_current_performance_selection(events)

    def test_stress_acceptance_excludes_only_a5_stretch(self):
        self.performance_failure('a5_herd_spawn_throughput_thread_stretch')
        result, events = self.run_make('test-stress')
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assert_current_performance_selection(events)

    def test_linux_full_and_stress_require_the_isolated_thread_exhaustion_gate(self):
        (self.bin / 'uname').write_text('#!/bin/sh\nprintf "Linux\\n"\n')
        (self.bin / 'uname').chmod(0o755)
        self.performance_failure('no-performance-failure')
        for target in ['test-full', 'test-stress']:
            with self.subTest(target=target):
                self.events.unlink(missing_ok=True)
                result, events = self.run_make(
                    target, 'CRATE=parrot', fail_tool='python3',
                    fail_arg='scripts/check_mailbox_thread_exhaustion.py',
                )
                self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertNotIn('✓ 压测模式完成', result.stdout)
                self.assertEqual(events.count(
                    'python3:scripts/check_mailbox_thread_exhaustion.py --release'), 1, events)
                self.assertNotIn('✓ 全模式完成', result.stdout)

    def test_linux_unrelated_crate_scope_does_not_run_the_parrot_exhaustion_gate(self):
        (self.bin / 'uname').write_text('#!/bin/sh\nprintf "Linux\\n"\n')
        (self.bin / 'uname').chmod(0o755)
        self.performance_failure('no-performance-failure')
        result, events = self.run_make('test-stress', 'CRATE=parrot-api')
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertFalse(any('check_mailbox_thread_exhaustion.py' in event for event in events))

    def test_linux_full_and_stress_propagate_native_join_gate_failure(self):
        (self.bin / 'uname').write_text('#!/bin/sh\nprintf "Linux\\n"\n')
        (self.bin / 'uname').chmod(0o755)
        self.performance_failure('no-performance-failure')
        for target in ['test-full', 'test-stress']:
            with self.subTest(target=target):
                self.events.unlink(missing_ok=True)
                result, events = self.run_make(target, 'CRATE=parrot', fail_tool='python3',
                                               fail_arg='scripts/check_mailbox_thread_exhaustion.py --native-join --release')
                self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertEqual(events.count(
                    'python3:scripts/check_mailbox_thread_exhaustion.py --native-join --release'), 1, events)

    def test_ci_release_acceptance_excludes_only_a5_stretch(self):
        workflow = Path(os.environ.get('PARROT_CI_WORKFLOW', ROOT / '.github/workflows/ci.yml'))
        lines = workflow.read_text().splitlines()
        marker = '      - name: Release-only threshold tests'
        self.assertEqual(lines.count(marker), 1)
        command_line = lines[lines.index(marker) + 1].strip()
        self.assertTrue(command_line.startswith('run: '))
        command = shlex.split(command_line[len('run: '):])
        if command[0] == 'make':
            command[0] = MAKE
        self.performance_failure('a5_herd_spawn_throughput_thread_stretch')
        result = subprocess.run(command, cwd=self.directory, env=self.environment,
                                capture_output=True, text=True, timeout=15)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assert_current_performance_selection(self.events.read_text().splitlines())

    def test_explicit_a5_stretch_target_preserves_failure(self):
        name = 'a5_herd_spawn_throughput_thread_stretch'
        self.performance_failure(name)
        result, events = self.run_make('check-a5-stretch')
        self.failed(result)
        selected = [e for e in events if e.startswith('cargo:test ') and '--list' not in e]
        self.assertEqual(len(selected), 1, events)
        args = shlex.split(selected[0][len('cargo:'):])
        self.assertIn(name, args)
        self.assertIn('--exact', args)
        self.assertIn('--ignored', args)
        self.assertNotIn('--skip', args)

    def test_current_a5_target_preserves_failure(self):
        name = 'a5_herd_spawn_throughput_thread'
        self.performance_failure(name)
        result, events = self.run_make('check-a5-perf')
        self.failed(result)
        selected = [e for e in events if e.startswith('cargo:test ') and '--list' not in e]
        self.assertEqual(len(selected), 1, events)
        args = shlex.split(selected[0][len('cargo:'):])
        self.assertIn(name, args)
        self.assertIn('--exact', args)
        self.assertIn('--ignored', args)

    def test_full_keeps_a1_as_a_failing_requirement(self):
        self.performance_failure('a1_dedicated_thread_isolation')
        result, events = self.run_make('test-full')
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertNotIn('✓ 全模式完成', result.stdout)
        self.assertTrue(any('--release' in e for e in events), events)

    def test_stress_keeps_m4_as_a_failing_requirement(self):
        self.performance_failure('m4_static_track_matches_pure_actix')
        result, events = self.run_make('test-stress')
        self.failed(result)
        self.assertTrue(any('--release' in e for e in events), events)

    def test_m4_gate_requires_both_results_from_the_same_run(self):
        semantic = 'm4_echo_semantics_in_every_profile'
        threshold = 'm4_static_track_matches_pure_actix'
        self.prepare_cargo_fixture()
        # Keep the real result parser. Inject only the Cargo process output.
        cargo = self.bin / 'cargo'
        cargo.unlink()
        for progress, names, count, status, accepted in [
            ([semantic, threshold], [semantic, threshold], 2, 0, True),
            ([semantic], [semantic], 1, 0, False),
            ([threshold], [threshold], 1, 0, False),
            ([], [], 0, 0, False),
            ([semantic, threshold], [semantic, threshold, threshold], 3, 0, False),
            ([semantic, threshold], [semantic], 1, 0, False),
            ([semantic, threshold], [semantic, threshold], 0, 0, False),
            ([semantic, threshold], [semantic, threshold], 2, 23, False),
        ]:
            with self.subTest(progress=progress, names=names, count=count, status=status):
                rows = [f'test {name} ... ok' for name in progress]
                summary = f'test result: ok. {count} passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s'
                output = '\n'.join([*rows, 'successes:', *('    ' + name for name in names), '', summary])
                cargo.write_text('#!/bin/sh\n' + 'printf "%s\\n" ' + shlex.quote(output) + f'\nexit {status}\n')
                cargo.chmod(0o755)
                result, _ = self.run_make('check-m4-perf')
                self.assertEqual(result.returncode == 0, accepted, result.stdout + result.stderr)

    def test_m4_gate_accepts_real_ignored_and_ordinary_cases(self):
        tests = self.prepare_cargo_fixture()
        source = tests / 'bench_m4_actix_parity.rs'
        semantic = '#[test] fn m4_echo_semantics_in_every_profile() {}'
        threshold = '#[test] #[ignore] fn m4_static_track_matches_pure_actix() {}'
        source.write_text(semantic + '\n' + threshold)
        subprocess.run([self.bin / 'cargo', 'generate-lockfile', '--offline'],
                       cwd=self.directory, env=self.environment, check=True)
        self.environment['CARGO_NET_OFFLINE'] = 'true'
        result, _ = self.run_make('check-m4-perf')
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn('2 passed; 0 failed; 0 ignored;', result.stdout)
        source.write_text(semantic)
        result, _ = self.run_make('check-m4-perf')
        self.failed(result)
        self.assertIn('m4_static_track_matches_pure_actix', result.stderr)

    def prepare_cargo_fixture(self, *additional_scripts):
        scripts = self.directory / 'scripts'
        scripts.mkdir()
        for source in ('require_libtest_cases.py', *additional_scripts):
            shutil.copyfile(ROOT / 'scripts' / source, scripts / source)
        for name, program in [('python3', sys.executable), ('cargo', shutil.which('cargo'))]:
            self.assertIsNotNone(program)
            (self.bin / name).unlink()
            (self.bin / name).symlink_to(program)

        (self.directory / 'Cargo.toml').write_text(
            '[package]\nname="parrot"\nversion="0.1.0"\nedition="2021"\n'
        )
        tests = self.directory / 'tests'
        tests.mkdir()
        return tests

    def test_cpp_gates_require_named_cases_and_a_working_network(self):
        source = self.prepare_cargo_fixture() / 'test_cpp_interop.rs'
        self.environment['PARROT_ALLOW_NETWORK_TEST_SKIP'] = '1'
        self.environment['CARGO_NET_OFFLINE'] = 'true'
        for target, case, settings in [
            ('check-cpp-large-frames', 'cpp_large_ask', {'PL_CPP_LARGE_SOAK': '1'}),
            ('check-cpp-perf', 'cpp_interop_ask', {'PL_CPP_MIN_QPS': '20000', 'PL_CPP_MAX_DECODE_MS': '300'}),
        ]:
            with self.subTest(target=target):
                source.write_text('#[test] fn unrelated() {}')
                subprocess.run([self.bin / 'cargo', 'generate-lockfile', '--offline'],
                               cwd=self.directory, env=self.environment, check=True)
                result, _ = self.run_make(target)
                self.failed(result)
                self.assertIn('running 0 tests', result.stdout)

                settings['PARROT_ALLOW_NETWORK_TEST_SKIP'] = '0'
                checks = [f'assert_eq!(std::env::var("{k}").unwrap(), "{v}");' for k, v in settings.items()]
                source.write_text(f'#[test] fn {case}() {{' + '\n'.join(checks) + '}')
                result, _ = self.run_make(target)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertIn('    ' + case + '\n', result.stdout)

                source.write_text(f'#[test] fn {case}() {{ panic!("C++ workload failed"); }}')
                result, _ = self.run_make(target)
                self.failed(result)
                self.assertIn('C++ workload failed', result.stdout)

    def test_ray_mtls_requires_both_parent_results(self):
        source = self.prepare_cargo_fixture() / 'ray_gateway_mtls.rs'
        (self.directory / 'Cargo.toml').write_text(
            '[package]\nname="parrot-remote"\nversion="0.1.0"\nedition="2021"\n'
        )
        cases = ('listener_enforces_identity_actor_and_admin_permissions',
                 'registration_and_hints_bind_each_dial_to_its_peer')
        extra = '#[test] #[ignore] fn extra() { println!("successes:\\n    ' + '\\n    '.join(cases) + '"); }'
        source.write_text(extra)
        self.environment['CARGO_NET_OFFLINE'] = 'true'
        subprocess.run([self.bin / 'cargo', 'generate-lockfile', '--offline'],
                       cwd=self.directory, env=self.environment, check=True)
        for missing in cases:
            with self.subTest(missing=missing):
                source.write_text(extra + ''.join(f'#[test] #[ignore] fn {case}() {{}}'
                                                   for case in cases if case != missing))
                result, _ = self.run_make('test-ray-mtls')
                self.failed(result)
                self.assertIn('Missing required libtest cases: ' + missing, result.stderr)
        source.write_text(extra + ''.join(f'#[test] #[ignore] fn {case}() {{}}' for case in cases))
        result, _ = self.run_make('test-ray-mtls')
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn('3 passed; 0 failed', result.stdout)

    def test_erlang_cpp_delivery_requires_the_callback_case(self):
        tests = self.prepare_cargo_fixture()
        callback = tests / 'test_lite_interop.rs'
        callback.write_text('#[test] fn unrelated() {}')
        with (self.directory / 'Cargo.toml').open('a') as manifest:
            manifest.write('[workspace]\nmembers=["cpp-tls"]\n')
        tls = self.directory / 'cpp-tls'
        (tls / 'src').mkdir(parents=True)
        (tls / 'src/lib.rs').touch()
        (tls / 'Cargo.toml').write_text('[package]\nname="parrot-cpp-tls"\nversion="0.1.0"\nedition="2021"\n')
        subprocess.run([self.bin / 'cargo', 'generate-lockfile', '--offline'],
                       cwd=self.directory, env=self.environment, check=True)
        # The recipe still runs Cargo and libtest. Language fixture compilation
        # is covered by the Linux integration run.
        args = ('CXX=true', 'test-erl-cpp-delivery')
        result, _ = self.run_make(*args)
        self.failed(result)
        self.assertIn('running 0 tests', result.stdout)

        callback.write_text('mod erlang_cpp_delivery { #[test] #[ignore] fn sender_to_callback() {} }')
        result, _ = self.run_make(*args)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn('    erlang_cpp_delivery::sender_to_callback', result.stdout)

    def test_gateway_targets_require_the_missing_parent_case(self):
        self.prepare_cargo_fixture()
        # The unrelated case prints the missing name. Only the parent libtest
        # success list can establish which cases actually ran.
        suites = [
            ('parrot-node', 'jvm_gateway_admin', 'test-jvm-gateway',
             'jvm_gateway_admin_v2_full_chain', 'mtls::full_frames::full_frames_reach_deployed_component'),
            ('parrot-remote', 'jvm_causal_context', 'test-jvm-causal',
             'rust_sender_observes_actual_jvm_handler_children_and_retirement',
             'receiver_exit::independent_receiver_exit_reconciles_commits_replies_and_export'),
            ('parrot-remote', 'erlang_gateway_mtls', 'test-erl-mtls',
             'credential_purpose_matches_the_enabled_directions', 'completion::rust_waits_for_deployed_erlang_handler'),
        ]
        (self.directory / 'Cargo.toml').write_text('[workspace]\nmembers=["parrot-node","parrot-remote"]\nresolver="2"\n')
        for package in ('parrot-node', 'parrot-remote'):
            root = self.directory / package
            (root / 'tests').mkdir(parents=True)
            (root / 'Cargo.toml').write_text(f'[package]\nname="{package}"\nversion="0.1.0"\nedition="2021"\n')
        for package, suite, _, regular, missing in suites:
            (self.directory / package / 'tests' / (suite + '.rs')).write_text(
                f'#[test] fn {regular}() {{}}\n'
                f'#[test] #[ignore] fn unrelated() {{ println!("successes:\\n    {missing}"); }}\n'
            )
        subprocess.run([self.bin / 'cargo', 'generate-lockfile', '--offline'],
                       cwd=self.directory, env=self.environment, check=True)
        classpath = self.directory / 'interop/jvm/target/cp.txt'
        classpath.parent.mkdir()
        classpath.touch()
        for _, _, target, regular, missing in suites:
            with self.subTest(target=target):
                result, _ = self.run_make(target)
                self.failed(result)
                self.assertIn('test result: ok. 2 passed', result.stdout)
                error = next(line for line in result.stderr.splitlines() if 'Missing required libtest cases:' in line)
                self.assertIn(missing, error)
                self.assertNotIn(regular, error)

    def test_interop_delivery_requires_actual_parent_results(self):
        tests = self.prepare_cargo_fixture('run_durable_interop.sh')
        sender = tests / 'test_lite_interop.rs'
        sender.write_text('#[test] fn unrelated() {}')
        outbox = tests / 'test_cpp_outbox.rs'
        first = 'python_inbox_keeps_business_state_and_sequence_after_lost_receipt'
        second = 'python_inbox_replays_admitted_transaction_before_open_returns'
        partial = ('#[test] fn python_outbox_replays_after_both_processes_exit() {}\n'
                   f'mod cpp_inbox {{ #[test] fn {first}() {{ println!("    cpp_inbox::{second}"); }}')
        outbox.write_text(partial + '}')
        subprocess.run([self.bin / 'cargo', 'generate-lockfile', '--offline'],
                       cwd=self.directory, env=self.environment, check=True)
        self.environment['CARGO_NET_OFFLINE'] = 'true'
        result, _ = self.run_make('test-python-delivery')
        self.failed(result)
        self.assertIn('running 0 tests', result.stdout)

        sender.write_text('mod python_delivery { #[test] #[ignore] '
                          'fn python_sender_waits_for_rust_handler() {} }')
        result, _ = self.run_make('test-python-delivery')
        self.failed(result)
        self.assertIn('Missing required libtest cases: cpp_inbox::' + second, result.stderr)

        outbox.write_text(partial + f' #[test] fn {second}() {{}} }}')
        result, _ = self.run_make('test-python-delivery')
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        sender.write_text(sender.read_text().replace('() {}', '() { panic!("delivery failed"); }'))
        result, _ = self.run_make('test-python-delivery')
        self.failed(result)
        self.assertIn('delivery failed', result.stdout)

    def test_named_gate_requires_each_summary_to_have_its_own_case_list(self):
        def report(*cases):
            return ('successes:\n' + ''.join(f'    {name}\n' for name in cases)
                    + f'\ntest result: ok. {len(cases)} passed; 0 failed; 0 ignored; '
                    + '0 measured; 3 filtered out; finished in 0.01s\n')

        child = report('child')
        parent = report('parent')
        for log, names, accepted in [
            (child + parent, ['--exact', 'parent'], True),
            (child + parent, ['child'], False),
            (child + parent.splitlines(keepends=True)[-1], ['child'], False),
            (child + '\nrunning 1 test\n', ['child'], False),
            (report('parent', 'other'), ['--exact', 'parent'], False),
            (report('parent', 'other'), ['parent'], True),
            (report('parent', 'parent'), ['--exact', 'parent'], False),
            (report('other'), ['--exact', 'parent'], False),
        ]:
            with self.subTest(log=log, names=names):
                result = subprocess.run([sys.executable, ROOT / 'scripts/require_libtest_cases.py', *names],
                                        input=log, text=True, capture_output=True)
                self.assertEqual(result.returncode == 0, accepted, result.stderr)
                self.assertEqual(result.stdout, log)

    def test_full_stress_preserves_requested_crate_and_feature_scope(self):
        self.performance_failure('no-performance-failure')
        result, events = self.run_make('test-full', 'CRATE=parrot', 'FEATURE=parrot_envelope_legacy')
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        stress = [shlex.split(e[len('cargo:'):]) for e in events
                  if e.startswith('cargo:test ') and '--release' in e and '--tests' in e]
        self.assertEqual(len(stress), 1, events)
        args = stress[0]
        self.assertEqual(args[args.index('-p') + 1], 'parrot')
        self.assertIn('--features', args)
        self.assertEqual(args[args.index('--features') + 1], 'parrot_envelope_legacy')

    def test_full_for_another_crate_runs_its_own_release_tests(self):
        self.performance_failure('no-performance-failure')
        result, events = self.run_make('test-full', 'CRATE=parrot-api')
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        release = [shlex.split(line[len('cargo:'):]) for line in events
                   if line.startswith('cargo:test ') and '--release' in line]
        self.assertTrue(release, events)
        self.assertTrue(any('--tests' in args for args in release), events)
        for args in release:
            self.assertEqual(args[args.index('-p') + 1], 'parrot-api')

    def test_thread_gates_require_execution_after_successful_discovery(self):
        tests = self.prepare_cargo_fixture()
        a1 = 'a1_dedicated_thread_isolation'
        a5 = 'a5_herd_spawn_throughput_thread'
        stretch = a5 + '_stretch'
        (tests / 'test_thread_advantages.rs').write_text(
            '#[test] fn ordinary_case() {}\n' +
            ''.join(f'#[test] #[ignore] fn {case}() {{}}\n' for case in (a1, a5, stretch))
        )
        subprocess.run([self.bin / 'cargo', 'generate-lockfile', '--offline'],
                       cwd=self.directory, env=self.environment, check=True)
        # A real libtest lists all names. The target runner can filter execution
        # independently, producing a genuine success summary with missing cases.
        runner = self.bin / 'filter-runner'
        runner.write_text('#!/bin/sh\nfor arg in "$@"; do\n'
                          '    if [ "$arg" = --list ]; then exec "$@"; fi\ndone\n'
                          'exec "$@" --skip "$PARROT_TEST_SKIP"\n')
        runner.chmod(0o755)
        version = subprocess.check_output(['rustc', '-vV'], text=True, cwd=self.directory)
        host = next(line.split()[1] for line in version.splitlines() if line.startswith('host:'))
        self.environment['CARGO_TARGET_' + host.upper().replace('-', '_') + '_RUNNER'] = str(runner)
        for target, cases in [('check-thread-perf', (a1, a5)), ('check-a5-perf', (a5,)),
                              ('check-a5-stretch', (stretch,))]:
            for skipped in ('absent_case', *cases):
                with self.subTest(target=target, skipped=skipped):
                    self.environment['PARROT_TEST_SKIP'] = skipped
                    result, _ = self.run_make(target)
                    self.assertIn('test result: ok.', result.stdout)
                    self.assertEqual(result.returncode == 0, skipped == 'absent_case',
                                     result.stdout + result.stderr)

    def test_named_a5_gates_reject_an_empty_test_selection(self):
        for target in ['check-a5-perf', 'check-a5-stretch', 'check-thread-perf']:
            with self.subTest(target=target):
                self.events.unlink(missing_ok=True)
                self.performance_failure('no-performance-failure')
                self.environment['PARROT_PERF_NO_TESTS'] = '1'
                result, events = self.run_make(target)
                self.failed(result)
                self.assertIn('ERROR: expected exactly one', result.stdout)
                cargo = [e for e in events if e.startswith('cargo:test ')]
                self.assertEqual(len(cargo), 1, events)
                self.assertIn('--list', cargo[0])


if __name__ == "__main__":
    unittest.main()
