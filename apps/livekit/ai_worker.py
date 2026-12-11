"""Sample one authorized LiveKit video publication into Parrot Wire TELLs."""
# SPDX-License-Identifier: AGPL-3.0-only
import argparse
import asyncio
from contextlib import AsyncExitStack
import json
import os
import re
import secrets
import signal
import time

from livekit import rtc
from parrot_protocol import wire
from parrot_protocol.loopback_client import check, session


def tensor(frame):
    # HWC RGB at the center of each quadrant, in row-major order.
    rgba = frame.data
    values = []
    for y in (frame.height // 4, 3 * frame.height // 4):
        for x in (frame.width // 4, 3 * frame.width // 4):
            offset = 4 * (y * frame.width + x)
            values.extend(rgba[offset:offset + 3])
    return values


async def sample(track, writer, args, counts, stopped):
    if not 1 <= args.fps <= 10:
        raise ValueError('sampling rate must be between 1 and 10 fps')
    interval = (1_000_000_000 + args.fps - 1) // args.fps
    next_send = 0
    stream = rtc.VideoStream(track, capacity=1, format=rtc.VideoBufferType.RGBA)
    try:
        async for event in stream:
            if stopped.is_set():
                break
            counts['decoded'] += 1
            if time.monotonic_ns() < next_send:
                continue
            frame = event.frame
            payload = json.dumps(dict(room=args.room, sid=args.track_sid, timestamp_us=event.timestamp_us,
                                      width=frame.width, height=frame.height, rgb=tensor(frame)),
                                 separators=(',', ':')).encode()
            writer.write(wire.build_frame(wire.FT_TELL, 0, args.target, 'bin:livekit/Rgb2x2', payload))
            next_send = time.monotonic_ns() + interval
            async with asyncio.timeout(5):
                await writer.drain()
            counts['sent'] += 1
    finally:
        async with asyncio.timeout(6):
            await stream.aclose()


async def worker(args):
    room = rtc.Room()
    loop = asyncio.get_running_loop()
    selected = loop.create_future()
    stopped = asyncio.Event()
    counts = dict(decoded=0, sent=0)

    def subscribed(track, publication, participant):
        if participant.identity == args.publisher and publication.sid == args.track_sid and not selected.done():
            if isinstance(track, rtc.RemoteVideoTrack):
                selected.set_result(track)
            else:
                selected.set_exception(ValueError('sampling requires a video track'))

    def withdrawn(publication, participant):
        if (publication.sid, participant.identity) == (args.track_sid, args.publisher):
            stopped.set()

    room.on('track_subscribed', subscribed)
    room.on('track_unpublished', withdrawn)
    room.on('track_unsubscribed', lambda track, pub, peer: withdrawn(pub, peer))
    room.on('participant_disconnected', lambda peer: stopped.set() if peer.identity == args.publisher else None)
    room.on('disconnected', lambda *_: stopped.set())
    for sig in (signal.SIGTERM, signal.SIGINT):
        loop.add_signal_handler(sig, stopped.set)
    try:
        await asyncio.wait_for(room.connect(os.environ['LIVEKIT_URL'], os.environ['LIVEKIT_AI_TOKEN'],
                                            rtc.RoomOptions(auto_subscribe=False)), 20)
        check(room.name == args.room, 'token belongs to a different room')
        async with AsyncExitStack() as stack:
            link = session(args.gateway_port, node_id='livekit-ai-'+secrets.token_hex(8))
            writer, receive = await asyncio.wait_for(stack.enter_async_context(link), 10)
            async def consume():
                track = await selected
                await sample(track, writer, args, counts, stopped)

            async def monitor_gateway():
                frame = await receive()
                raise RuntimeError(f'unexpected gateway frame {frame.ft:#x}')

            tasks = [asyncio.create_task(coro) for coro in (consume(), stopped.wait(), monitor_gateway())]
            try:
                print(json.dumps(dict(ready=True, identity=room.local_participant.identity)), flush=True)
                done, _ = await asyncio.wait(tasks, return_when=asyncio.FIRST_COMPLETED)
                for task in done:
                    task.result()
            finally:
                for task in tasks:
                    task.cancel()
                results = await asyncio.gather(*tasks, return_exceptions=True)
                for result in results:
                    if isinstance(result, Exception):
                        raise result
    finally:
        await room.disconnect()
        for sig in (signal.SIGTERM, signal.SIGINT):
            loop.remove_signal_handler(sig)
    print(json.dumps(counts), flush=True)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    for field in ('room', 'publisher', 'track-sid', 'target'):
        parser.add_argument('--'+field, required=True)
    parser.add_argument('--gateway-port', required=True, type=int)
    parser.add_argument('--fps', choices=range(1, 11), default=5, type=int)
    args = parser.parse_args()
    if not re.fullmatch(r'/user/[\w.-]{1,256}', args.target) or args.target[6:] in ('.', '..'):
        parser.error('expected an exact local /user/ component path')
    asyncio.run(worker(args))
