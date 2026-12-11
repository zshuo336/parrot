# SPDX-License-Identifier: AGPL-3.0-only
"""Python ownership and conversion rules at the blocking outbox ABI."""
import copy
import ctypes as c
import threading
from concurrent.futures import ThreadPoolExecutor

import pytest

from parrot_protocol import durable


class Library:
    def __init__(self):
        self.entered = threading.Event()
        self.release = threading.Event()
        self.closed = threading.Event()
        self.calls = []

    def pl_outbox_open(self, *args):
        c.cast(args[-1], c.POINTER(c.c_void_p))[0] = 1
        return 0

    def pl_outbox_submit(self, handle, request_id, key, payload, size, sequence):
        self.calls.append((request_id, key, payload, size))
        c.cast(sequence, c.POINTER(c.c_uint64))[0] = 5
        return 0

    def pl_outbox_status(self, handle, accepted, acked):
        assert handle.value == 1 and not self.closed.is_set()
        c.cast(accepted, c.POINTER(c.c_uint64))[0] = 4
        c.cast(acked, c.POINTER(c.c_uint64))[0] = 3
        return 0

    def pl_outbox_wait(self, handle, sequence, ms):
        self.calls.append((sequence, ms))
        self.entered.set()
        assert self.release.wait(3)
        assert not self.closed.is_set()
        return -3

    def pl_outbox_close(self, handle):
        assert handle.value == 1 and not self.closed.is_set()
        self.closed.set()
        return 0


def context(monkeypatch, lib, directory='wal'):
    monkeypatch.setattr(durable, '_library', lambda path: lib)
    monkeypatch.setattr(durable, '_native_pid', None)
    return durable.durable_outbox(directory, library='test', source='a', peer='tcp://b@127.0.0.1:1',
                                 actor_path='/user/ledger', session='orders', tls_dir='tls')


def test_concurrent_wait_allows_status_and_close_waits_for_native_return(monkeypatch):
    lib = Library()
    manager = context(monkeypatch, lib)
    box = manager.__enter__()
    retiring = threading.Event()
    wait_for = box._condition.wait_for

    def await_users(predicate):
        retiring.set()
        return wait_for(predicate)

    monkeypatch.setattr(box._condition, 'wait_for', await_users)
    with ThreadPoolExecutor(max_workers=2) as pool:
        try:
            waiter = pool.submit(box.wait, 4, timeout_ms=1000)
            assert lib.entered.wait(2)
            assert box.status() == (4, 3)
            closer = pool.submit(manager.__exit__, None, None, None)
            assert retiring.wait(2)
            with pytest.raises(durable.OutboxError) as denied:
                box.status()
            assert denied.value.code == -2 and not lib.closed.is_set()
        finally:
            lib.release.set()
        with pytest.raises(TimeoutError):
            waiter.result(timeout=2)
        closer.result(timeout=2)
    assert lib.closed.is_set() and lib.calls == [(4, 1000)]


def test_bindings_reject_truncation_and_handle_duplication(monkeypatch):
    lib = Library()
    with context(monkeypatch, lib) as box:
        for op in (copy.copy, copy.deepcopy):
            with pytest.raises(TypeError):
                op(box)
        for seq, ms in [(0, 1), (1 << 64, 1), (-1, 10), (True, 1), (1, 1 << 32), (1, 0), (1, .5)]:
            with pytest.raises(ValueError):
                box.wait(seq, timeout_ms=ms)
        with pytest.raises(ValueError):
            box.submit('id\0other', 'codec', b'')
        with pytest.raises(ValueError):
            box.submit('id', 'codec\0other', b'')
        assert box.submit('id', 'codec', b'\0a\0') == 5
    assert lib.calls == [(b'id', b'codec', b'\0a\0', 3)]
    with pytest.raises(ValueError), context(monkeypatch, lib, b'wal\0different'):
        pytest.fail('opened truncated directory')
