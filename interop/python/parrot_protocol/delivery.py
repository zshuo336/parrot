# SPDX-License-Identifier: AGPL-3.0-only
"""Async outbound Wire sessions for ordinary TELL completion receipts."""
import asyncio
from contextlib import asynccontextmanager
import math

from . import wire
from .ray_security import principal
from .trace import current_parent


class DeliveryError(RuntimeError):
    """Delivery refusal with a Wire status and detail, including local overload."""
    def __init__(self, code, detail):
        super().__init__(f"delivery error {code}: {detail}")
        self.code = code
        self.detail = detail


def _timeout(seconds):
    if type(seconds) not in (int, float) or not math.isfinite(seconds) or seconds <= 0:
        raise ValueError("timeout must be a positive finite number of seconds")
    return seconds


async def _read_frame(reader, decoder):
    while True:
        frame = decoder.next_frame()
        if frame is not None:
            return frame
        chunk = await reader.read(65536)
        if not chunk:
            raise ConnectionError("peer closed the Wire connection")
        decoder.feed(chunk)


class _DeliverySession:
    def __init__(self, writer, decoder, max_pending, max_pending_bytes, caps):
        self._writer = writer
        self._decoder = decoder
        self._max_pending = max_pending
        self._max_pending_bytes = max_pending_bytes
        self._pending_bytes = 0
        self._caps = caps
        self._next_id = 1
        self._pending = {}
        self._write_lock = asyncio.Lock()
        self._closed = False

    @property
    def pending_count(self):
        return len(self._pending)

    @property
    def pending_bytes(self):
        """Complete Wire bytes charged to calls still waiting for a receipt."""
        return self._pending_bytes

    async def _send(self, frame):
        async with self._write_lock:
            # A cancelled sender may have filled the stream write buffer.
            # Observe backpressure before handing it another complete frame.
            await self._writer.drain()
            if self._closed:
                raise ConnectionError("delivery session closed")
            self._writer.write(frame.encode())
            await self._writer.drain()

    async def deliver_with_ack(self, path, type_key, payload, *, timeout=10):
        """Wait for this handler's receipt. Cancellation does not recall sent bytes."""
        deadline = _timeout(timeout)
        if self._closed:
            raise ConnectionError("delivery session closed")
        if self.pending_count >= self._max_pending:
            raise DeliveryError(wire.ERR_OVERLOADED, "local pending delivery limit")
        if not isinstance(payload, bytes):
            raise TypeError("payload must be bytes")
        if type_key == "parrot:durable#v1":
            raise ValueError("ordinary delivery cannot carry a durable envelope")
        cid = self._next_id
        self._next_id += 1
        frame = wire.Frame(wire.FT_TELL, cid, path, type_key, payload, wire.FLAG_TELL_ACK)
        size = wire.BODY_FIXED_OVERHEAD + len(path.encode()) + len(type_key.encode()) + len(payload)
        if size > self._decoder.max_frame_len:
            raise ValueError("delivery exceeds negotiated frame limit")
        parent = current_parent() if self._caps & wire.CAPS_TRACE_CONTEXT else None
        if parent is not None:
            size += wire.TRACE_CONTEXT_BYTES
            if size > self._decoder.max_frame_len:
                raise ValueError("traced delivery exceeds negotiated frame limit")
        charge = size + 4
        if charge > self._max_pending_bytes - self._pending_bytes:
            raise DeliveryError(wire.ERR_OVERLOADED, "local pending delivery byte limit")
        if parent is not None:
            frame = frame.with_trace_parent(parent)
        done = asyncio.get_running_loop().create_future()
        self._pending[cid] = done
        self._pending_bytes += charge

        async def exchange():
            await self._send(frame)
            error = await done
            if error is not None:
                raise error

        try:
            await asyncio.wait_for(exchange(), deadline)
        finally:
            self._pending.pop(cid, None)
            self._pending_bytes -= charge
            done.cancel()

    def _finish(self, error):
        self._closed = True
        for done in self._pending.values():
            if not done.done():
                done.set_result(error)

    async def _receive(self, reader):
        try:
            while True:
                frame = await _read_frame(reader, self._decoder)
                if frame.flags or frame.sequence:
                    raise ValueError("unsupported receipt envelope")
                if frame.ft == wire.FT_HEARTBEAT:
                    await self._send(wire.Frame(wire.FT_HEARTBEAT_ACK, frame.cid, "", "", b""))
                    continue
                if frame.ft == wire.FT_REPLY_ERR:
                    error = DeliveryError(*wire.decode_err_payload(frame.payload))
                elif frame.ft == wire.FT_REPLY and frame.type_key == wire.TELL_COMPLETION_KEY and not frame.payload:
                    error = None
                else:
                    raise ValueError("expected an ordinary TELL completion reply")
                done = self._pending.get(frame.cid)
                if done is not None and not done.done():
                    done.set_result(error)
        except (OSError, ValueError, RuntimeError) as error:
            self._finish(error)
        finally:
            self._finish(ConnectionError("delivery session closed"))
            self._writer.close()


@asynccontextmanager
async def delivery_session(host, port, *, node_id, peer_id, ca_path, cert_path, key_path,
                           max_pending=64, max_pending_bytes=None, timeout=10, require_crl=False):
    """Open an authenticated connection to a Parrot peer. Requires the tls extra."""
    from .ray_credentials import load
    principal(node_id)
    principal(peer_id)
    if type(max_pending) is not int or not 1 <= max_pending <= 256:
        raise ValueError("max_pending must be an integer between 1 and 256")
    if max_pending_bytes is not None and (type(max_pending_bytes) is not int or max_pending_bytes < 1):
        raise ValueError("max_pending_bytes must be a positive integer")
    _timeout(timeout)
    caps = wire.CAPS_BIN_PB | wire.CAPS_TELL_COMPLETION | wire.CAPS_TRACE_CONTEXT
    writer = pump = session = None

    async def connect():
        nonlocal writer
        _, tls, _ = await asyncio.to_thread(load, (ca_path, cert_path, key_path), node_id, True, require_crl)
        reader, writer = await asyncio.open_connection(host, port, ssl=tls, server_hostname=peer_id)
        subject = writer.get_extra_info("peercert")["subject"]
        names = [v for rdn in subject for k, v in rdn if k == "commonName"]
        if names != [peer_id]:
            raise ValueError("TLS certificate node identity mismatch")
        writer.write(wire.build_frame(wire.FT_HANDSHAKE, 1, "", "__handshake__", wire.handshake_body(node_id, caps)))
        await writer.drain()
        decoder = wire.FrameDecoder()
        frame = await _read_frame(reader, decoder)
        if frame.ft != wire.FT_HANDSHAKE_ACK or frame.flags or frame.sequence:
            raise ValueError("expected Wire handshake acknowledgement")
        peer = wire.decode_handshake(frame.payload, acknowledgement=True)
        roles = (None, "parrot-role:hub", "parrot-role:border", "parrot-role:directory")
        grants = {v for rdn in subject for k, v in rdn if k == "organizationalUnitName"}
        if peer["node_id"] != peer_id or (peer["role"] and roles[peer["role"]] not in grants):
            raise ValueError("Wire identity or role disagrees with TLS certificate")
        if not peer["capabilities"] & wire.CAPS_TELL_COMPLETION:
            raise DeliveryError(wire.ERR_NOT_REMOTABLE, "peer does not support completion TELL")
        decoder.max_frame_len = min(wire.DEFAULT_HANDSHAKE_FRAME_LEN, peer["max_frame_len"])
        byte_limit = max_pending_bytes if max_pending_bytes is not None else max_pending * (decoder.max_frame_len + 4)
        return reader, _DeliverySession(writer, decoder, max_pending, byte_limit, caps & peer["capabilities"])

    try:
        reader, session = await asyncio.wait_for(connect(), timeout)
        pump = asyncio.create_task(session._receive(reader))
        yield session
    finally:
        if session is not None:
            session._finish(ConnectionError("delivery session closed"))
        if pump is not None:
            pump.cancel()
            await asyncio.gather(pump, return_exceptions=True)
        if writer is not None:
            writer.close()
            try:
                await asyncio.wait_for(writer.wait_closed(), 1)
            except (asyncio.TimeoutError, OSError):
                writer.transport.abort()
