#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""Exercise the public test filter options of the single-threaded Raft harness."""
import argparse
import re
import subprocess


def check(command):
    def listed(*args):
        output = subprocess.check_output([*command, '--list', *args], text=True)
        entries = [line[:-6] for line in output.splitlines() if line.endswith(': test')]
        summary = re.search(r'^(\d+) tests?, 0 benchmarks?$', output, re.MULTILINE)
        if not summary or len(set(entries)) != len(entries) or len(entries) != int(summary[1]):
            raise ValueError(f'incomplete or duplicate case list for {args}')
        return set(entries)

    all_cases = listed()
    vote = 'fork_during_vote'
    append = 'fork_during_append'
    expected_forks = {'fresh_open', 'recovery_open', 'idle_tick', 'election_tick',
                      'vote', 'append', 'read_probe', 'snapshot_installation'}
    missing = {'fork_during_' + name for name in expected_forks} - all_cases
    if missing:
        raise ValueError(f'full list is missing fork cases: {sorted(missing)}')
    for options, expected in [
        (['--exact', '--skip', 'fork_during'], all_cases),
        (['--exact', '--skip=' + vote], all_cases - {vote}),
        (['--exact', vote, append, '--skip', append], {vote}),
        (['--skip', 'fork_during'], {case for case in all_cases if 'fork_during' not in case}),
    ]:
        actual = listed(*options)
        if actual != expected:
            raise ValueError(f'{options}: expected {sorted(expected)}, got {sorted(actual)}')
    for options in [('--ignored', '--include-ignored'), ('--include-ignored', '--ignored')]:
        result = subprocess.run([*command, '--list', *options], text=True, capture_output=True)
        if result.returncode == 0 or 'mutually exclusive' not in result.stderr:
            raise ValueError(f'{options}: expected conflicting ignore modes to be rejected')
    print(f'{len(all_cases)} Raft fork cases; all six filter checks passed')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--binary', help='run an already built Raft fork test executable')
    args = parser.parse_args()
    check([args.binary] if args.binary else [
        'cargo', 'test', '--locked', '-p', 'parrot-remote', '--features', 'mem',
        '--test', 'raft_callback_fork', '--',
    ])
