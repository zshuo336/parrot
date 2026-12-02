"""Lose both control processes after the Ray mount commits but before its reply."""
# SPDX-License-Identifier: AGPL-3.0-only
import argparse
import asyncio
import json
from pathlib import Path
import re
import runpy
import signal
import sys
import time

from livekit import rtc
from run_discovery import child, line
from run_media import ROOT, color_probe, ready, require, room_sessions, service, subscription
from run_recovery import await_retirement, kill_directory


def gateway_with_reply_barrier(root):
    from parrot_protocol.ray_gw import RayAdminExecutor
    original = RayAdminExecutor._send_reply
    marker = root/'deployed-path'

    def reply(self, cid, receipt, reply_to):
        if receipt['kind'] == 'deployed' and not marker.exists():
            temporary = root/'mount-receipt'
            temporary.write_text(receipt['instances'][0])
            temporary.rename(marker)
            deadline = time.monotonic() + 30
            while not (root/'release').exists():
                if time.monotonic() >= deadline:
                    raise TimeoutError('deployment reply barrier expired')
                time.sleep(.02)
        original(self, cid, receipt, reply_to)

    RayAdminExecutor._send_reply = reply
    program = str(ROOT/'tools/parrot-obs/ray_gateway.py')
    sys.argv = [program, '0']
    runpy.run_path(program, run_name='__main__')


async def exercise(server, directory, root):
    async with room_sessions(server, root) as (room, publisher, viewer, _, env):
        log = root/'gateway.log'
        with service([sys.executable, __file__, '--test-gateway', str(root)], log, env) as gw:
            match = await ready(gw, lambda: re.search(r'^RAY_GW_PORT=(\d+)$', log.read_text(), re.M))
            port = int(match[1])
            source = rtc.VideoSource(160, 120)
            camera = rtc.LocalVideoTrack.create_video_track('camera', source)
            pub = await publisher.local_participant.publish_track(camera, rtc.TrackPublishOptions(
                source=rtc.TrackSource.SOURCE_CAMERA, simulcast=False))
            cmd = [sys.executable, str(ROOT/'apps/livekit/track_bridge.py'), '--room', room,
                   '--publisher', 'camera', '--subscriber', 'viewer', '--directory', directory,
                   '--gateway-port', str(port)]
            async with child(cmd, env, root/'first-bridge.log') as bridge:
                require((await line(bridge)).startswith('TRACK_DIRECTORY_PORT='), 'bridge startup failed')
                try:
                    await ready(gw, lambda: (root/'deployed-path').exists())
                    old = (root/'deployed-path').read_text()
                    require(await subscription(port, 51, old, 0) == 'accepted', 'mount did not commit')
                    bridge.send_signal(signal.SIGSTOP)
                    kill_directory(bridge, directory)
                    bridge.kill()
                    await asyncio.wait_for(bridge.wait(), 5)
                    require(bridge.returncode == -signal.SIGKILL, 'bridge ran normal cleanup')
                finally:
                    (root/'release').touch()
                await await_retirement(port, old)
            arrivals = asyncio.Queue()
            viewer.on('track_subscribed', lambda track, publication, peer:
                      arrivals.put_nowait((track, publication.sid, peer.identity)))
            async with child(cmd, env, root/'replacement-bridge.log') as bridge:
                owner_port = int((await line(bridge)).split('=')[1])
                async with child([directory, 'watch', room, str(owner_port)], env, root/'watch.log') as watch:
                    require(json.loads(await line(watch)) == {'watching':room}, 'watch startup failed')
                    event = json.loads(await line(watch))
                    path = event['path']
                    require(event['published'] and path.removeprefix('parrot://livekit-owner') != old,
                            'replacement reused old address')
                    require(await subscription(owner_port, 52, path, 1) == 'accepted', 'replacement rejected')
                    track, sid, peer = await asyncio.wait_for(arrivals.get(), 10)
                    require((sid, peer) == (pub.sid, 'camera'), 'wrong publication')
                    async with color_probe(source, track) as (observe, _):
                        rgb = await asyncio.wait_for(observe(1), 12)
            require(bridge.returncode == 0, 'replacement shutdown failed')
            return dict(passed=True, room=room, sid=pub.sid, old_path=old, new_path=path,
                        before_receipt='accepted', before_restart='ActorNotFound', recovered_rgb=rgb)


if __name__ == '__main__':
    if sys.argv[1:2] == ['--test-gateway']:
        gateway_with_reply_barrier(Path(sys.argv[2]))
    else:
        parser = argparse.ArgumentParser(description=__doc__)
        parser.add_argument('--directory', required=True)
        parser.add_argument('--server', required=True)
        parser.add_argument('--output', required=True, type=Path)
        args = parser.parse_args()
        args.output.mkdir(parents=True, exist_ok=False)
        result = asyncio.run(asyncio.wait_for(exercise(args.server, args.directory, args.output), 180))
        (args.output/'result.json').write_text(json.dumps(result, indent=2) + '\n')
