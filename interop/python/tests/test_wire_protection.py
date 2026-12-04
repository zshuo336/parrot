# SPDX-License-Identifier: AGPL-3.0-only
import asyncio
import json
import os
import socket
import threading
import time
from contextlib import contextmanager
from dataclasses import replace

import pytest

from parrot_protocol import wire
from parrot_protocol.exchange_capture import _Capture
from parrot_protocol.loopback_client import exchange
from parrot_protocol.ray_gw import ParrotDispatcher, RayAdminState, _serve_connection_guarded
from parrot_protocol.wire_protection import WireProtection


@pytest.fixture
def pair(tmp_path):
    path = tmp_path / 'pair.key'
    path.write_bytes(os.urandom(32))
    return WireProtection('receiver', path), WireProtection('sender', path)


def channels(pair):
    dial, accept = pair
    hello = dial.sign(wire.handshake_body('sender'))
    ack = accept.sign(wire.handshake_ack_body('receiver'), hello)
    accept.verify(hello, 'sender')
    dial.verify(ack, 'receiver', hello)
    return dial.channel(hello, ack, dialer=True), accept.channel(hello, ack, dialer=False)


def test_authenticated_records_preserve_order_identity_and_frame_limit(pair):
    outbound, inbound = channels(pair)
    frame = wire.Frame(wire.FT_ASK, 7, '/user/demo', 'bin:note', b'private note')
    limit = len(frame.encode()) - 4 + 16
    with pytest.raises(ValueError, match='exceeds'):
        outbound.seal(frame, limit - 1)
    encoded = outbound.seal(frame, limit)
    encrypted = wire._parse_body(encoded[4:])
    assert encrypted.flags == wire.FLAG_APP_ENCRYPTED
    assert frame.payload not in encoded
    for other in (replace(encrypted, cid=8), replace(encrypted, path='/user/other')):
        with pytest.raises(ValueError, match='authentication failed'):
            inbound.open(other)
    with pytest.raises(ValueError, match='expected a protected'):
        inbound.open(frame)
    assert inbound.open(encrypted) == frame
    with pytest.raises(ValueError, match='authentication failed'):
        inbound.open(encrypted)
    following = wire._parse_body(outbound.seal(frame, limit)[4:])
    assert encrypted.payload != following.payload
    assert inbound.open(following) == frame
    _, other_session = channels(pair)
    with pytest.raises(ValueError, match='authentication failed'):
        other_session.open(encrypted)


def test_keys_and_handshakes_are_bound_to_peer_and_original_offer(pair, tmp_path):
    dial, accept = pair
    hello = dial.sign(wire.handshake_body('sender'))
    ack = accept.sign(wire.handshake_ack_body('receiver'), hello)
    for body, peer, offer in [(ack, 'another', hello), (ack, 'receiver', dial.sign(wire.handshake_body('sender'))),
                               (wire.handshake_ack_body('receiver'), 'receiver', hello)]:
        with pytest.raises(ValueError, match='authentication failed'):
            dial.verify(body, peer, offer)
    bad = tmp_path / 'short'
    bad.write_bytes(b'short')
    with pytest.raises(ValueError, match='exactly 32'):
        WireProtection('receiver', bad)


@contextmanager
def listener(protection, monkeypatch):
    monkeypatch.setenv('PARROT_NODE_ID', 'receiver')
    dispatch = ParrotDispatcher()
    calls = []
    observed = {'rx': bytearray(), 'tx': bytearray()}

    @dispatch.handler('bin:echo')
    def echo(_, payload):
        calls.append(payload)
        return 'bin:echoed', b'answer:' + payload

    class ObservedSocket:
        def __init__(self, sock):
            self.sock = sock

        def __getattr__(self, name):
            return getattr(self.sock, name)

        def recv(self, size):
            data = self.sock.recv(size)
            observed['rx'].extend(data)
            return data

        def sendall(self, data):
            self.sock.sendall(data)
            observed['tx'].extend(data)

    with socket.socket() as server:
        server.bind(('127.0.0.1', 0))
        server.listen(1)
        server.settimeout(5)
        state = RayAdminState(wire_protection=protection)

        def serve_one():
            with server.accept()[0] as sock:
                _serve_connection_guarded(ObservedSocket(sock), dispatch, None, None, state)

        driver = threading.Thread(target=serve_one)
        driver.start()
        try:
            yield server.getsockname()[1], calls, observed
        finally:
            driver.join(7)
            state.management.close(time.monotonic() + 3)
            state.ask_admission.seal()
            state.ask_admission.wait(time.monotonic() + 3)
            assert not driver.is_alive()


def test_public_exchange_protects_actual_tcp_request_reply_and_error(pair, monkeypatch):
    dial, accept = pair
    secret = b'confidential-business-value'
    for kind, key in [(wire.FT_ASK, 'bin:echo'), (wire.FT_TELL, 'bin:echo'), (wire.FT_ASK, 'bin:unknown')]:
        payload = wire.with_reply_to_prefix('/client', secret) if kind == wire.FT_ASK else secret
        req = wire.Frame(kind, 7, '/ray/user/dispatcher', key, payload,
                         wire.FLAG_TELL_ACK if kind == wire.FT_TELL else 0)
        with listener(accept, monkeypatch) as (port, calls, observed):
            reply = asyncio.run(asyncio.wait_for(exchange(port, req, node_id='sender', protection=dial), 5))
        assert calls == ([] if key == 'bin:unknown' else [secret])
        if key == 'bin:unknown':
            assert reply.ft == wire.FT_REPLY_ERR
        elif kind == wire.FT_TELL:
            assert (reply.ft, reply.type_key, reply.payload) == (wire.FT_REPLY, wire.TELL_COMPLETION_KEY, b'')
        else:
            assert (reply.ft, reply.type_key, reply.payload) == (wire.FT_REPLY, 'bin:echoed', b'answer:' + secret)
        for direction, expected in [('rx', kind), ('tx', reply.ft)]:
            assert secret not in observed[direction]
            decoder = wire.FrameDecoder()
            decoder.feed(observed[direction])
            assert decoder.next_frame().ft in (wire.FT_HANDSHAKE, wire.FT_HANDSHAKE_ACK)
            record = decoder.next_frame()
            assert record.ft == expected and record.flags & wire.FLAG_APP_ENCRYPTED
            assert decoder.next_frame() is None and not decoder.buf


def test_no_plaintext_fallback_when_keys_or_modes_disagree(pair, tmp_path, monkeypatch):
    dial, accept = pair
    other = tmp_path / 'other'
    other.write_bytes(os.urandom(32))
    request = wire.Frame(wire.FT_ASK, 7, '/ray/user/dispatcher', 'bin:echo',
                         wire.with_reply_to_prefix('/client', b'not-sent'))
    for client, gateway in [(None, accept), (dial, None), (WireProtection('receiver', other), accept)]:
        with listener(gateway, monkeypatch) as (port, calls, _):
            with pytest.raises((RuntimeError, ValueError)):
                asyncio.run(asyncio.wait_for(exchange(port, request, node_id='sender', protection=client), 5))
        assert not calls


def test_capture_rejects_missing_key_or_existing_file_before_connect(pair, tmp_path, monkeypatch):
    dial, _ = pair
    def unexpected(*args):
        pytest.fail("opened a connection before reserving the protected capture")
    monkeypatch.setattr(asyncio, "open_connection", unexpected)
    path = tmp_path / "capture.jsonl"
    req = wire.Frame(wire.FT_ASK, 7, "/counter", "bin:test", b"")
    with pytest.raises(ValueError, match="requires Wire protection"):
        asyncio.run(exchange(1, req, record_to=path))
    assert not path.exists()
    path.write_bytes(b"existing file")
    with pytest.raises(FileExistsError):
        asyncio.run(exchange(1, req, protection=dial, record_to=path))
    assert path.read_bytes() == b"existing file"


@pytest.mark.parametrize("failure", ["count", "bytes", "sync"])
def test_capture_failure_cannot_publish_success(pair, tmp_path, monkeypatch, failure):
    dial, accept = pair
    path = tmp_path / "record.jsonl"
    req = wire.Frame(wire.FT_ASK, 7, "/user/test", "bin:echo", wire.with_reply_to_prefix("", b"hello"))
    if failure == "count":
        monkeypatch.setattr(_Capture, "MAX_RECORDS", 3)
    elif failure == "bytes":
        monkeypatch.setattr(_Capture, "MAX_BYTES", 1100)
    else:
        def fail_sync(_):
            raise OSError("capture sync failed")
        monkeypatch.setattr(os, "fsync", fail_sync)
    with listener(accept, monkeypatch) as (port, calls, _):
        with pytest.raises((OSError, ValueError), match="capture"):
            asyncio.run(asyncio.wait_for(exchange(port, req, node_id="sender", protection=dial, record_to=path), 5))
    assert all("end" not in json.loads(line) for line in path.read_bytes().splitlines())
    if failure == "sync":
        assert calls == [b"hello"]
    if os.name == "posix":
        assert path.stat().st_mode & 0o077 == 0


def test_cancelled_exchange_releases_socket_and_leaves_incomplete_capture(pair, tmp_path):
    dial, _ = pair
    path = tmp_path / "record.jsonl"
    async def scenario():
        received = asyncio.Event()
        disconnected = asyncio.Event()
        async def hold(reader, writer):
            try:
                size = int.from_bytes(await reader.readexactly(4), "little")
                await reader.readexactly(size)
                received.set()
                assert await reader.read(1) == b""
            finally:
                writer.close()
                await writer.wait_closed()
                disconnected.set()
        async with await asyncio.start_server(hold, "127.0.0.1", 0) as server:
            port = server.sockets[0].getsockname()[1]
            req = wire.Frame(wire.FT_ASK, 7, "/counter", "bin:test", b"")
            task = asyncio.create_task(exchange(port, req, protection=dial, record_to=path))
            await received.wait()
            task.cancel()
            with pytest.raises(asyncio.CancelledError):
                await task
            await disconnected.wait()
    asyncio.run(asyncio.wait_for(scenario(), 5))
    rows = [json.loads(line) for line in path.read_bytes().splitlines()]
    assert rows[0] == {"start": {"version": 1}} and all("end" not in row for row in rows)


@pytest.mark.parametrize("failure", ["handshake", "reply"])
def test_capture_rejects_invalid_ack_or_nonreply_for_ask(pair, tmp_path, failure):
    dial, accept = pair
    path = tmp_path / "record.jsonl"
    async def scenario():
        done = asyncio.get_running_loop().create_future()
        async def respond(reader, writer):
            async def read():
                size = int.from_bytes(await reader.readexactly(4), "little")
                return wire._parse_body(await reader.readexactly(size))
            try:
                hello = await read()
                ack = accept.sign(wire.handshake_ack_body("receiver"), hello.payload)
                cid = 2 if failure == "handshake" else hello.cid
                writer.write(wire.build_frame(wire.FT_HANDSHAKE_ACK, cid, "", "", ack))
                await writer.drain()
                if failure == "reply":
                    channel = accept.channel(hello.payload, ack, dialer=False)
                    req = channel.open(await read())
                    wrong = wire.Frame(wire.FT_HEARTBEAT_ACK, req.cid, "", "", b"")
                    writer.write(channel.seal(wrong, wire.MAX_FRAME_LEN))
                    await writer.drain()
                assert await reader.read(1) == b""
                done.set_result(None)
            except Exception as exc:
                done.set_exception(exc)
            finally:
                writer.close()
                await writer.wait_closed()
        async with await asyncio.start_server(respond, "127.0.0.1", 0) as server:
            port = server.sockets[0].getsockname()[1]
            req = wire.Frame(wire.FT_ASK, 7, "/counter", "bin:test", wire.with_reply_to_prefix("", b"test"))
            reason = "ACK header" if failure == "handshake" else "ASK response type"
            with pytest.raises(RuntimeError, match=reason):
                await exchange(port, req, node_id="sender", protection=dial, record_to=path)
            await done
    asyncio.run(asyncio.wait_for(scenario(), 5))
    assert all("end" not in json.loads(line) for line in path.read_bytes().splitlines())
