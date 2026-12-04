# SPDX-License-Identifier: AGPL-3.0-only
"""Handshaken Wire sessions on trusted loopback TCP connections."""
import asyncio
from contextlib import asynccontextmanager

from . import wire

_METADATA_FLAGS = wire.FLAG_TRACING | wire.FLAG_URGENT


def check(condition, message):
    if not condition:
        raise RuntimeError(message)


@asynccontextmanager
async def _session(port, node_id, offered, protection=None):
    reader, writer = await asyncio.open_connection('127.0.0.1', port)
    decoder = wire.FrameDecoder()
    channel = None

    async def read_frame():
        while True:
            frame = decoder.next_frame()
            if frame is not None:
                if channel is not None:
                    frame = channel.open(frame)
                check(not (frame.flags & ~_METADATA_FLAGS), 'unsupported inbound Wire flags')
                return frame
            chunk = await reader.read(65536)
            check(chunk, 'gateway closed before reply')
            decoder.feed(chunk)

    async def receive():
        while True:
            frame = await read_frame()
            if frame.ft != wire.FT_HEARTBEAT:
                return frame
            pong = wire.Frame(wire.FT_HEARTBEAT_ACK, frame.cid, '', '', b'')
            writer.write(channel.seal(pong, decoder.max_frame_len) if channel else pong.encode())
            await writer.drain()

    try:
        hello = wire.handshake_body(node_id, offered)
        if protection is not None:
            hello = protection.sign(hello)
        writer.write(wire.build_frame(wire.FT_HANDSHAKE, 1, '', '', hello))
        await writer.drain()
        ack = await read_frame()
        check(ack.ft == wire.FT_HANDSHAKE_ACK, 'handshake failed')
        peer = wire.decode_handshake(ack.payload, acknowledgement=True)
        if protection is not None:
            protection.verify(ack.payload, peer['node_id'], hello)
            channel = protection.channel(hello, ack.payload, dialer=True)
        decoder.max_frame_len = min(wire.DEFAULT_HANDSHAKE_FRAME_LEN, peer['max_frame_len'])
        yield writer, receive, offered & peer['capabilities'], decoder.max_frame_len, channel
    finally:
        writer.close()
        await writer.wait_closed()


@asynccontextmanager
async def session(port, *, node_id):
    async with _session(port, node_id, wire.CAPS_BIN_PB) as (writer, receive, _, _, _):
        yield writer, receive


async def exchange(port, request, *, node_id='livekit-client', protection=None):
    offered = wire.CAPS_BIN_PB | wire.CAPS_TRACE_CONTEXT
    if request.ft == wire.FT_TELL and request.flags & wire.FLAG_TELL_ACK:
        offered |= wire.CAPS_TELL_COMPLETION
    async with _session(port, node_id, offered, protection) as (writer, receive, capabilities, limit, channel):
        allowed = _METADATA_FLAGS
        if request.ft in (wire.FT_ASK, wire.FT_TELL):
            allowed |= wire.FLAG_TRACE_CONTEXT
        if (request.ft == wire.FT_TELL and capabilities & wire.CAPS_TELL_COMPLETION
                and request.cid != 0 and request.sequence == 0):
            allowed |= wire.FLAG_TELL_ACK
        check(not (request.flags & ~allowed), 'unsupported outbound Wire flags')
        request_frame = wire.trace_request(request, capabilities)
        frame = channel.seal(request_frame, limit) if channel else request_frame.encode()
        check(len(frame) - 4 <= limit, 'request exceeds negotiated frame limit')
        writer.write(frame)
        await writer.drain()
        reply = await receive()
        check(reply.cid == request.cid,
              f'expected correlation {request.cid}, received {reply.cid} in frame {reply.ft:#x}')
        if request.flags & wire.FLAG_TELL_ACK and reply.ft != wire.FT_REPLY_ERR:
            check(reply.ft == wire.FT_REPLY and reply.type_key == wire.TELL_COMPLETION_KEY
                  and not reply.path and not reply.payload, 'invalid Wire TELL completion receipt')
        return reply
