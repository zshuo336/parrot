"""Observe deletion and recreation of a real room through one running bridge."""
# SPDX-License-Identifier: AGPL-3.0-only
import argparse
import asyncio
from functools import partial
import json
from pathlib import Path
import sys

from livekit import api, rtc
from run_discovery import child, line
from run_gateway_restart import retired
from run_media import ROOT, color_probe, participants, require, run, subscription
from run_recovery import await_retirement


async def publish_and_play(publisher, viewer, watcher, port, channel):
    arrivals = asyncio.Queue()
    viewer.on('track_subscribed', lambda track, pub, peer: arrivals.put_nowait((track, pub.sid, peer.identity)))
    source = rtc.VideoSource(160, 120)
    camera = rtc.LocalVideoTrack.create_video_track('camera', source)
    publication = await publisher.local_participant.publish_track(camera, rtc.TrackPublishOptions(
        source=rtc.TrackSource.SOURCE_CAMERA, simulcast=False))
    event = json.loads(await line(watcher))
    require(event['published'], 'expected discovery registration')
    path = event['path']
    require(await subscription(port, 62, path, 1) == 'accepted', 'subscription rejected')
    track, sid, identity = await asyncio.wait_for(arrivals.get(), 10)
    require((sid, identity) == (publication.sid, 'camera'), 'unexpected subscribed publication')
    async with color_probe(source, track) as (observe, _):
        rgb = await asyncio.wait_for(observe(channel), 12)
    return dict(track_sid=sid, path=path, rgb=rgb)


async def scenario(gateway, room, publisher, viewer, client, env, *, directory, root):
    rooms = await client.room.list_rooms(api.ListRoomsRequest(names=[room]))
    first_sid = rooms.rooms[0].sid
    old_members = {session.local_participant.sid for session in (publisher, viewer)}
    cmd = [sys.executable, str(ROOT/'apps/livekit/track_bridge.py'), '--room', room,
           '--publisher', 'camera', '--subscriber', 'viewer', '--directory', directory,
           '--gateway-port', str(gateway)]
    async with child(cmd, env, root/'bridge.log') as bridge:
        owner_port = int((await line(bridge)).removeprefix('TRACK_DIRECTORY_PORT='))
        async with child([directory, 'watch', room, str(owner_port)], env, root/'watch.log') as watcher:
            require(json.loads(await line(watcher)) == {'watching': room}, 'watch startup failed')
            first = await publish_and_play(publisher, viewer, watcher, owner_port, 0)
            await client.room.delete_room(api.DeleteRoomRequest(room=room))
            try:
                rooms = await client.room.list_rooms(api.ListRoomsRequest(names=[room]))
                require(not rooms.rooms, 'room still present after deletion')
                await retired(watcher, owner_port, first['path'])
                await await_retirement(gateway, first['path'].removeprefix('parrot://livekit-owner'))
            finally:
                # Restore the room for the fixture even if the old bridge exits.
                replacement = await client.room.create_room(api.CreateRoomRequest(name=room))
            require(replacement.sid and replacement.sid != first_sid, 'room generation did not change')
            async with participants(room, env) as (new_publisher, new_viewer):
                new_members = {session.local_participant.sid for session in (new_publisher, new_viewer)}
                second = await publish_and_play(new_publisher, new_viewer, watcher, owner_port, 1)
                viewer_sid = new_viewer.local_participant.sid
                await new_viewer.disconnect()
                async def left():
                    while not any(e.get('event') == 'left' and e.get('sid') == viewer_sid
                                  for e in events(root)):
                        await asyncio.sleep(.1)
                try:
                    await asyncio.wait_for(left(), 5)
                except asyncio.TimeoutError as error:
                    raise AssertionError('no participant Actor retirement after viewer disconnected') from error
                await new_publisher.local_participant.unpublish_track(second['track_sid'])
                await retired(watcher, owner_port, second['path'])
            require(first['track_sid'] != second['track_sid'] and first['path'] != second['path'],
                    'replacement reused the deleted room publication')
            require(bridge.returncode is None and watcher.returncode is None, 'observer or bridge exited')
    require(bridge.returncode == 0, 'bridge shutdown failed')
    lifecycle = events(root)
    for sid, members in ((first_sid, old_members), (replacement.sid, new_members)):
        records = [event for event in lifecycle if event['room'] == sid]
        require(records and records[0]['event'] == 'opened', 'missing room actor creation')
        joined = [(e['sid'], e['actor']) for e in records if e['event'] == 'joined']
        left = [(e['sid'], e['actor']) for e in records if e['event'] == 'left']
        require(len(joined) == len(members) and {s for s,_ in joined} == members and
                sorted(joined) == sorted(left), 'participant lifetimes differ from SFU roster')
        require(records[-1] == dict(event='closed', room=sid, rooms=0, participants=0),
                'room shutdown did not retire both engines')
    return dict(passed=True, room=room, old_room_sid=first_sid, new_room_sid=replacement.sid,
                old=first, new=second, old_gateway_path='ActorNotFound', directory_port=owner_port,
                lifecycle=lifecycle)


def events(root):
    return [json.loads(row.removeprefix('ROOM_ACTOR ')) for row in (root/'bridge.log').read_text().splitlines()
            if row.startswith('ROOM_ACTOR ')]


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
