"""Verify certificate-bound subscription through two independent Parrot relays."""
# SPDX-License-Identifier: AGPL-3.0-only
import argparse
import asyncio
from contextlib import AsyncExitStack
from functools import partial
import json
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory

from livekit import rtc
from run_discovery import child, line
from run_media import ROOT, color_probe, require, run
from run_policy import no_subscription


def identities(keys, binds=None):
    def openssl(*args):
        subprocess.run(['openssl', *args], cwd=keys, check=True, capture_output=True)

    new_key = ['-newkey', 'ec', '-pkeyopt', 'ec_paramgen_curve:P-256', '-nodes']
    openssl('req', '-x509', '-new', *new_key, '-days', '1', '-subj', '/CN=Test CA',
            '-addext', 'basicConstraints=critical,CA:TRUE', '-keyout', 'ca.key', '-out', 'ca.pem')
    clients = ['viewer.test', 'guest.test']
    configs = {}
    for node, grants, relays in [('room.test', clients[:1], ['second.test']),
                                  ('second.test', clients, ['first.test']),
                                  ('first.test', clients, []), *((c, [], []) for c in clients)]:
        openssl('req', '-new', *new_key, '-keyout', node+'.key', '-out', 'leaf.csr', '-subj', '/CN='+node)
        (keys/'extensions').write_text(f'subjectAltName=DNS:{node}\nbasicConstraints=CA:FALSE\n'
                                       'extendedKeyUsage=clientAuth,serverAuth\nkeyUsage=digitalSignature\n')
        openssl('x509', '-req', '-in', 'leaf.csr', '-CA', 'ca.pem', '-CAkey', 'ca.key',
                '-CAcreateserial', '-days', '1', '-extfile', 'extensions', '-out', node+'.pem')
        quote = json.dumps
        config = keys/(node+'.toml')
        bind = (binds or {}).get(node, '127.0.0.1:0')
        config.write_text(f'[remote.node]\nnode_id = "{node}"\nbind = "{bind}"\n'
                          f'[remote.security]\nmode = "mtls"\ncert_path = {quote(str(keys/(node+".pem")))}\n'
                          f'key_path = {quote(str(keys/(node+".key")))}\nca_path = {quote(str(keys/"ca.pem"))}\n'
                          f'actor_relays = {quote(relays)}\n[remote.security.actor_acl]\n'
                          f'"/user/livekit-subscription" = {quote(grants)}\n')
        configs[node] = config
    return configs


async def scenario(gateway, room, publisher, viewer, _client, env, *, root, directory, configs):
    arrivals = asyncio.Queue()
    viewer.on('track_subscribed', lambda track, pub, peer: arrivals.put_nowait((track, pub.sid, peer.identity)))
    source = rtc.VideoSource(160, 120)
    camera = rtc.LocalVideoTrack.create_video_track('camera', source)
    publication = await publisher.local_participant.publish_track(camera, rtc.TrackPublishOptions(
        source=rtc.TrackSource.SOURCE_CAMERA, simulcast=False))
    sid = publication.sid
    target = f'parrot://quant/eu-1/media/track/{room}/{sid}'
    policy = root/'policy.json'
    policy.write_text(json.dumps(dict(source_realm='media/cn-1', target_realm='quant/eu-1',
                                      acl=dict(routes={target: ['media/cn-1']}))))
    bridge_command = [sys.executable, str(ROOT/'apps/livekit/track_bridge.py'), '--room', room,
                      '--publisher', 'camera', '--subscriber', 'viewer', '--directory', directory,
                      '--gateway-port', str(gateway), '--subscription-policy', str(policy),
                      '--federation-config', configs['room.test']]
    receipts, counts = [], {}
    async with AsyncExitStack() as stack:
        async def start(command, label):
            return await stack.enter_async_context(child(command, env, root/(label+'.log')))

        bridge = await start(bridge_command, 'bridge')
        port = int((await line(bridge)).removeprefix('TRACK_DIRECTORY_PORT='))
        entrance = int((await line(bridge)).removeprefix('TRACK_FEDERATION_PORT='))
        watch = await start([directory, 'watch', room, str(port), sid], 'watch')
        require(json.loads(await line(watch)) == {'watching': room}, 'watch failed')
        event = json.loads(await line(watch))
        require(event['published'], 'missing SID registration')
        relays = []
        next_node, next_port = 'room.test', entrance
        for node in ('second.test', 'first.test'):
            relay = await start([directory, 'relay', configs[node], next_node, f'127.0.0.1:{next_port}'], node)
            ready = json.loads(await line(relay))
            require(ready['next'] == next_node, 'incorrect relay peer')
            relays.append((node, next_node, relay))
            next_node, next_port = node, ready['port']

        async def request(node, subscribe, expected):
            cmd = [directory, 'subscribe', configs[node], next_node, f'127.0.0.1:{next_port}',
                   sid, str(subscribe).lower()]
            proc = await start(cmd, 'request-'+str(len(receipts)))
            stdout, _ = await asyncio.wait_for(proc.communicate(), 25)
            if expected == 'forbidden':
                error = (root/('request-'+str(len(receipts))+'.log')).read_text()
                require(proc.returncode != 0 and 'forbidden: actor access denied' in error,
                        f'expected actor ACL refusal, got {error}')
            else:
                require(proc.returncode == 0 and json.loads(stdout) == {'subscription': expected},
                        f'wrong subscription receipt for {node}: {stdout!r}')
            receipts.append(dict(node=node, subscribe=subscribe, result=expected))

        await request('guest.test', True, 'forbidden')
        await no_subscription(arrivals)
        await request('viewer.test', True, 'accepted')
        track, received_sid, peer = await asyncio.wait_for(arrivals.get(), 10)
        require((received_sid, peer) == (sid, 'camera'), 'viewer received wrong publication')
        async with color_probe(source, track) as (observe, sent):
            rgb = await asyncio.wait_for(observe(1), 12)
            await request('viewer.test', False, 'accepted')
            try:
                await asyncio.wait_for(observe(2), 2)
            except asyncio.TimeoutError:
                require(sent[2] >= 15, 'publisher stopped before unsubscribe observation')
            else:
                raise AssertionError('received blue after unsubscribe')
        await publisher.local_participant.unpublish_track(sid)
        require(json.loads(await line(watch)) == dict(published=False, path=event['path']), 'missing withdrawal')
        await request('viewer.test', True, 'track-unavailable')
        await request('viewer.test', False, 'track-unavailable')
        for node, peer, relay in reversed(relays):
            relay.terminate()
            final = json.loads(await line(relay))
            require(final == dict(next=peer, relayed_asks=len(receipts)), f'missing forwarded ASK: {final}')
            require(await relay.wait() == 0, 'relay shutdown failed')
            counts[node] = final
    require(bridge.returncode == 0, 'bridge shutdown failed')
    return dict(passed=True, room=room, sid=sid, requests=receipts, relays=counts,
                decoded_rgb=rgb, sent_after_unsubscribe=sent[2], decoded_blue=False)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--server', required=True)
    parser.add_argument('--directory', required=True)
    parser.add_argument('--output', required=True, type=Path)
    args = parser.parse_args()
    args.output.mkdir(parents=True, exist_ok=False)
    with TemporaryDirectory() as temporary:
        configs = identities(Path(temporary))
        test = partial(scenario, root=args.output, directory=args.directory, configs=configs)
        result = asyncio.run(asyncio.wait_for(run(args.server, args.output, test), 180))
    (args.output/'result.json').write_text(json.dumps(result, indent=2) + '\n')
