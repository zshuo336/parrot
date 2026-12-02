"""Mirror one publisher's active LiveKit tracks to a local Parrot directory."""
# SPDX-License-Identifier: AGPL-3.0-only
import argparse
import asyncio
import json
from pathlib import Path
import secrets
import signal
import uuid

from livekit import api
from track_wire import admin, check


async def directory_reply(owner):
    line = await asyncio.wait_for(owner.stdout.readline(), 15)
    check(line, 'directory exited before reply')
    return json.loads(line)


async def announce(owner, sid, path, published):
    command = dict(sid=sid, path=path, published=published)
    owner.stdin.write(json.dumps(command).encode() + b'\n')
    await owner.stdin.drain()
    check(await directory_reply(owner) == dict(path=path, published=published), 'directory update failed')


async def bridge(args):
    closing = asyncio.Event()
    for sig in (signal.SIGTERM, signal.SIGINT):
        asyncio.get_running_loop().add_signal_handler(sig, closing.set)
    owner = await asyncio.create_subprocess_exec(
        args.directory, 'owner', args.room, str(args.gateway_port),
        stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE)
    paths = {}

    async def retire(sid):
        result = await admin(args.gateway_port, dict(
            kind='stop', req_id=secrets.randbits(32), path_prefix=paths[sid]))
        check(result['kind'] == 'stopped', f'stop failed for {paths[sid]}: {result}')
        del paths[sid]

    async def deploy(sid):
        name = 'lk-' + uuid.uuid4().hex
        path = '/user/' + name
        config = dict(room=args.room, publisher=args.publisher, subscriber=args.subscriber, track_sid=sid)
        component = dict(name=name, version='1.0.0', instances=dict(kind='singleton'),
                         artifact=dict(kind='pymodule', module='subscription',
                                       uri=Path(__file__).resolve().with_name('track').as_uri()),
                         config=json.dumps(config).encode())
        # Retain the assigned path even if a deployment receipt is lost.
        paths[sid] = path
        result = await admin(args.gateway_port, dict(kind='deploy', req_id=secrets.randbits(32),
                                                      component=component))
        check(result.get('instances') == [path], f'deploy failed: {result}')
        await announce(owner, sid, path, True)

    try:
        ready = await directory_reply(owner)
        print(f"TRACK_DIRECTORY_PORT={int(ready['port'])}", flush=True)
        async with api.LiveKitAPI() as client:
            while not closing.is_set():
                check(owner.returncode is None, 'directory exited')
                participants = await asyncio.wait_for(client.room.list_participants(
                    api.ListParticipantsRequest(room=args.room)), 10)
                active = {t.sid for p in participants.participants if p.identity == args.publisher
                          for t in p.tracks}
                for sid in sorted(paths.keys() - active):
                    await announce(owner, sid, paths[sid], False)
                    await retire(sid)
                for sid in sorted(active - paths.keys()):
                    await deploy(sid)
                try:
                    await asyncio.wait_for(closing.wait(), .5)
                except asyncio.TimeoutError:
                    pass
    finally:
        owner.stdin.close()
        try:
            await asyncio.wait_for(owner.wait(), 10)
        except asyncio.TimeoutError:
            owner.kill()
            await owner.wait()
        errors = []
        for sid in list(paths):
            try:
                await retire(sid)
            except Exception as error:
                errors.append(str(error))
        check(not errors, f'component cleanup failed: {errors}')
        check(owner.returncode == 0, f'directory exit {owner.returncode}')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    for field in ('room', 'publisher', 'subscriber', 'directory'):
        parser.add_argument('--' + field, required=True)
    parser.add_argument('--gateway-port', type=int, required=True)
    asyncio.run(bridge(parser.parse_args()))
