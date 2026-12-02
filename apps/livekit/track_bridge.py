"""Mirror one publisher's active LiveKit tracks to a local Parrot directory."""
# SPDX-License-Identifier: AGPL-3.0-only
import argparse
import asyncio
from contextlib import asynccontextmanager
import json
from pathlib import Path
import secrets
import shutil
import signal
import uuid

from livekit import api
from livekit.api.twirp_client import TwirpError, TwirpErrorCode
from parrot_protocol.admin_v2 import ERR_COMPONENT_NOT_FOUND
from track_wire import admin, check


async def directory_reply(owner):
    line = await asyncio.wait_for(owner.stdout.readline(), 70)
    check(line, 'directory exited before reply')
    return json.loads(line)


async def announce(owner, paths, sid, path, published, policy=None):
    command = dict(sid=sid, path=path, published=published)
    if published:
        check(policy is not None, 'missing policy for managed publication')
        command['policy'] = policy
    owner.stdin.write(json.dumps(command).encode() + b'\n')
    await owner.stdin.drain()
    reply = await directory_reply(owner)
    if published and reply == dict(reserved=path):
        paths[sid] = path
        reply = await directory_reply(owner)
    if reply == dict(retry=path):
        return False
    check(reply == dict(path=path, published=published) and (not published or paths.get(sid) == path),
          'directory update failed')
    return True


async def refresh(owner, paths):
    owner.stdin.write(b'"refresh"\n')
    await owner.stdin.drain()
    by_path = {path: sid for sid, path in paths.items()}
    while True:
        reply = await directory_reply(owner)
        if set(reply) == {'ready'} and isinstance(reply['ready'], bool):
            return reply['ready']
        check(set(reply) == {'released'} and reply['released'] in by_path, 'invalid retirement receipt')
        del paths[by_path.pop(reply['released'])]


async def reconcile(owner, paths, active, policy):
    if not await refresh(owner, paths):
        return
    for sid in sorted(paths.keys() - active):
        if not await announce(owner, paths, sid, paths[sid], False):
            return
        del paths[sid]
    for sid in sorted(active - paths.keys()):
        if not await announce(owner, paths, sid, '/user/lk-' + uuid.uuid4().hex, True, policy):
            return


@asynccontextmanager
async def room_host(args):
    directory = shutil.which(args.directory) or args.directory
    executable = args.room_host or Path(directory).resolve().with_name('livekit-room-host')
    extra = [args.subscription_policy] if args.subscription_policy else []
    process = await asyncio.create_subprocess_exec(executable, args.publisher, args.room, args.subscriber, *extra,
        stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE, limit=1024*1024+1)
    try:
        ready = await directory_reply(process)
        check(ready.get('ready') is True and 0 < ready['policy_port'] <= 65535, 'room policy failed to start')
        yield process, ready['policy_port']
    finally:
        process.stdin.close()
        try:
            await asyncio.wait_for(process.wait(), 30)
        except asyncio.TimeoutError:
            process.kill()
            await process.wait()
            raise
        check(process.returncode == 0, f'room host exit {process.returncode}')


async def room_snapshot(client, room):
    async def room_sid():
        reply = await client.room.list_rooms(api.ListRoomsRequest(names=[room]))
        return next((r.sid for r in reply.rooms if r.name == room), None)

    sid = await room_sid()
    if sid:
        try:
            reply = await client.room.list_participants(api.ListParticipantsRequest(room=room))
        except TwirpError as error:
            if error.code != TwirpErrorCode.NOT_FOUND:
                raise
        else:
            # RoomService identifies the roster by name; check the generation
            # again so a replacement's participants never enter the old actor.
            if await room_sid() == sid:
                return dict(room_sid=sid, participants=[
                    dict(sid=p.sid, identity=p.identity, can_subscribe=p.permission.can_subscribe,
                         tracks=[t.sid for t in p.tracks])
                    for p in reply.participants])
    return dict(room_sid=None, participants=[])


async def observed_tracks(host, client, room):
    snapshot = await asyncio.wait_for(room_snapshot(client, room), 10)
    host.stdin.write(json.dumps(snapshot, ensure_ascii=False).encode() + b'\n')
    await host.stdin.drain()
    observation = await directory_reply(host)
    tracks = observation['tracks']
    check(isinstance(tracks, list) and all(isinstance(t, str) for t in tracks), 'invalid room host reply')
    return set(tracks), observation['policy']


async def bridge(args):
    closing = asyncio.Event()
    for sig in (signal.SIGTERM, signal.SIGINT):
        asyncio.get_running_loop().add_signal_handler(sig, closing.set)
    federation = [args.federation_config] if args.federation_config else []
    check(not federation or args.subscription_policy, 'federation requires an explicit subscription policy')
    owner = await asyncio.create_subprocess_exec(
        args.directory, 'manage', args.room, str(args.gateway_port), args.publisher,
        args.subscriber, Path(__file__).resolve().with_name('track').as_uri(), *federation,
        stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE)
    paths = {}

    async def fallback_stop(sid):
        result = await admin(args.gateway_port, dict(
            kind='stop', req_id=secrets.randbits(32), path_prefix=paths[sid]))
        check(result['kind'] == 'stopped' or result.get('code') == ERR_COMPONENT_NOT_FOUND,
              f'stop failed for {paths[sid]}: {result}')

    try:
        ready = await directory_reply(owner)
        async with api.LiveKitAPI() as client, room_host(args) as (host, policy_port):
            print(f"TRACK_DIRECTORY_PORT={int(ready['port'])}", flush=True)
            if federation:
                print(f"TRACK_FEDERATION_PORT={int(ready['federation_port'])}", flush=True)
            previous_policy = None
            while not closing.is_set():
                check(owner.returncode is None, 'directory exited')
                active, policy_path = await observed_tracks(host, client, args.room)
                if previous_policy != policy_path and paths:
                    await reconcile(owner, paths, set(), None)
                if previous_policy == policy_path or not paths:
                    previous_policy = policy_path
                    endpoint = dict(port=policy_port, path=policy_path) if policy_path else None
                    await reconcile(owner, paths, active, endpoint)
                try:
                    await asyncio.wait_for(closing.wait(), .5)
                except asyncio.TimeoutError:
                    pass
    finally:
        owner.stdin.close()
        try:
            await asyncio.wait_for(owner.wait(), 70 + 35 * len(paths))
        except asyncio.TimeoutError:
            owner.kill()
            await owner.wait()
        errors = []
        if owner.returncode != 0:
            for sid in paths:
                try:
                    await fallback_stop(sid)
                except Exception as error:
                    errors.append(str(error))
        check(not errors, f'component cleanup failed: {errors}')
        check(owner.returncode == 0, f'directory exit {owner.returncode}')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    for field in ('room', 'publisher', 'subscriber', 'directory'):
        parser.add_argument('--' + field, required=True)
    parser.add_argument('--gateway-port', type=int, required=True)
    parser.add_argument('--room-host', help='room actor host binary (default: sibling of directory)')
    parser.add_argument('--subscription-policy', help='host-configured source realm, target realm and RouteAcl JSON')
    parser.add_argument('--federation-config', help='mTLS Parrot TOML granting certificate identities access to this room binding')
    asyncio.run(bridge(parser.parse_args()))
