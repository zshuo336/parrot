"""Create isolated network namespaces for the Linux LiveKit packet-path regression."""
# SPDX-License-Identifier: AGPL-3.0-only
import argparse
from contextlib import ExitStack
import json
from pathlib import Path
import secrets
import subprocess
import tempfile


def docker(*args):
    return subprocess.check_output(['docker', *args], text=True).strip()


def run(image, bins, output):
    networks = dict(viewer=['west', 'media'], first=['west', 'transit'], second=['transit', 'east'],
                    room=['east', 'media'], camera=['media'], sfu=['media'])
    prefix = 'parrot-path-' + secrets.token_hex(5) + '-'
    mounts, addresses = [], {}
    with ExitStack() as cleanup:
        for network in ('west', 'transit', 'east', 'media'):
            net = docker('network', 'create', '--internal', prefix+network)
            cleanup.callback(docker, 'network', 'rm', net)
        for role, links in networks.items():
            node = docker('run', '-d', '--name', prefix+role, '--network', prefix+links[0],
                          '--entrypoint', 'sleep', image, 'infinity')
            cleanup.callback(docker, 'rm', '-f', node)
            for link in links[1:]:
                docker('network', 'connect', prefix+link, node)
            info, = json.loads(docker('inspect', node))
            pid = info['State']['Pid']
            mounts.extend(['--mount', f'type=bind,src=/proc/{pid}/ns/net,dst=/netns/{role},readonly'])
            addresses[role] = {n: info['NetworkSettings']['Networks'][prefix+n]['IPAddress'] for n in links}
        root = Path(__file__).resolve().parents[3]
        output.mkdir(parents=True, exist_ok=False)
        print(f'LiveKit network results: {output}', flush=True)
        name = prefix+'test'
        try:
            subprocess.run(['docker', 'run', '--rm', '--name', name, '--network', 'container:'+prefix+'room',
                            '--cap-add', 'SYS_ADMIN', '--shm-size', '512m', *mounts,
                            '-v', f'{root}:/repo:ro', '-v', f'{bins}:/binaries:ro', '-v', f'{output}:/results',
                            '-w', '/repo', '--entrypoint', 'python3', image,
                            'apps/livekit/tests/run_paths.py', json.dumps(addresses)], check=True, timeout=240)
        finally:
            subprocess.run(['docker', 'rm', '-f', name], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--image', required=True)
    parser.add_argument('--bin-dir', type=Path, required=True)
    parser.add_argument('--output', type=Path)
    args = parser.parse_args()
    bins = args.bin_dir.resolve(strict=True)
    for name in ('livekit-directory', 'livekit-room-host'):
        (bins/name).resolve(strict=True)
    run(args.image, bins, args.output.resolve() if args.output else Path(tempfile.mkdtemp())/'paths')
