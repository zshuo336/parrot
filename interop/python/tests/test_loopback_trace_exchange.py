# SPDX-License-Identifier: AGPL-3.0-only
import asyncio
import struct
import unittest

from parrot_protocol import wire
from parrot_protocol.loopback_client import exchange
from parrot_protocol.trace import TraceParent, parent_scope


async def read_frame(reader):
    prefix = await reader.readexactly(4)
    decoder = wire.FrameDecoder()
    decoder.feed(prefix + await reader.readexactly(struct.unpack('<I', prefix)[0]))
    return decoder.next_frame()


class LoopbackTraceExchange(unittest.IsolatedAsyncioTestCase):
    async def exercise(self, frame, caps, parent, *, limit=None, error=None):
        seen = asyncio.get_running_loop().create_future()

        async def respond(reader, writer):
            try:
                hello = await read_frame(reader)
                offered = wire.decode_handshake(hello.payload)['capabilities']
                self.assertTrue(offered & wire.CAPS_TRACE_CONTEXT)
                ack = wire.handshake_ack_body('peer', caps)
                if limit is not None:
                    ack = b''.join(wire._tlv(tag, struct.pack('<I', limit)
                                             if tag == wire.TLV_MAX_FRAME_LEN else body)
                                   for tag, body in wire.parse_tlv(ack))
                writer.write(wire.build_frame(wire.FT_HANDSHAKE_ACK, hello.cid, '', '', ack))
                await writer.drain()
                received = await read_frame(reader)
                writer.write(wire.build_frame(wire.FT_REPLY, received.cid, '', '', b'ok'))
                await writer.drain()
                seen.set_result(received)
            except asyncio.IncompleteReadError:
                seen.set_result(None)
            except Exception as error:
                seen.set_exception(error)
            finally:
                writer.close()
                await writer.wait_closed()

        server = await asyncio.start_server(respond, '127.0.0.1', 0)
        async with server:
            port = server.sockets[0].getsockname()[1]
            with parent_scope(parent):
                if error is not None:
                    with self.assertRaisesRegex(*error):
                        await asyncio.wait_for(exchange(port, frame), 3)
                else:
                    reply = await asyncio.wait_for(exchange(port, frame), 3)
                    self.assertEqual(reply.payload, b'ok')
            return await asyncio.wait_for(seen, 3)

    async def test_legacy_and_negotiated_requests_keep_original_business_bytes(self):
        parent = TraceParent(b't' * 16, b's' * 8)
        original = wire.Frame(wire.FT_ASK, 7, '/user/x', 'bin:test', b'payload')
        traced = original.with_trace_parent(parent)
        enabled = wire.CAPS_BIN_PB | wire.CAPS_TRACE_CONTEXT
        for frame, caps, active, expected in [
            (original, wire.CAPS_BIN_PB, parent, None), (original, enabled, parent, parent),
            (traced, enabled, None, parent), (original, enabled, None, None),
        ]:
            received = await self.exercise(frame, caps, active)
            self.assertEqual(received.take_trace_parent(), expected)
            self.assertEqual(received, original)
        self.assertIsNone(await self.exercise(traced, wire.CAPS_BIN_PB, parent,
                                              error=(ValueError, 'unnegotiated')))
        self.assertEqual(original.flags, 0)

    async def test_ambient_parent_leaves_control_and_batched_frames_unchanged(self):
        parent = TraceParent(b't' * 16, b's' * 8)
        for kind, flags in [(wire.FT_SYSTEM_EVENT, 0), (wire.FT_TELL, wire.FLAG_BATCH)]:
            frame = wire.Frame(kind, 9, '', '', b'body', flags)
            self.assertEqual(await self.exercise(frame, wire.CAPS_BIN_PB | wire.CAPS_TRACE_CONTEXT, parent), frame)

    async def test_trace_prefix_counts_against_negotiated_body_limit(self):
        parent = TraceParent(b't' * 16, b's' * 8)
        request = wire.Frame(wire.FT_ASK, 7, '/user/x', 'bin:test', b'body')
        limit = len(request.encode()) - 4
        caps = wire.CAPS_BIN_PB | wire.CAPS_TRACE_CONTEXT
        self.assertEqual(await self.exercise(request, caps, None, limit=limit), request)
        self.assertIsNone(await self.exercise(request, caps, parent, limit=limit,
                                              error=(RuntimeError, 'negotiated frame limit')))
