"""Measure the three control hops and the independent LiveKit media path."""
# SPDX-License-Identifier: AGPL-3.0-only
import asyncio
from contextlib import AsyncExitStack
import hashlib
import json
import os
from pathlib import Path
import secrets
import signal
import subprocess
import sys
import time
from tempfile import TemporaryDirectory

sys.path.insert(0, str(Path(__file__).resolve().parents[3]/'interop/python'))
from livekit import api
from run_discovery import line
from run_federation import identities
from run_media import ROOT, ray_gateway, require

RESULTS = Path('/results')
DIRECTORY = '/binaries/livekit-directory'


async def stop(process):
    if process.returncode is None:
        process.terminate()
        try:
            await asyncio.wait_for(process.wait(), 10)
        except asyncio.TimeoutError:
            process.kill()
            await process.wait()
            raise


async def send(process, value):
    process.stdin.write((value+'\n').encode())
    await process.stdin.drain()


def packets(role, expression, *, since=None):
    result = subprocess.run(['tcpdump', '-Z', 'root', '-tt', '-nn', '-q', '-r', str(RESULTS/(role+'.pcap')), expression],
                            capture_output=True, check=True)
    return sum(1 for line in result.stdout.splitlines() if since is None or float(line.split()[0]) >= since)


def analyze(addresses, ports, ssrcs, relays_stopped):
    links = []
    for src, dst, net in [('viewer','first','west'), ('first','second','transit'), ('second','room','east')]:
        flow = f'tcp and src host {addresses[src][net]} and dst host {addresses[dst][net]} and dst port {ports[dst]}'
        # The first TCP payload byte is the outer TLS record content type.
        data = flow + ' and tcp[((tcp[12] & 0xf0) >> 2)] = 23'
        counts = {end: packets(end, data) for end in (src, dst)}
        require(min(counts.values()) > 0, f'missing TLS traffic on {src} -> {dst}: {counts}')
        links.append(dict(source=src, target=dst, tls_data_packets=counts))
    media = []
    for src, dst, ssrc in [('camera','sfu',ssrcs['camera']), ('sfu','viewer',ssrcs['viewer'])]:
        rtp = f'udp and port 7882 and udp[8] & 0xc0 = 0x80 and udp[16:4] = {ssrc}'
        flow = rtp + f' and src host {addresses[src]["media"]} and dst host {addresses[dst]["media"]}'
        counts = {end: packets(end, flow) for end in (src, dst)}
        require(min(counts.values()) >= 20, f'missing video SSRC {ssrc} on {src} -> {dst}: {counts}')
        after = {end: packets(end, flow, since=relays_stopped) for end in (src, dst)}
        require(all(after[e] >= 8 and counts[e] - after[e] >= 8 for e in after),
                f'insufficient media on either side of relay shutdown: {counts}, {after}')
        media.append(dict(source=src, target=dst, ssrc=ssrc, packets=counts, after_shutdown=after))
    # Inspect all UDP between fixture addresses, including unexpected ports or SSRCs.
    relay_udp = {role: packets(role, 'udp') for role in ('first','second','room')}
    require(not any(relay_udp.values()), f'UDP crossed actor path: {relay_udp}')
    return dict(links=links, media=media, actor_udp=relay_udp)


async def run(addresses, keys):
    nodes = {r: os.stat('/netns/'+r).st_ino for r in addresses}
    require(len(set(nodes.values())) == 6, 'roles share a network namespace')
    room = 'paths-'+secrets.token_hex(6)
    url = 'http://'+addresses['sfu']['media']+':7880'
    env = dict(os.environ, LIVEKIT_URL=url, LIVEKIT_API_KEY='paths', LIVEKIT_API_SECRET=secrets.token_hex(32),
               RAY_USAGE_STATS_ENABLED='0', RAY_ADDRESS='local', PYTHONUNBUFFERED='1',
               PYTHONPATH=str(ROOT/'interop/python')+os.pathsep+os.environ.get('PYTHONPATH',''))
    endpoints = {n+'.test': addresses[n][net]+':0' for n, net in [('first','west'),('second','transit'),('room','east')]}
    configs = identities(keys, endpoints)
    sfu_config = keys/'livekit.yaml'
    sfu_config.write_text(json.dumps(dict(port=7880, rtc=dict(node_ip=addresses['sfu']['media'],
        use_external_ip=False, udp_port=7882, tcp_port=7881), keys={'paths':env['LIVEKIT_API_SECRET']})))
    async with AsyncExitStack() as stack:
        async def start(role, label, cmd, extra=None):
            errors = stack.enter_context((RESULTS/(label+'.log')).open('x'))
            process = await asyncio.create_subprocess_exec('nsenter', '--net=/netns/'+role, '--', *cmd,
                env={**env, **(extra or {})}, stdin=asyncio.subprocess.PIPE,
                stdout=asyncio.subprocess.PIPE, stderr=errors)
            stack.push_async_callback(stop, process)
            return process

        captures = {}
        ips = sorted(ip for role in addresses.values() for ip in role.values())
        sources = ' or '.join('src host '+ip for ip in ips)
        destinations = ' or '.join('dst host '+ip for ip in ips)
        capture_filter = f'ip and ({sources}) and ({destinations}) and not tcp port 7880'
        for role in addresses:
            # Exclude RoomService/WS credentials and the local trusted gateway.
            capture = await start(role, 'capture-'+role, ['tcpdump', '-p', '-i','any','-s','112','-U','-Z','root',
                '-w',str(RESULTS/(role+'.pcap')), capture_filter])
            async with asyncio.timeout(5):
                while 'listening on' not in (RESULTS/('capture-'+role+'.log')).read_text():
                    require(capture.returncode is None, f'{role} capture failed to start')
                    await asyncio.sleep(.05)
            captures[role] = capture
        sfu = await start('sfu', 'sfu', ['livekit-server', '--config', str(sfu_config)])
        client = await stack.enter_async_context(api.LiveKitAPI(url, 'paths', env['LIVEKIT_API_SECRET']))
        async with asyncio.timeout(12):
            while True:
                require(sfu.returncode is None, 'SFU startup failed')
                try:
                    await client.room.create_room(api.CreateRoomRequest(name=room))
                    break
                except OSError:
                    await asyncio.sleep(.1)
        stack.push_async_callback(client.room.delete_room, api.DeleteRoomRequest(room=room))
        gateway = await stack.enter_async_context(ray_gateway(RESULTS/'gateway.log', env))
        peers = {}
        for role in ('camera','viewer'):
            token = api.AccessToken('paths', env['LIVEKIT_API_SECRET']).with_identity(role).with_grants(
                api.VideoGrants(room_join=True, room=room, can_publish=role=='camera', can_subscribe=role=='viewer'))
            peers[role] = await start(role, role, [sys.executable, str(Path(__file__).with_name('path_endpoint.py')), role],
                                      {'RTC_TEST_TOKEN':token.to_jwt()})
        sid = json.loads(await line(peers['camera']))['sid']
        require(json.loads(await line(peers['viewer'])) == {'ready':True}, 'viewer startup failed')
        target = f'parrot://quant/eu-1/media/track/{room}/{sid}'
        policy = keys/'policy.json'
        policy.write_text(json.dumps(dict(source_realm='media/cn-1', target_realm='quant/eu-1',
                                          acl=dict(routes={target:['media/cn-1']}))))
        bridge = await start('room', 'bridge', [sys.executable, str(ROOT/'apps/livekit/track_bridge.py'),
            '--room',room,'--publisher','camera','--subscriber','viewer','--gateway-port',str(gateway),
            '--directory',DIRECTORY,'--subscription-policy',str(policy),'--federation-config',configs['room.test']])
        local = int((await line(bridge)).removeprefix('TRACK_DIRECTORY_PORT='))
        ports = {'room':int((await line(bridge)).removeprefix('TRACK_FEDERATION_PORT='))}
        watch = await start('room', 'watch', [DIRECTORY,'watch',room,str(local),sid])
        require(json.loads(await line(watch)) == {'watching':room} and json.loads(await line(watch))['published'],
                'room did not register the exact track')
        relays = {}
        for role, next_role, net in [('second','room','east'),('first','second','transit')]:
            relay = await start(role, role, [DIRECTORY,'relay',configs[role+'.test'],next_role+'.test',
                                             f'{addresses[next_role][net]}:{ports[next_role]}'])
            ready = json.loads(await line(relay))
            require(ready['next'] == next_role+'.test', 'wrong relay destination')
            ports[role], relays[role] = ready['port'], relay
        subscribe = await start('viewer','subscribe',[DIRECTORY,'subscribe',configs['viewer.test'],'first.test',
                                f'{addresses["first"]["west"]}:{ports["first"]}',sid,'true'])
        require(json.loads(await line(subscribe)) == {'subscription':'accepted'} and await subscribe.wait() == 0,
                'subscription refused')
        observations, forwarded = [], {}
        for color in (0, 1):
            if color == 1:
                for name in ('first','second'):
                    relay = relays[name]
                    relay.terminate()
                    receipt = json.loads(await line(relay))
                    require(receipt['relayed_asks'] == 1 and await relay.wait() == 0, 'incorrect relay count or exit')
                    forwarded[name] = receipt
                relays_stopped = time.time()
            await send(peers['camera'], str(color))
            received = json.loads(await line(peers['viewer']))
            sent = json.loads(await line(peers['camera']))
            require(received['sid'] == sid and sent['color'] == color, 'wrong publication or phase')
            observations.append(dict(camera=sent,viewer=received))
        for peer in peers.values():
            await send(peer, 'end')
            require(await asyncio.wait_for(peer.wait(), 10) == 0, 'RTC peer shutdown failed')
        await stop(bridge)
        require(bridge.returncode == 0, 'bridge retirement failed')
        for role, capture in captures.items():
            capture.send_signal(signal.SIGINT)
            require(await asyncio.wait_for(capture.wait(), 5) == 0, 'capture shutdown failed')
            log = (RESULTS/('capture-'+role+'.log')).read_text().splitlines()
            require('0 packets dropped by kernel' in log, f'{role} capture lost packets')
    streams = {role: observations[0][role]['ssrc'] for role in ('camera','viewer')}
    require(all(observations[1][r]['ssrc'] == streams[r] for r in streams), 'stream changed after relay shutdown')
    paths = analyze(addresses, ports, streams, relays_stopped)
    hashes = {r: hashlib.sha256((RESULTS/(r+'.pcap')).read_bytes()).hexdigest() for r in addresses}
    return dict(passed=True, room=room, sid=sid, addresses=addresses, namespaces=nodes, ports=ports,
                forwarded=forwarded, relays_stopped=relays_stopped, observations=observations, pcap_sha256=hashes, **paths)


if __name__ == '__main__':
    with TemporaryDirectory() as temp:
        result = asyncio.run(asyncio.wait_for(run(json.loads(sys.argv[1]), Path(temp)), 150))
    (RESULTS/'result.json').write_text(json.dumps(result, indent=2)+'\n')
