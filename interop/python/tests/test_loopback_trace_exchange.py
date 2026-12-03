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
    async def exercise(self, frame, caps, parent, *, limit=None, error=None,
                       ack_flags=0, reply_flags=0, heartbeat_flags=None, completion_key=wire.TELL_COMPLETION_KEY):
        seen = asyncio.get_running_loop().create_future()

        async def respond(reader, writer):
            try:
                hello = await read_frame(reader)
                offered = wire.decode_handshake(hello.payload)['capabilities']
                self.assertTrue(offered & wire.CAPS_TRACE_CONTEXT)
                self.assertEqual(bool(offered & wire.CAPS_TELL_COMPLETION),
                                 bool(frame.ft == wire.FT_TELL and frame.flags & wire.FLAG_TELL_ACK))
                ack = wire.handshake_ack_body('peer', caps)
                if limit is not None:
                    ack = b''.join(wire._tlv(tag, struct.pack('<I', limit)
                                             if tag == wire.TLV_MAX_FRAME_LEN else body)
                                   for tag, body in wire.parse_tlv(ack))
                writer.write(wire.build_frame(wire.FT_HANDSHAKE_ACK, hello.cid, '', '', ack, ack_flags))
                await writer.drain()
                received = await read_frame(reader)
                if heartbeat_flags is not None:
                    writer.write(wire.build_frame(wire.FT_HEARTBEAT, 91, '', '', b'', heartbeat_flags))
                    await writer.drain()
                    pong = await read_frame(reader)
                    self.assertEqual((pong.ft, pong.cid), (wire.FT_HEARTBEAT_ACK, 91))
                response_type = wire.FT_SYSTEM_EVENT if received.ft == wire.FT_SYSTEM_EVENT else wire.FT_REPLY
                receipt = bool(received.flags & wire.FLAG_TELL_ACK)
                writer.write(wire.build_frame(response_type, received.cid, '', completion_key if receipt else '',
                                              b'' if receipt else b'ok', reply_flags))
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
                    self.assertEqual(reply.payload, b'' if frame.flags & wire.FLAG_TELL_ACK else b'ok')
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

    async def test_ambient_parent_leaves_control_unchanged_and_unnegotiated_batch_unsent(self):
        parent = TraceParent(b't' * 16, b's' * 8)
        caps = wire.CAPS_BIN_PB | wire.CAPS_TRACE_CONTEXT
        control = wire.Frame(wire.FT_SYSTEM_EVENT, 9, '', '', b'body')
        self.assertEqual(await self.exercise(control, caps, parent, heartbeat_flags=0), control)
        batch = wire.Frame(wire.FT_TELL, 9, '', '', b'body', wire.FLAG_BATCH)
        self.assertIsNone(await self.exercise(batch, caps, parent,
                                              error=(RuntimeError, 'unsupported outbound Wire flags')))

    async def test_loopback_rejects_unavailable_transforms_and_preserves_metadata(self):
        request = wire.Frame(wire.FT_ASK, 7, '/user/x', 'bin:test', b'value')
        metadata = wire.FLAG_TRACING | wire.FLAG_URGENT
        self.assertEqual(await self.exercise(request, wire.CAPS_BIN_PB, None, ack_flags=metadata,
                                             heartbeat_flags=metadata, reply_flags=metadata), request)
        for flag in (wire.FLAG_APP_ENCRYPTED, wire.FLAG_COMPRESSED_ZSTD):
            for stage in ('ack_flags', 'heartbeat_flags', 'reply_flags'):
                with self.subTest(flag=flag, stage=stage):
                    observed = await self.exercise(request, wire.CAPS_BIN_PB, None, **{stage: flag},
                                                   error=(RuntimeError, 'unsupported inbound Wire flags'))
                    self.assertEqual(observed, request if stage == 'reply_flags' else None)
            marked = wire.Frame(wire.FT_ASK, 7, '/user/x', 'bin:test', b'value', flag)
            self.assertIsNone(await self.exercise(marked, wire.CAPS_BIN_PB, None,
                                                  error=(RuntimeError, 'unsupported outbound Wire flags')))

    async def test_completion_requires_receiver_capability_and_valid_tell_identity(self):
        request = wire.Frame(wire.FT_TELL, 7, '/user/x', 'bin:test', b'value', wire.FLAG_TELL_ACK)
        caps = wire.CAPS_BIN_PB | wire.CAPS_TELL_COMPLETION
        self.assertEqual(await self.exercise(request, caps, None), request)
        self.assertEqual(await self.exercise(request, caps, None, completion_key='',
                                             error=(RuntimeError, 'invalid Wire TELL completion receipt')), request)
        for bits, cid, seq in [(wire.CAPS_BIN_PB, 7, 0), (caps, 0, 0), (caps, 7, 1)]:
            with self.subTest(bits=bits, cid=cid, seq=seq):
                marked = wire.Frame(wire.FT_TELL, cid, '/user/x', 'bin:test', b'value',
                                    wire.FLAG_TELL_ACK, sequence=seq)
                self.assertIsNone(await self.exercise(marked, bits, None,
                                                      error=(RuntimeError, 'unsupported outbound Wire flags')))

    async def test_trace_prefix_counts_against_negotiated_body_limit(self):
        parent = TraceParent(b't' * 16, b's' * 8)
        request = wire.Frame(wire.FT_ASK, 7, '/user/x', 'bin:test', b'body')
        limit = len(request.encode()) - 4
        caps = wire.CAPS_BIN_PB | wire.CAPS_TRACE_CONTEXT
        self.assertEqual(await self.exercise(request, caps, None, limit=limit), request)
        self.assertIsNone(await self.exercise(request, caps, parent, limit=limit,
                                              error=(RuntimeError, 'negotiated frame limit')))
