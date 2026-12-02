"""Exercise eight parrot-app Linux examples from Cargo's Release artifact stream."""
# SPDX-License-Identifier: AGPL-3.0-only
from collections import Counter
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import shutil
import tempfile


def sha(path):
    with path.open('rb') as stream:
        digest = hashlib.sha256()
        for chunk in iter(lambda: stream.read(1024 * 1024), b''):
            digest.update(chunk)
        return digest.hexdigest()


def check(condition, message):
    if not condition:
        raise ValueError(message)


def verify_spans(data, expected, operation):
    counts = Counter()
    traces = set()
    ids = set()
    roots = []
    parents = []
    for line in data.splitlines():
        for resource in json.loads(line)['resourceSpans']:
            service, = [item['value']['stringValue'] for item in resource['resource']['attributes']
                        if item['key'] == 'service.name']
            for scope in resource['scopeSpans']:
                for span in scope['spans']:
                    counts[service] += 1
                    traces.add(span['traceId'])
                    ids.add(span['spanId'])
                    check(span['status']['code'] == 1, 'operation was not successful')
                    if span['name'] == operation:
                        check('parentSpanId' not in span and service == next(iter(expected)),
                              'unexpected operation root or service')
                        roots.append(span['spanId'])
                    else:
                        parents.append(span['parentSpanId'])
    check(counts == expected and len(traces) == 1 and len(ids) == 4, 'unexpected OTLP spans')
    check(len(roots) == 1 and parents == roots * 3, 'handler spans must reference the operation root')


def main(out, build_record, native_dir):
    out.mkdir(exist_ok=False)
    src = Path(__file__).resolve().parents[1]
    targets = {}
    for line in build_record.open():
        row = json.loads(line)
        if row.get('reason') == 'compiler-artifact' and row['target']['kind'] == ['example']:
            name = row['target']['name']
            path = Path(row['executable'])
            check(Path(row['target']['src_path']) == src / 'crates/parrot-app/examples' / (name + '.rs')
                  and path.parent.parts[-2:] == ('release', 'examples') and path.name == name
                  and not row['profile']['test'] and row['profile']['opt_level'] != '0'
                  and name not in targets, 'unexpected Cargo Release target: ' + name)
            targets[name] = path
    hashes = {name: sha(path) for name, path in targets.items()}
    fixtures = {}
    cases = []
    env = dict(os.environ, LD_LIBRARY_PATH=subprocess.check_output(['rustc', '--print', 'target-libdir'], text=True).strip())
    with tempfile.TemporaryDirectory() as temp:
        def run(name, label, *args, refusal=None):
            proc = subprocess.run([targets[name], *args], env=env, cwd=temp, capture_output=True, timeout=45)
            stdout, stderr = (out / (label + suffix) for suffix in ['.stdout', '.stderr'])
            stdout.write_bytes(proc.stdout)
            stderr.write_bytes(proc.stderr)
            if refusal is None:
                proc.check_returncode()
            else:
                check(proc.returncode == 1 and refusal.lower() in proc.stderr.lower(),
                      f'{label}: expected refusal, got {proc.returncode}: {proc.stderr!r}')
            cases.append(dict(example=name, label=label, exit_code=proc.returncode,
                              stdout_sha256=sha(stdout), stderr_sha256=sha(stderr)))
            return proc.stdout

        for name, lib, expected in [
            ('dylib_manifest', 'hostcomp', b'hello from native manifest'),
            ('native_services', 'messagingcomp', b'hello from discovered native service'),
        ]:
            path = native_dir / ('libparrot_abi_' + lib + '.so')
            fixtures[path.name] = sha(path)
            local = Path(temp) / os.fsdecode(b'native-\xff.so')
            shutil.copyfile(path, local)
            check(run(name, name, local, '--trust-native-sha256', fixtures[path.name]).splitlines() == [expected],
                  name + ' business reply differs')
            run(name, name + '-wrong-digest', local, '--trust-native-sha256', '0' * 64, refusal=b'mismatch')
        wasm = src / 'crates/parrot-wasm/tests/fixtures/fixture-component.wasm'
        fixtures[wasm.name] = sha(wasm)
        check(fixtures[wasm.name] == '6d3140b431d842807cb9e3e0ffe34d2e1e1138af946164f3cb350202ac00788e',
              'Wasm fixture differs from the documented digest')
        local = Path(temp) / os.fsdecode(b'guest-\xff.wasm')
        shutil.copyfile(wasm, local)
        check(run('wasm_manifest', 'wasm_manifest', local, fixtures[wasm.name]).splitlines() ==
              [b'hello from manifest', b'counter=7'], 'Wasm guest reply differs')
        run('wasm_manifest', 'wasm-wrong-digest', local, '0' * 64, refusal=b'mismatch')
        for name, expected in [
            ('trace_export', {'parrot-sum-example': 4}),
            ('trace_export_http', {'parrot-http-sum-example': 4}),
            ('wire_trace', {'sum-client': 1, 'sum-service': 3}),
        ]:
            operation = '/remote-sum-operation' if name == 'wire_trace' else '/sum-operation'
            verify_spans(run(name, name), expected, operation)
        unused = Path(temp) / 'unused.jsonl'
        run('record_replay', 'extra-path', unused, 'extra', refusal=b'usage: record_replay')
        check(not unused.exists(), 'invalid invocation created a capture')
        for name in ['record_replay', 'replay_cli']:
            capture = out / (name + '.jsonl')
            if name == 'record_replay':
                output = run(name, name, capture)
                check(re.fullmatch(rb'[1-9][0-9]* frames recorded; fresh actor replies \[2, 5, 9\]; log .+\n', output),
                      'in-process replay result differs')
            else:
                run(name, 'capture', 'capture', capture)
                path = out / 'report.json'
                run(name, 'replay', 'replay', '--manifest', src / 'crates/parrot-app/examples/replay-counter.app.toml',
                    '--input', capture, '--report', path, '--target-node', 'capture-server')
                report = json.loads(path.read_bytes())
                check(report['status'] == 'succeeded' and report['replay_completed'] and report['delivered'] == 3 and
                      report['error'] is None and
                      [(r['type_key'], r['payload_hex']) for r in report['replies']] ==
                      [('bin:example.ReplayCount#v1', h) for h in ['04', '0a', '12']], 'CLI replay differs')
            check(capture.stat().st_size > 0, 'capture is empty')
    exercised = {r['example'] for r in cases}
    check(exercised | {'versioned_inbox'} == set(targets) and len(exercised) == 8,
          'app example inventory changed; review coverage')
    check(hashes == {name: sha(path) for name, path in targets.items()}, 'executable changed')
    receipt = dict(passed=True, linux_profile='release', cases=cases, executable_sha256=hashes,
                   built_only=['versioned_inbox'],
                   fixture_sha256=fixtures, cargo_artifacts_sha256=sha(build_record), runner_sha256=sha(Path(__file__)),
                   output_sha256={p.name: sha(p) for p in sorted(out.iterdir())}, verified_task_ids=[])
    (out / 'verification.json').write_text(json.dumps(receipt, indent=2) + '\n')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--artifacts', type=Path, required=True, help='cargo build --message-format=json output')
    parser.add_argument('--native-dir', type=Path, required=True, help='directory containing the two fixture libraries')
    parser.add_argument('--output', type=Path, required=True, help='new directory for logs and result')
    args = parser.parse_args()
    main(args.output.resolve(), args.artifacts.resolve(), args.native_dir.resolve())
