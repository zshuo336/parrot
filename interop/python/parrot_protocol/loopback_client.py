# SPDX-License-Identifier: AGPL-3.0-only
"""Handshaken Wire sessions on trusted loopback TCP connections."""
import asyncio
from contextlib import asynccontextmanager

from . import wire


def check(condition, message):
    if not condition:
        raise RuntimeError(message)


@asynccontextmanager
async def session(port, *, node_id):
    reader, writer = await asyncio.open_connection('127.0.0.1', port)
    decoder = wire.FrameDecoder()

    async def receive():
        while True:
            frame = decoder.next_frame()
            if frame is not None:
                if frame.ft == wire.FT_HEARTBEAT:
                    writer.write(wire.build_frame(wire.FT_HEARTBEAT_ACK, frame.cid, '', '', b''))
                    await writer.drain()
                    continue
                return frame
            chunk = await reader.read(65536)
            check(chunk, 'gateway closed before reply')
            decoder.feed(chunk)

    try:
        writer.write(wire.build_frame(wire.FT_HANDSHAKE, 1, '', '', wire.handshake_body(node_id)))
        check((await receive()).ft == wire.FT_HANDSHAKE_ACK, 'handshake failed')
        yield writer, receive
    finally:
        writer.close()
        await writer.wait_closed()


async def exchange(port, request, *, node_id='livekit-client'):
    async with session(port, node_id=node_id) as (writer, receive):
        writer.write(request.encode())
        await writer.drain()
        reply = await receive()
        check(reply.cid == request.cid,
              f'expected correlation {request.cid}, received {reply.cid} in frame {reply.ft:#x}')
        return reply
