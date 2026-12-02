# SPDX-License-Identifier: AGPL-3.0-only
"""Local Parrot Wire client for the LiveKit bridge."""
import asyncio

from parrot_protocol import admin_v2, wire


def check(condition, message):
    if not condition:
        raise RuntimeError(message)


async def exchange(port, request):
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
        writer.write(wire.build_frame(wire.FT_HANDSHAKE, 1, '', '', wire.handshake_body('livekit-client')))
        check((await receive()).ft == wire.FT_HANDSHAKE_ACK, 'handshake failed')
        writer.write(request.encode())
        await writer.drain()
        reply = await receive()
        check(reply.cid == request.cid,
              f'expected correlation {request.cid}, received {reply.cid} in frame {reply.ft:#x}')
        return reply
    finally:
        writer.close()
        await writer.wait_closed()


async def admin(port, command):
    frame = wire.Frame(wire.FT_SYSTEM_EVENT, command['req_id'], '/reply', '',
                       admin_v2.encode_admin_cmd_v2(command))
    reply = await asyncio.wait_for(exchange(port, frame), 50)
    check(reply.ft == wire.FT_SYSTEM_EVENT, 'missing admin reply')
    result = admin_v2.decode_admin_reply_v2(reply.payload)
    check(result['req_id'] == command['req_id'], 'wrong admin receipt')
    return result
