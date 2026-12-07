# SPDX-License-Identifier: AGPL-3.0-only
"""Per-request ownership when the production Wire driver collects Ray results together."""
from concurrent.futures import ALL_COMPLETED, FIRST_COMPLETED, Future, wait
from contextlib import contextmanager
import socket
import threading
from types import SimpleNamespace

import pytest
from parrot_protocol import ray_gw as gateway, wire


class Calls:
    def __init__(self):
        self.refs = {}
        self.called = []
        self.waiting = threading.Event()
        self.fetched_lists = []

    def submit(self, path, key, value):
        self.called.append(value)
        if value == b'rejected':
            raise RuntimeError('submission failed')
        ref = Future()
        self.refs[value] = ref
        if value == b'bad':
            ref.set_exception(ValueError('one failed result'))
        elif value != b'hold':
            ref.set_result(dict(ok=True, key=key, payload=value))
        return ref

    def wait(self, refs, num_returns, timeout=None):
        self.waiting.set()
        done, pending = wait(refs, timeout=timeout,
                             return_when=ALL_COMPLETED if num_returns == len(refs) else FIRST_COMPLETED)
        return list(done), list(pending)

    def get(self, ref):
        if isinstance(ref, list):
            self.fetched_lists.append(len(ref))
            return [item.result(timeout=5) for item in ref]
        return ref.result(timeout=5)


def ask(cid, value):
    return wire.build_frame(wire.FT_ASK, cid, '/user/batch', 'bin:key',
                            wire.with_reply_to_prefix('/reply', value))


class Peer:
    def __init__(self, sock):
        self.sock = sock
        self.decoder = wire.FrameDecoder()

    def read(self):
        while True:
            frame = self.decoder.next_frame()
            if frame is not None:
                return frame
            data = self.sock.recv(65536)
            assert data, 'connection closed before the expected reply'
            self.decoder.feed(data)


@contextmanager
def connect(monkeypatch):
    monkeypatch.setenv('PARROT_RAY_GW_ASK_BATCH_SIZE', '8')
    monkeypatch.setattr(gateway, 'RAY_GW_ASK_WORKERS', 1)
    state = gateway.RayAdminState()
    calls = Calls()
    worker = SimpleNamespace(ask=SimpleNamespace(remote=calls.submit))
    local, sock = socket.socketpair()
    sock.settimeout(3)
    peer = Peer(sock)
    errors = []
    def serve():
        try:
            gateway._serve_connection_guarded(local, gateway.ParrotDispatcher(), worker, calls, state)
        except BaseException as error:
            errors.append(error)
    thread = threading.Thread(target=serve)
    thread.start()
    try:
        sock.sendall(wire.build_frame(wire.FT_HANDSHAKE, 1, '', '', wire.handshake_body('peer')))
        assert peer.read().ft == wire.FT_HANDSHAKE_ACK
        yield peer, calls, state, thread
    finally:
        sock.close()
        thread.join(3)
        hold = calls.refs.get(b'hold')
        if hold is not None and not hold.done():
            hold.set_result(dict(ok=True, key='bin:key', payload=b'hold'))
        assert not thread.is_alive() and not errors, errors
        import time
        state.ask_admission.wait(time.monotonic() + 3)
        assert state.ask_admission.pending == state.ask_admission.bytes == 0


def test_slow_and_failed_refs_do_not_hide_ready_replies_or_resubmit(monkeypatch):
    with connect(monkeypatch) as (peer, calls, state, _):
        values = [b'hold', b'good', b'bad', b'rejected', b'last']
        peer.sock.sendall(b''.join(ask(cid, value) for cid, value in enumerate(values, 10)))
        assert calls.waiting.wait(2)
        # Four dispositions arrive while the first task still has no result.
        frames = [peer.read() for _ in range(4)]
        received = {f.cid: f for f in frames}
        assert set(received) == {11, 12, 13, 14}
        assert all(f.path == '/reply' for f in frames)
        for cid in (11, 14):
            assert received[cid].ft == wire.FT_REPLY and received[cid].payload == values[cid-10]
        for cid, message in ((12, 'one failed result'), (13, 'submission failed')):
            assert received[cid].ft == wire.FT_REPLY_ERR
            assert wire.decode_err_payload(received[cid].payload) == (wire.ERR_PROTOCOL_VIOLATION, message)
        assert calls.called == values
        assert any(n >= 2 for n in calls.fetched_lists)
        calls.refs[b'hold'].set_result(dict(ok=True, key='bin:key', payload=b'hold'))
        last = peer.read()
        assert (last.ft, last.cid, last.payload) == (wire.FT_REPLY, 10, b'hold')
        peer.sock.sendall(ask(20, b'after'))
        assert peer.read().cid == 20


def test_disconnect_discards_unstarted_group_and_retains_running_permit(monkeypatch):
    with connect(monkeypatch) as (peer, calls, state, thread):
        peer.sock.sendall(ask(1, b'hold') + ask(2, b'fast'))
        assert calls.waiting.wait(2)
        assert peer.read().cid == 2
        beat = wire.build_frame(wire.FT_HEARTBEAT, 7, '', '', b'')
        peer.sock.sendall(ask(3, b'must not run') + beat)
        assert peer.read().ft == wire.FT_HEARTBEAT_ACK
        peer.sock.close()
        thread.join(2)
        assert not thread.is_alive()
        assert calls.called == [b'hold', b'fast']
        assert (state.ask_admission.pending, state.ask_admission.bytes) == (1, len(ask(1, b'hold')))


@pytest.mark.parametrize('value', ['0', '65', 'x'])
def test_invalid_ask_batch_size_is_rejected(monkeypatch, value):
    monkeypatch.setenv('PARROT_RAY_GW_ASK_BATCH_SIZE', value)
    with pytest.raises(ValueError, match='PARROT_RAY_GW_ASK_BATCH_SIZE'):
        gateway.RayAdminState()


def test_rejected_group_returns_each_permit_and_next_group_runs(monkeypatch):
    import concurrent.futures

    class RejectFirst(concurrent.futures.ThreadPoolExecutor):
        rejected = False

        def submit(self, fn, *args, **kwargs):
            if not self.rejected:
                self.rejected = True
                raise RuntimeError('injected scheduling rejection')
            return super().submit(fn, *args, **kwargs)

    monkeypatch.setattr(concurrent.futures, 'ThreadPoolExecutor', RejectFirst)
    with connect(monkeypatch) as (peer, calls, state, _):
        peer.sock.sendall(ask(1, b'one') + ask(2, b'two'))
        first, second = peer.read(), peer.read()
        assert (first.cid, second.cid) == (1, 2)
        for reply in (first, second):
            assert reply.ft == wire.FT_REPLY_ERR
            assert wire.decode_err_payload(reply.payload)[0] == wire.ERR_OVERLOADED
        peer.sock.sendall(ask(3, b'three'))
        assert peer.read().payload == b'three'
        assert calls.called == [b'three']
