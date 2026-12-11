# SPDX-License-Identifier: AGPL-3.0-only
"""Blocking transactional sender backed by the Parrot POSIX outbox library."""
import ctypes as c
import os
import threading
from contextlib import contextmanager
from typing import NamedTuple

from .trace import capture_parent


class OutboxError(RuntimeError):
    """A stable native outbox result code."""
    def __init__(self, operation, code):
        reasons = {-1: "invalid input or binding", -2: "closed", -4: "capacity",
                   -5: "rejected", -6: "storage", -7: "runtime"}
        super().__init__(f"{operation}: {reasons.get(code, 'unknown error')} ({code})")
        self.code = code


class OutboxStatus(NamedTuple):
    accepted: int
    acknowledged: int


def _check(operation, code):
    if code == -3:
        raise TimeoutError("outbox receipt deadline elapsed")
    if code:
        raise OutboxError(operation, code)


def _text(value):
    if not isinstance(value, str):
        raise TypeError("expected a string")
    if "\0" in value:
        raise ValueError("embedded NUL in outbox identifier")
    return value.encode()


def _path(value):
    raw = os.fsencode(value)
    if not raw or b"\0" in raw:
        raise ValueError("invalid outbox path")
    return raw


def _library(path):
    lib = c.CDLL(os.path.abspath(_path(path)))
    handle = c.c_void_p
    u64_out = c.POINTER(c.c_uint64)
    lib.pl_outbox_open.argtypes = [c.c_char_p] * 6 + [c.POINTER(handle)]
    lib.pl_outbox_submit.argtypes = [handle, c.c_char_p, c.c_char_p, c.c_void_p, c.c_size_t, u64_out]
    traced = getattr(lib, "pl_outbox_submit_traced_v1", None)
    if traced is not None:
        traced.argtypes = lib.pl_outbox_submit.argtypes[:-1] + [c.c_void_p, c.c_size_t, u64_out]
    lib.pl_outbox_wait.argtypes = [handle, c.c_uint64, c.c_uint32]
    lib.pl_outbox_status.argtypes = [handle, u64_out, u64_out]
    lib.pl_outbox_close.argtypes = [handle]
    return lib


class _Outbox:
    def __init__(self, lib, handle):
        self._lib = lib
        self._submit_traced = getattr(lib, "pl_outbox_submit_traced_v1", None)
        self._handle = handle
        self._pid = os.getpid()
        self._condition = threading.Condition()
        self._active = 0

    def __copy__(self):
        raise TypeError("outbox handles cannot be copied")

    def __deepcopy__(self, memo):
        raise TypeError("outbox handles cannot be copied")

    @contextmanager
    def _use(self):
        if os.getpid() != self._pid:
            raise RuntimeError("outbox belongs to another process")
        with self._condition:
            handle = self._handle
            if not handle:
                raise OutboxError("use outbox", -2)
            self._active += 1
        try:
            yield handle
        finally:
            with self._condition:
                self._active -= 1
                if not self._active:
                    self._condition.notify_all()

    def submit(self, request_id, type_key, payload):
        """Persist one idempotent submission and return its sequence."""
        if not isinstance(payload, bytes):
            raise TypeError("outbox payload must be bytes")
        sequence = c.c_uint64()
        with self._use() as handle:
            args = (handle, _text(request_id), _text(type_key), payload, memoryview(payload).nbytes)
            parent = capture_parent()
            if parent is not None and self._submit_traced is not None:
                code = self._submit_traced(*args, parent, len(parent), c.byref(sequence))
            else:
                code = self._lib.pl_outbox_submit(*args, c.byref(sequence))
            _check("submit", code)
        return sequence.value

    def wait(self, sequence, *, timeout_ms):
        """Wait for the persisted remote commit receipt. Timeout leaves delivery active."""
        if type(sequence) is not int or not 1 <= sequence < 1 << 64:
            raise ValueError("sequence must be a positive u64")
        if type(timeout_ms) is not int or not 1 <= timeout_ms < 1 << 32:
            raise ValueError("timeout_ms must be a positive u32")
        with self._use() as handle:
            _check("wait", self._lib.pl_outbox_wait(handle, sequence, timeout_ms))

    def status(self):
        accepted, acknowledged = c.c_uint64(), c.c_uint64()
        with self._use() as handle:
            _check("status", self._lib.pl_outbox_status(handle, c.byref(accepted), c.byref(acknowledged)))
        return OutboxStatus(accepted.value, acknowledged.value)

    def _close(self):
        if self._pid != os.getpid():
            return  # Only the opening process may join the native runtime.
        with self._condition:
            handle, self._handle = self._handle, None
            self._condition.wait_for(lambda: self._active == 0)
        _check("close", self._lib.pl_outbox_close(handle))


_native_pid = None


def _claim_native_process():
    global _native_pid
    pid = os.getpid()
    if _native_pid is not None and _native_pid != pid:
        raise RuntimeError("exec before opening a durable endpoint after fork")
    _native_pid = pid


@contextmanager
def durable_outbox(directory, *, library, source, peer, actor_path, session, tls_dir):
    """Own a persistent sender until context exit. Calls may run on multiple threads."""
    _claim_native_process()
    lib = _library(library)
    args = (_path(directory), _text(source), _text(peer), _text(actor_path), _text(session), _path(tls_dir))
    handle = c.c_void_p()
    box = _Outbox(lib, handle)
    try:
        _check("open", lib.pl_outbox_open(*args, c.byref(handle)))
        yield box
    finally:
        if handle:
            box._close()
