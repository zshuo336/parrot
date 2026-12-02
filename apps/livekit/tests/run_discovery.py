"""Verify room discovery via an independent Parrot node and real LiveKit media."""
# SPDX-License-Identifier: AGPL-3.0-only
import argparse
import asyncio
from contextlib import asynccontextmanager
from functools import partial
import json
from pathlib import Path
import sys

from livekit import rtc
from parrot_protocol import wire
from run_media import ROOT, color_probe, exchange, require, run, subscription


@asynccontextmanager
async def child(cmd, env, log):
    with log.open('x') as errors:
        process = await asyncio.create_subprocess_exec(
            *cmd, env=env, stdout=asyncio.subprocess.PIPE, stderr=errors)
        try:
            yield process
        finally:
            if process.returncode is None:
                process.terminate()
                try:
                    await asyncio.wait_for(process.wait(), 30)
                except asyncio.TimeoutError:
                    process.kill()
                    await process.wait()
                    raise


async def line(process):
    data = await asyncio.wait_for(process.stdout.readline(), 15)
    require(data, f'process exited before receipt: {process.returncode}')
    return data.decode().strip()


async def scenario(gateway_port, room, publisher, viewer, _client, env, *, directory, root):
    bridge_cmd = [sys.executable, str(ROOT / 'apps/livekit/track_bridge.py'),
                  '--directory', directory, '--room', room, '--publisher', 'camera',
                  '--subscriber', 'viewer', '--gateway-port', str(gateway_port)]
    arrivals = asyncio.Queue()
    viewer.on('track_subscribed', lambda track, pub, peer: arrivals.put_nowait((track, pub.sid, peer.identity)))
    observations = []
    async with child(bridge_cmd, env, root/'bridge.log') as bridge:
        ready = await line(bridge)
        require(ready.startswith('TRACK_DIRECTORY_PORT='), f'bridge startup failed: {ready}')
        port = int(ready.split('=')[1])
        async with child([directory, 'watch', room, str(port)], env, root/'watch.log') as watcher:
            require(json.loads(await line(watcher)) == {'watching':room}, 'room watch failed')
            for channel in (0, 1):
                source = rtc.VideoSource(160, 120)
                camera = rtc.LocalVideoTrack.create_video_track('camera', source)
                publication = await publisher.local_participant.publish_track(camera, rtc.TrackPublishOptions(
                    source=rtc.TrackSource.SOURCE_CAMERA, simulcast=False))
                seen = json.loads(await line(watcher))
                path = seen['path']
                require(seen['published'] and path.startswith('parrot://livekit-owner/user/lk-'),
                        f'invalid discovery: {seen}')
                if observations:
                    old = observations[-1]['path']
                    require(old != path, 'new publication reused old address')
                    retired = await exchange(port, wire.Frame(wire.FT_ASK, 14, old, 'bin:livekit/SetSubscribed',
                                             wire.with_reply_to_prefix('/reply', b'\x00')))
                    require(retired.ft == wire.FT_REPLY_ERR and wire.decode_err_payload(retired.payload)[0] == 1,
                            'withdrawn address still callable')
                require(await subscription(port, 15, path, 1) == 'accepted', 'discovered subscription refused')
                track, sid, peer = await asyncio.wait_for(arrivals.get(), 10)
                require((sid, peer) == (publication.sid, 'camera'), 'subscription bound to wrong publication')
                async with color_probe(source, track) as (observe, _):
                    rgb = await asyncio.wait_for(observe(channel), 12)
                async with child([directory, 'watch', room, str(port), sid], env,
                                 root/f'exact-{channel}.log') as exact:
                    require(json.loads(await line(exact)) == {'watching':room}, 'exact watch failed')
                    require(json.loads(await line(exact)) == seen, 'exact SID snapshot mismatch')
                    await publisher.local_participant.unpublish_track(sid)
                    expected = dict(published=False, path=path)
                    for observer in (watcher, exact):
                        try:
                            withdrawn = json.loads(await line(observer))
                        except asyncio.TimeoutError as error:
                            raise AssertionError('missing receptionist withdrawal') from error
                        require(withdrawn == expected, f'wrong withdrawal: {withdrawn}')
                observations.append(dict(path=path, sid=sid, rgb=rgb, exact_snapshot=True, withdrawn=True))
    require(bridge.returncode == 0, f'bridge shutdown failed: {bridge.returncode}')
    return dict(passed=True, room=room, publications=observations, stale_actor='ActorNotFound')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--directory', required=True)
    parser.add_argument('--server', required=True)
    parser.add_argument('--output', required=True, type=Path)
    args = parser.parse_args()
    args.output.mkdir(parents=True, exist_ok=False)
    test = partial(scenario, directory=args.directory, root=args.output)
    result = asyncio.run(asyncio.wait_for(run(args.server, args.output, test), 180))
    (args.output/'result.json').write_text(json.dumps(result, indent=2) + '\n')
