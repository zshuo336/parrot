# SPDX-License-Identifier: AGPL-3.0-only
"""Handshaken Wire sessions on trusted loopback TCP connections."""
import asyncio
from contextlib import asynccontextmanager

from . import wire


def check(condition, message):
    if not condition:
        raise RuntimeError(message)


@asynccontextmanager
async def _session(port, node_id, offered):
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
        writer.write(wire.build_frame(wire.FT_HANDSHAKE, 1, '', '', wire.handshake_body(node_id, offered)))
        await writer.drain()
        ack = await receive()
        check(ack.ft == wire.FT_HANDSHAKE_ACK, 'handshake failed')
        peer = wire.decode_handshake(ack.payload, acknowledgement=True)
        decoder.max_frame_len = min(wire.DEFAULT_HANDSHAKE_FRAME_LEN, peer['max_frame_len'])
        yield writer, receive, offered & peer['capabilities'], decoder.max_frame_len
    finally:
        writer.close()
        await writer.wait_closed()


@asynccontextmanager
async def session(port, *, node_id):
    async with _session(port, node_id, wire.CAPS_BIN_PB) as (writer, receive, _, _):
        yield writer, receive


async def exchange(port, request, *, node_id='livekit-client'):
    offered = wire.CAPS_BIN_PB | wire.CAPS_TRACE_CONTEXT
    async with _session(port, node_id, offered) as (writer, receive, capabilities, limit):
        frame = wire.trace_request(request, capabilities).encode()
        check(len(frame) - 4 <= limit, 'request exceeds negotiated frame limit')
        writer.write(frame)
        await writer.drain()
        reply = await receive()
        check(reply.cid == request.cid,
              f'expected correlation {request.cid}, received {reply.cid} in frame {reply.ft:#x}')
        return reply
