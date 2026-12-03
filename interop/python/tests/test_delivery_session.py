# SPDX-License-Identifier: AGPL-3.0-only
"""Exercise independent in-flight callers through the public mTLS session."""
import asyncio
from contextlib import asynccontextmanager
import ssl
import subprocess

import pytest

from parrot_protocol import DeliveryError, delivery_session, wire


@pytest.fixture(scope='module')
def credentials(tmp_path_factory):
    root = tmp_path_factory.mktemp('delivery-cert')
    cert, key = root/'cert.pem', root/'key.pem'
    subprocess.run(['openssl', 'req', '-x509', '-newkey', 'rsa:2048', '-nodes', '-days', '1',
                    '-subj', '/CN=peer.test', '-addext', 'subjectAltName=DNS:peer.test',
                    '-keyout', str(key), '-out', str(cert)], check=True, capture_output=True)
    return cert, key


@asynccontextmanager
async def peer(credentials, handler, caps=wire.CAPS_BIN_PB | wire.CAPS_TELL_COMPLETION, **limits):
    cert, key = credentials
    tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    tls.load_cert_chain(cert, key)
    tls.load_verify_locations(cafile=str(cert))
    tls.verify_mode = ssl.CERT_REQUIRED
    finished = asyncio.get_running_loop().create_future()

    async def serve(reader, writer):
        decoder = wire.FrameDecoder()

        async def receive():
            while True:
                frame = decoder.next_frame()
                if frame is not None:
                    return frame
                chunk = await reader.read(65536)
                if not chunk:
                    return None
                decoder.feed(chunk)

        try:
            hello = await receive()
            assert hello.ft == wire.FT_HANDSHAKE
            assert wire.decode_handshake(hello.payload)['capabilities'] & wire.CAPS_TELL_COMPLETION
            writer.write(wire.build_frame(wire.FT_HANDSHAKE_ACK, hello.cid, '', '',
                                          wire.handshake_ack_body('peer.test', caps)))
            await writer.drain()
            await handler(receive, writer)
        except Exception as error:
            finished.set_exception(error)
        else:
            finished.set_result(None)
        finally:
            writer.close()

    async with await asyncio.start_server(serve, '127.0.0.1', 0, ssl=tls) as server:
        try:
            yield delivery_session('127.0.0.1', server.sockets[0].getsockname()[1], node_id='peer.test',
                                   peer_id='peer.test', ca_path=cert, cert_path=cert, key_path=key, max_pending=2, **limits)
        finally:
            await asyncio.wait_for(finished, 3)


def test_concurrent_success_and_failure_pair_by_id(credentials):
    async def reverse(receive, writer):
        calls = [await receive(), await receive()]
        assert {call.payload for call in calls} == {b'accept', b'deny'}
        assert len({call.cid for call in calls}) == 2
        for call in reversed(calls):
            assert (call.ft, call.flags) == (wire.FT_TELL, wire.FLAG_TELL_ACK)
            if call.payload == b'accept':
                writer.write(wire.build_frame(wire.FT_REPLY, call.cid, '', wire.TELL_COMPLETION_KEY, b''))
            else:
                writer.write(wire.build_frame(wire.FT_REPLY_ERR, call.cid, '', '',
                                              wire.encode_err_payload(wire.ERR_FORBIDDEN, 'closed ledger')))
        await writer.drain()

    async def exercise():
        async with peer(credentials, reverse) as connection, connection as client:
            ok, denied = await asyncio.gather(*(client.deliver_with_ack('/user/ledger', 'bin:key', payload)
                                                for payload in (b'accept', b'deny')), return_exceptions=True)
            assert ok is None
            assert isinstance(denied, DeliveryError)
            assert (denied.code, denied.detail) == (wire.ERR_FORBIDDEN, 'closed ledger')
            assert client.pending_count == 0
    asyncio.run(exercise())


def test_disconnect_wakes_both_waiters(credentials):
    async def disconnect(receive, _writer):
        assert (await receive()).ft == wire.FT_TELL
        assert (await receive()).ft == wire.FT_TELL

    async def exercise():
        async with peer(credentials, disconnect) as connection, connection as client:
            errors = await asyncio.gather(*(client.deliver_with_ack('/user/ledger', 'bin:key', bytes([n]))
                                            for n in range(2)), return_exceptions=True)
            assert all(isinstance(error, ConnectionError) for error in errors)
            assert client.pending_count == 0
            with pytest.raises(ConnectionError):
                await client.deliver_with_ack('/user/ledger', 'bin:key', b'late')
    asyncio.run(exercise())


def test_peer_without_completion_never_receives_business_bytes(credentials):
    async def closed(receive, _writer):
        assert await receive() is None

    async def exercise():
        async with peer(credentials, closed, caps=wire.CAPS_BIN_PB) as connection:
            with pytest.raises(DeliveryError) as rejected:
                async with connection:
                    pytest.fail('connection without negotiated completion')
            assert rejected.value.code == wire.ERR_NOT_REMOTABLE
    asyncio.run(exercise())


def test_traced_byte_budget_includes_outer_length_and_releases_after_reply(credentials):
    from parrot_protocol.trace import TraceParent, parent_scope
    path, key, data = '/账本', 'bin:值', b'data'
    parent = TraceParent(bytes(range(16)), bytes(range(8)))
    limit = 4 + wire.BODY_FIXED_OVERHEAD + len((path + key).encode()) + wire.TRACE_CONTEXT_BYTES + len(data)

    async def accept(receive, writer):
        for _ in range(2):
            call = await receive()
            assert len(call.encode()) == limit
            assert call.take_trace_parent() == parent and call.payload == data
            writer.write(wire.build_frame(wire.FT_REPLY, call.cid, '', wire.TELL_COMPLETION_KEY, b''))
            await writer.drain()

    async def exercise():
        caps = wire.CAPS_BIN_PB | wire.CAPS_TELL_COMPLETION | wire.CAPS_TRACE_CONTEXT
        async with peer(credentials, accept, caps, max_pending_bytes=limit) as conn, conn as client:
            with parent_scope(parent):
                with pytest.raises(DeliveryError) as refused:
                    await client.deliver_with_ack(path, key, data + b'x')
                assert refused.value.code == wire.ERR_OVERLOADED
                for _ in range(2):
                    await client.deliver_with_ack(path, key, data)
                    assert client.pending_bytes == 0 and client.pending_count == 0
    asyncio.run(exercise())
