"""Keep the SFU, track, bridge and discovery consumer live across a Ray gateway restart."""
# SPDX-License-Identifier: AGPL-3.0-only
import argparse
import asyncio
from contextlib import AsyncExitStack
import json
from pathlib import Path
import sys

from livekit import rtc
from parrot_protocol import wire
from run_discovery import child, line
from run_media import ROOT, admin, color_probe, exchange, ray_gateway, require, room_sessions, subscription


async def retired(watcher, owner_port, path):
    try:
        event = json.loads(await line(watcher))
    except asyncio.TimeoutError as error:
        raise AssertionError('stale route still advertised after losing its Ray component') from error
    require(event == dict(path=path, published=False), f'wrong withdrawal: {event}')
    frame = wire.Frame(wire.FT_ASK, 21, path, 'bin:livekit/SetSubscribed',
                       wire.with_reply_to_prefix('/reply', b'\x00'))
    reply = await asyncio.wait_for(exchange(owner_port, frame), 5)
    require(reply.ft == wire.FT_REPLY_ERR and wire.decode_err_payload(reply.payload)[0] == 1,
            'withdrawn route did not return ActorNotFound')


async def exercise(server, directory, root):
    async with room_sessions(server, root) as (room, publisher, viewer, _client, env), AsyncExitStack() as children:
        gateways = await children.enter_async_context(AsyncExitStack())
        gateway_port = await gateways.enter_async_context(ray_gateway(root/'first-gateway.log', env))
        source = rtc.VideoSource(160, 120)
        camera = rtc.LocalVideoTrack.create_video_track('camera', source)
        publication = await publisher.local_participant.publish_track(camera, rtc.TrackPublishOptions(
            source=rtc.TrackSource.SOURCE_CAMERA, simulcast=False))
        arrivals = asyncio.Queue()
        viewer.on('track_subscribed', lambda track, pub, peer: arrivals.put_nowait((track, pub.sid, peer.identity)))
        bridge = await children.enter_async_context(child([
            sys.executable, str(ROOT/'apps/livekit/track_bridge.py'), '--directory', directory,
            '--room', room, '--publisher', 'camera', '--subscriber', 'viewer',
            '--gateway-port', str(gateway_port)], env, root/'bridge.log'))
        ready = await line(bridge)
        require(ready.startswith('TRACK_DIRECTORY_PORT='), f'bridge startup failed: {ready}')
        owner_port = int(ready.split('=')[1])
        watcher = await children.enter_async_context(child(
            [directory, 'watch', room, str(owner_port)], env, root/'watcher.log'))
        require(json.loads(await line(watcher)) == {'watching': room}, 'room watch failed')
        paths, colors = [], []
        for cycle in range(3):
            event = json.loads(await line(watcher))
            path = event['path']
            require(event['published'] and path not in paths, 'replacement reused an old address')
            paths.append(path)
            require(await subscription(owner_port, 22, path, 1) == 'accepted', 'subscription rejected')
            track, sid, peer = await asyncio.wait_for(arrivals.get(), 10)
            require((sid, peer) == (publication.sid, 'camera'), 'received another publication')
            async with color_probe(source, track) as (observe, _):
                colors.append(await asyncio.wait_for(observe(cycle % 2), 12))
            require(await subscription(owner_port, 23, path, 0) == 'accepted', 'unsubscribe rejected')
            if cycle == 0:
                await gateways.aclose()
                await retired(watcher, owner_port, path)
                restarted = await gateways.enter_async_context(ray_gateway(root/'second-gateway.log', env, gateway_port))
                require(restarted == gateway_port, 'new gateway did not bind the same endpoint')
            elif cycle == 1:
                stop = await admin(gateway_port, dict(kind='stop', req_id=24,
                                   path_prefix=path.removeprefix('parrot://livekit-owner')))
                require(stop['kind'] == 'stopped', f'external stop failed: {stop}')
                await retired(watcher, owner_port, path)
        await publisher.local_participant.unpublish_track(publication.sid)
        await retired(watcher, owner_port, paths[-1])
        require(bridge.returncode is None and watcher.returncode is None, 'controller or consumer exited')
    require(bridge.returncode == 0, 'bridge cleanup failed')
    return dict(passed=True, room=room, sid=publication.sid, paths=paths, decoded_rgb=colors,
                gateway_port=gateway_port, offline_withdrawal=True, external_stop_recovered=True)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--directory', required=True)
    parser.add_argument('--server', required=True)
    parser.add_argument('--output', required=True, type=Path)
    args = parser.parse_args()
    args.output.mkdir(parents=True, exist_ok=False)
    result = asyncio.run(asyncio.wait_for(exercise(args.server, args.directory, args.output), 180))
    (args.output/'result.json').write_text(json.dumps(result, indent=2) + '\n')
