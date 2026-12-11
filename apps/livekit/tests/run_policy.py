"""Exercise the managed subscription policy with one SFU and one publication."""
# SPDX-License-Identifier: AGPL-3.0-only
import argparse
import asyncio
from functools import partial
import json
from pathlib import Path
import signal
import sys

from livekit import api, rtc
from parrot_protocol import wire
from run_discovery import child, line
from run_media import ROOT, color_probe, exchange, require, run, subscription
from run_recovery import signal_child


async def no_subscription(arrivals):
    try:
        await asyncio.wait_for(arrivals.get(), 1)
    except asyncio.TimeoutError:
        return
    raise AssertionError('viewer received a subscription without a policy grant')


async def scenario(gateway, room, publisher, viewer, client, env, *, root, directory):
    arrivals = asyncio.Queue()
    viewer.on('track_subscribed', lambda track, pub, peer: arrivals.put_nowait((track, pub.sid, peer.identity)))
    source = rtc.VideoSource(160, 120)
    camera = rtc.LocalVideoTrack.create_video_track('camera', source)
    publication = await publisher.local_participant.publish_track(camera, rtc.TrackPublishOptions(
        source=rtc.TrackSource.SOURCE_CAMERA, simulcast=False))
    source_realm, target_realm = 'media/cn-1', 'quant/eu-1'
    target = f'parrot://{target_realm}/media/track/{room}/{publication.sid}'
    results = {}
    for name, routes in [('cross-realm', {}), ('granted', {target: [source_realm]})]:
        config = root/f'{name}.json'
        config.write_text(json.dumps(dict(source_realm=source_realm, target_realm=target_realm,
                                         acl=dict(routes=routes))))
        cmd = [sys.executable, str(ROOT/'apps/livekit/track_bridge.py'), '--room', room,
               '--publisher', 'camera', '--subscriber', 'viewer', '--directory', directory,
               '--gateway-port', str(gateway), '--subscription-policy', str(config)]
        async with child(cmd, env, root/f'{name}-bridge.log') as bridge:
            port = int((await line(bridge)).removeprefix('TRACK_DIRECTORY_PORT='))
            async with child([directory, 'watch', room, str(port)], env, root/f'{name}-watch.log') as watch:
                require(json.loads(await line(watch)) == {'watching':room}, 'room watch failed')
                event = json.loads(await line(watch))
                require(event['published'], 'missing track registration')
                path = event['path']
                if name == 'cross-realm':
                    participant = await client.room.get_participant(api.RoomParticipantIdentity(room=room, identity='viewer'))
                    require(participant.permission.can_subscribe, 'SFU must permit the negative policy case')
                    results['cross_realm'] = await subscription(port, 201, path, 1)
                    require(results['cross_realm'] == 'denied', 'expected cross-realm denial')
                    await no_subscription(arrivals)
                else:
                    host = Path(directory).resolve().with_name('livekit-room-host')
                    signal_child(bridge, host, signal.SIGSTOP)
                    try:
                        ask = wire.Frame(wire.FT_ASK, 202, path, 'bin:livekit/SetSubscribed',
                                         wire.with_reply_to_prefix('/reply', b'\x01'))
                        frame = await asyncio.wait_for(exchange(port, ask), 15)
                        require(frame.ft == wire.FT_REPLY_ERR, 'missing error for unavailable policy')
                        results['unavailable_error'] = wire.decode_err_payload(frame.payload)[0]
                        await no_subscription(arrivals)
                    finally:
                        signal_child(bridge, host, signal.SIGCONT)
                    results['grant'] = await subscription(port, 203, path, 1)
                    require(results['grant'] == 'accepted', 'expected explicit route grant')
                    track, sid, peer = await asyncio.wait_for(arrivals.get(), 10)
                    require((sid, peer) == (publication.sid, 'camera'), 'wrong publication')
                    async with color_probe(source, track) as (observe, _):
                        results['rgb'] = await asyncio.wait_for(observe(1), 12)
                    require(await subscription(port, 204, path, 0) == 'accepted', 'unsubscribe failed')
                    await client.room.update_participant(api.UpdateParticipantRequest(room=room, identity='viewer',
                        permission=api.ParticipantPermission(can_subscribe=False)))
                    results['sfu_revoked'] = await subscription(port, 205, path, 1)
                    require(results['sfu_revoked'] == 'denied', 'expected denial after SFU revocation')
                    await no_subscription(arrivals)
        require(bridge.returncode == 0, 'bridge shutdown failed')
    return dict(passed=True, room=room, sid=publication.sid, target=target, **results)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--server', required=True)
    parser.add_argument('--directory', required=True)
    parser.add_argument('--output', required=True, type=Path)
    args = parser.parse_args()
    args.output.mkdir(parents=True, exist_ok=False)
    test = partial(scenario, directory=args.directory, root=args.output)
    result = asyncio.run(asyncio.wait_for(run(args.server, args.output, test), 180))
    (args.output/'result.json').write_text(json.dumps(result, indent=2) + '\n')
