"""Verify actor retirement on controller death against the surviving Ray gateway."""
# SPDX-License-Identifier: AGPL-3.0-only
import argparse
import asyncio
from functools import partial
import json
import os
from pathlib import Path
import secrets
import signal
import sys
import uuid

from livekit import rtc
from parrot_protocol import admin_v2, wire
from run_discovery import child, line
from run_media import ROOT, admin, color_probe, exchange, require, run, subscription


async def status(port, path):
    return await admin(port, dict(kind='status', req_id=secrets.randbits(32), path_prefix=path))


async def await_retirement(port, path):
    async def poll():
        while True:
            reply = await status(port, path)
            if reply['kind'] == 'failed' and reply['code'] == admin_v2.ERR_COMPONENT_NOT_FOUND:
                return
            require(reply['kind'] == 'status', f'unexpected status: {reply}')
            await asyncio.sleep(.1)
    try:
        await asyncio.wait_for(poll(), 12)
    except asyncio.TimeoutError as error:
        raise AssertionError('owned component still running on the Ray gateway after shutdown') from error
    frame = wire.Frame(wire.FT_ASK, 38, path, 'bin:livekit/SetSubscribed',
                       wire.with_reply_to_prefix('/reply', b'\x00'))
    retired = await asyncio.wait_for(exchange(port, frame), 5)
    require(retired.ft == wire.FT_REPLY_ERR and wire.decode_err_payload(retired.payload)[0] == 1,
            'retired Ray path still accepted a request')


def signal_child(bridge, executable, sig):
    children = Path(f'/proc/{bridge.pid}/task/{bridge.pid}/children').read_text().split()
    matches = [int(pid) for pid in children if Path(f'/proc/{pid}/exe').samefile(executable)]
    require(len(matches) == 1, f'expected one {executable} child, got {matches}')
    pid = matches[0]
    descriptor = os.pidfd_open(pid)
    try:
        require(Path(f'/proc/{pid}/exe').samefile(executable), 'child executable changed')
        signal.pidfd_send_signal(descriptor, sig)
    finally:
        os.close(descriptor)


def kill_child(bridge, executable):
    signal_child(bridge, executable, signal.SIGKILL)


async def scenario(gateway_port, room, publisher, viewer, _client, env, *, directory, root):
    bridge_cmd = [sys.executable, str(ROOT/'apps/livekit/track_bridge.py'), '--directory', directory,
                  '--room', room, '--publisher', 'camera', '--subscriber', 'viewer',
                  '--gateway-port', str(gateway_port)]
    arrivals = asyncio.Queue()
    viewer.on('track_subscribed', lambda track, pub, peer: arrivals.put_nowait((track, pub.sid, peer.identity)))
    source = rtc.VideoSource(160, 120)
    camera = rtc.LocalVideoTrack.create_video_track('camera', source)
    publication = await publisher.local_participant.publish_track(camera, rtc.TrackPublishOptions(
        source=rtc.TrackSource.SOURCE_CAMERA, simulcast=False))
    # A separate deployment uses the same artifact, room, SID and path namespace.
    name = 'lk-' + uuid.uuid4().hex
    sentinel = '/user/' + name
    component = dict(name=name, version='1.0.0', instances=dict(kind='singleton'),
                     artifact=dict(kind='pymodule', module='subscription',
                                   uri=(ROOT/'apps/livekit/track').as_uri()),
                     config=json.dumps(dict(room=room, publisher='camera', subscriber='viewer',
                                            track_sid=publication.sid)).encode())
    opened = await admin(gateway_port, dict(kind='deploy', req_id=31, component=component))
    require(opened.get('instances') == [sentinel], 'independent deployment failed')
    paths = []
    try:
        for generation in range(4):
            async with child(bridge_cmd, env, root/f'bridge-{generation}.log') as bridge:
                ready = await line(bridge)
                require(ready.startswith('TRACK_DIRECTORY_PORT='), f'bridge startup: {ready}')
                port = int(ready.split('=')[1])
                async with child([directory, 'watch', room, str(port)], env, root/f'watch-{generation}.log') as watch:
                    require(json.loads(await line(watch)) == {'watching':room}, 'watch startup')
                    found = json.loads(await line(watch))
                    require(found['published'], 'expected published path')
                    path = found['path']
                    local_path = path.removeprefix('parrot://livekit-owner')
                    require(local_path.startswith('/user/lk-') and local_path != sentinel, 'wrong owner')
                    paths.append(local_path)
                    require(local_path not in paths[:-1], 'previous address reused')
                    if generation < 3:
                        require(await subscription(gateway_port, 32, local_path, 0) == 'accepted',
                                'first component not callable at gateway')
                        if generation == 0:
                            bridge.kill()
                        elif generation == 1:
                            kill_child(bridge, directory)
                        else:
                            kill_child(bridge, Path(directory).with_name('livekit-room-host'))
                        await asyncio.wait_for(bridge.wait(), 5)
                        if generation == 0:
                            require(bridge.returncode == -signal.SIGKILL, 'bridge survived SIGKILL')
                        else:
                            require(bridge.returncode == 1, 'child failure was not reported')
                        await await_retirement(gateway_port, local_path)
                    else:
                        require(await subscription(port, 33, path, 1) == 'accepted', 'replacement rejected')
                        track, sid, peer = await asyncio.wait_for(arrivals.get(), 10)
                        require((sid, peer) == (publication.sid, 'camera'), 'wrong replacement track')
                        async with color_probe(source, track) as (observe, _):
                            rgb = await asyncio.wait_for(observe(1), 12)
            if generation == 3:
                require(bridge.returncode == 0, 'replacement shutdown failed')
                await await_retirement(gateway_port, paths[-1])
        manage = [directory, 'manage', room, str(gateway_port), 'camera', 'viewer',
                  (ROOT/'apps/livekit/track').as_uri()]
        collision = await asyncio.create_subprocess_exec(*manage, env=env,
                    stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE)
        try:
            require('port' in json.loads(await line(collision)), 'directory startup failed')
            request = dict(sid=publication.sid, path=sentinel, published=True)
            receipts, errors = await asyncio.wait_for(collision.communicate(json.dumps(request).encode()+b'\n'), 10)
            require(collision.returncode != 0 and b'deployment path already in use' in errors,
                    'directory accepted an occupied path')
            require(not receipts, 'directory granted cleanup ownership for an occupied path')
        finally:
            if collision.returncode is None:
                collision.kill()
                await collision.wait()
        require(await subscription(gateway_port, 34, sentinel, 0) == 'accepted',
                'independent component was retired')
    finally:
        stopped = await admin(gateway_port, dict(kind='stop', req_id=35, path_prefix=sentinel))
        require(stopped['kind'] == 'stopped', 'independent component stop failed')
    return dict(passed=True, room=room, sid=publication.sid, paths=paths, bridge_signal='SIGKILL',
                directory_signal='SIGKILL', room_host_signal='SIGKILL', ray_retired='ActorNotFound',
                unrelated_actor='accepted', collision_rejected=True, recovered_rgb=rgb)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--directory', required=True)
    parser.add_argument('--server', required=True)
    parser.add_argument('--output', required=True, type=Path)
    args = parser.parse_args()
    args.output.mkdir(parents=True, exist_ok=False)
    test = partial(scenario, directory=args.directory, root=args.output)
    result = asyncio.run(asyncio.wait_for(run(args.server, args.output, test), 160))
    (args.output/'result.json').write_text(json.dumps(result, indent=2) + '\n')
