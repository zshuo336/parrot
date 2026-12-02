"""Measure the LiveKit sampler at an independent Parrot actor mailbox."""
# SPDX-License-Identifier: AGPL-3.0-only
import argparse
import asyncio
from contextlib import AsyncExitStack
from functools import partial
import json
from pathlib import Path
import sys
import time

from livekit import api, rtc
from parrot_protocol import wire
from run_discovery import child, line
from run_media import ROOT, admin, exchange, require, run, subscription


def pattern(bright):
    red, green, blue = (bytes((*rgb, 255)) for rgb in ((255, 0, 0), (0, 255, 0), (0, 0, 255)))
    gray = bytes([bright, bright, bright, 255])
    top = red * 80 + green * 80
    bottom = blue * 80 + gray * 80
    return rtc.VideoFrame(160, 120, rtc.VideoBufferType.RGBA, top * 60 + bottom * 60)


async def inspect(gateway, path):
    ask = wire.Frame(wire.FT_ASK, 25, path, 'bin:livekit/ReadSamples', wire.with_reply_to_prefix('/reply', b''))
    reply = await asyncio.wait_for(exchange(gateway, ask), 10)
    require(reply.ft == wire.FT_REPLY and reply.type_key == 'bin:livekit/Samples', 'collector unavailable')
    return json.loads(reply.payload)


async def measure(gateway, room, publisher, env, directory, root, fps):
    identity = f'worker-{fps}'
    source = rtc.VideoSource(160, 120)
    pub = await publisher.local_participant.publish_track(
        rtc.LocalVideoTrack.create_video_track('camera', source),
        rtc.TrackPublishOptions(source=rtc.TrackSource.SOURCE_CAMERA, simulcast=False))
    deployment = dict(name=f'samples-{fps}', version='1.0.0', instances={'kind': 'singleton'},
                      artifact=dict(kind='pymodule', module='sample_probe', uri=(Path(__file__).parent/'sink').resolve().as_uri()))
    opened = await admin(gateway, dict(kind='deploy', req_id=20, component=deployment))
    sink, = opened['instances']
    token = api.AccessToken(env['LIVEKIT_API_KEY'], env['LIVEKIT_API_SECRET']).with_identity(identity).with_grants(
        api.VideoGrants(room_join=True, room=room, can_publish=False, can_subscribe=True)).to_jwt()
    bridge_cmd = [sys.executable, str(ROOT/'apps/livekit/track_bridge.py'), '--room', room,
                  '--publisher', 'camera', '--subscriber', identity, '--directory', directory,
                  '--gateway-port', str(gateway)]
    worker_cmd = [sys.executable, str(ROOT/'apps/livekit/ai_worker.py'), '--room', room, '--publisher', 'camera',
                  '--track-sid', pub.sid, '--target', sink, '--gateway-port', str(gateway), '--fps', str(fps)]
    published = 0

    async def publish():
        nonlocal published
        frames = [pattern(30), pattern(220)]
        while True:
            source.capture_frame(frames[(published // 8) % 2])
            published += 1
            await asyncio.sleep(1 / 30)

    async with AsyncExitStack() as stack:
        bridge = await stack.enter_async_context(child(bridge_cmd, env, root/f'bridge-{fps}.log'))
        port = int((await line(bridge)).removeprefix('TRACK_DIRECTORY_PORT='))
        watch = await stack.enter_async_context(child([directory, 'watch', room, str(port), pub.sid], env,
                                                     root/f'watch-{fps}.log'))
        require(json.loads(await line(watch)) == {'watching':room}, 'missing readiness')
        event = json.loads(await line(watch))
        require(event['published'], 'track unavailable')
        worker = await stack.enter_async_context(child(worker_cmd, {**env, 'LIVEKIT_AI_TOKEN':token},
                                                       root/f'worker-{fps}.log'))
        require(json.loads(await line(worker)) == dict(ready=True, identity=identity), 'wrong RTC client')
        sending = asyncio.create_task(publish())
        try:
            await asyncio.sleep(.8)
            require(published >= 15 and (await inspect(gateway, sink))['count'] == 0,
                    'worker received frames before subscription')
            require(await subscription(port, 24, event['path'], 1) == 'accepted', 'room subscription failed')
            await asyncio.sleep(4)
            withdraw_ns = time.monotonic_ns()
            await publisher.local_participant.unpublish_track(pub.sid)
            require(json.loads(await line(watch)) == dict(published=False, path=event['path']), 'missing withdrawal')
            counts = json.loads(await line(worker))
            require(await asyncio.wait_for(worker.wait(), 8) == 0, 'worker failed during withdrawal')
        finally:
            sending.cancel()
            await asyncio.gather(sending, return_exceptions=True)
    received = await inspect(gateway, sink)
    (root/f'received-{fps}.json').write_text(json.dumps(received, indent=2) + '\n')
    samples = received['samples']
    require(counts['sent'] == received['count'] == len(samples), 'actor missed samples')
    require(len(samples) >= 2 * fps, 'insufficient samples')
    times = [s['at_ns'] for s in samples]
    peak = max(sum(t <= u < t + 1_000_000_000 for u in times) for t in times)
    require(peak <= fps, f'actor saw {peak} samples in a second at {fps} fps')
    require(counts['decoded'] >= len(samples) + fps, 'insufficient decoded input to exercise rate limit')
    grays = set()
    for s in samples:
        v = s['value']
        require(set(v) == {'room','sid','timestamp_us','width','height','rgb'} and
                (v['room'], v['sid']) == (room, pub.sid) and s['size'] <= 256,
                f'wrong track, dimensions or payload size: {s}')
        rgb = v['rgb']
        if (v['width'], v['height']) == (8, 8) and s['at_ns'] >= withdraw_ns:
            require(len(rgb) == 12 and max(rgb) < 10, 'unexpected withdrawal placeholder')
            continue
        require((v['width'], v['height']) == (160, 120), f'wrong source dimensions: {v}')
        require(len(rgb) == 12 and all(abs(rgb[i] - expected) < 50 for i, expected in enumerate(
                [255,0,0, 0,255,0, 0,0,255])), f'wrong quadrant sample: {rgb}')
        grays.add(rgb[9] > 128)
    require(len(grays) == 2, 'tensor did not follow changing video')
    stopped = await admin(gateway, dict(kind='stop', req_id=26, path_prefix=sink))
    require(stopped['kind'] == 'stopped' and bridge.returncode == 0, 'test components failed to retire')
    return dict(fps=fps, sid=pub.sid, published=published, **counts, received=len(samples), peak=peak,
                withdraw_ns=withdraw_ns,
                samples=samples)


async def scenario(gateway, room, publisher, _viewer, _client, env, *, directory, root):
    cases = [await measure(gateway, room, publisher, env, directory, root, fps) for fps in (10, 3)]
    return dict(passed=True, room=room, cases=cases)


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
