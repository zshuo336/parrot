# SPDX-License-Identifier: AGPL-3.0-only
"""Authenticated, transactional Python actors backed by Parrot's POSIX inbox."""
import atexit
import ctypes as c
import os
import threading
from typing import NamedTuple

from .durable import _claim_native_process, _path, _text
from .trace import TraceParent, parent_scope


class InboxError(RuntimeError):
    def __init__(self, operation, code):
        super().__init__(f"inbox {operation} failed ({code})")
        self.code = code


class InboxMessage(NamedTuple):
    source: str
    session: str
    type_key: str
    payload: bytes
    sequence: int


class InboxSnapshot(NamedTuple):
    state: bytes
    revision: int


class _Bytes(c.Structure):
    _fields_ = [("data", c.c_void_p), ("size", c.c_size_t)]

    @classmethod
    def view(cls, data):
        return cls(c.cast(c.c_char_p(data), c.c_void_p), memoryview(data).nbytes)

    def copy(self):
        return c.string_at(self.data, self.size)


class _Message(c.Structure):
    _fields_ = [(key, _Bytes) for key in ("source", "session", "type_key", "payload")] + [
        ("sequence", c.c_uint64),
    ]


_Transition = c.CFUNCTYPE(c.c_int, _Bytes, c.POINTER(_Message), c.c_void_p, c.c_void_p)


def _library(path):
    lib = c.CDLL(os.path.abspath(_path(path)))
    lib.pl_inbox_open.argtypes = [c.c_char_p] * 5 + [
        c.POINTER(c.c_char_p), c.c_size_t, _Bytes, c.c_size_t, _Transition, c.c_void_p,
        c.POINTER(c.c_void_p), c.POINTER(c.c_uint16),
    ]
    lib.pl_inbox_set_state.argtypes = [c.c_void_p, _Bytes]
    read_trace = getattr(lib, "pl_inbox_transition_trace_v1", None)
    if read_trace is not None:
        read_trace.argtypes = [c.c_void_p, c.POINTER(c.c_uint8)]
        read_trace.restype = c.c_int
    lib.pl_inbox_snapshot.argtypes = [
        c.c_void_p, c.c_void_p, c.c_size_t, c.POINTER(c.c_size_t), c.POINTER(c.c_uint64),
    ]
    lib.pl_inbox_close.argtypes = [c.c_void_p]
    return lib


def _callback(lib, transition, limit):
    read_trace = getattr(lib, "pl_inbox_transition_trace_v1", None)

    @_Transition
    def apply(state, message, update, _user):
        # A Python exception must never unwind through the foreign callback.
        try:
            m = message.contents
            envelope = InboxMessage(m.source.copy().decode(), m.session.copy().decode(),
                                    m.type_key.copy().decode(), m.payload.copy(), m.sequence)
            parent = None
            if read_trace is not None:
                identity = (c.c_uint8 * 32)()
                if read_trace(update, identity):
                    return -1
                if any(identity):
                    parent = TraceParent(bytes(identity[:16]), bytes(identity[16:24]))
            with parent_scope(parent):
                result = transition(state.copy(), envelope)
            if not isinstance(result, bytes) or memoryview(result).nbytes > limit:
                return -1
            return lib.pl_inbox_set_state(update, _Bytes.view(result))
        except BaseException:
            return -1

    return apply


# Native code retains a raw function pointer. Keep callbacks alive through
# close, including when a caller manually enters and abandons a context.
_live = set()


@atexit.register
def _shutdown():
    for inbox in tuple(_live):
        if inbox._pid == os.getpid():
            inbox._close()


class _Inbox:
    def __init__(self, library, args, grants, initial, limit, transition):
        self._library = library
        self._args = args
        self._grants = grants
        self._initial = initial
        self._limit = limit
        self._transition = transition
        self._pid = os.getpid()
        self._lock = threading.Condition()
        self._opening = False
        self._owner = None
        self._handle = None
        self._callback = None
        self._port = 0

    def __copy__(self):
        raise TypeError("inbox handles cannot be copied")

    def __deepcopy__(self, memo):
        raise TypeError("inbox handles cannot be copied")

    def __enter__(self):
        self._check_process()
        _claim_native_process()
        with self._lock:
            if self._owner is not None:
                raise RuntimeError("inbox context has already been entered")
            self._lib = _library(self._library)
            self._callback = _callback(self._lib, self._transition, self._limit)
            self._owner = threading.current_thread()
            self._opening = True
            _live.add(self)
        handle, port = c.c_void_p(), c.c_uint16()
        try:
            # Startup can replay a transaction synchronously on another thread.
            result = self._lib.pl_inbox_open(
                *self._args, self._grants, len(self._grants), _Bytes.view(self._initial),
                self._limit, self._callback, None, c.byref(handle), c.byref(port),
            )
            if result:
                raise InboxError("open", result)
        finally:
            with self._lock:
                if handle:
                    self._handle = handle
                    self._port = port.value
                else:
                    self._owner = None
                    self._callback = None
                    _live.discard(self)
                self._opening = False
                self._lock.notify_all()
        return self

    def _check_process(self):
        if os.getpid() != self._pid:
            raise RuntimeError("inbox belongs to another process")

    @property
    def port(self):
        return self._port

    def snapshot(self):
        self._check_process()
        with self._lock:
            if not self._handle:
                raise InboxError("snapshot", -2)
            buffer = c.create_string_buffer(self._limit)
            size, revision = c.c_size_t(), c.c_uint64()
            result = self._lib.pl_inbox_snapshot(self._handle, buffer, len(buffer),
                                                 c.byref(size), c.byref(revision))
            if result:
                raise InboxError("snapshot", result)
            return InboxSnapshot(buffer[:size.value], revision.value)

    def __exit__(self, exc_type, exc, traceback):
        if self._pid != os.getpid():
            return
        if self._owner is not threading.current_thread():
            raise RuntimeError("only the thread that opened the inbox may close it")
        self._close()

    def _close(self):
        with self._lock:
            self._lock.wait_for(lambda: not self._opening)
            handle, self._handle = self._handle, None
        if handle:
            # Close joins native callback threads. Drop the lock before joining.
            result = self._lib.pl_inbox_close(handle)
            _live.discard(self)
            self._callback = None
            if result:
                raise InboxError("close", result)


def durable_inbox(directory, *, library, node, bind, actor_path, tls_dir,
                  allowed_peers, initial, transition, max_state_bytes=1024 * 1024):
    """Open with 'with'. transition(state, message) returns the next state as bytes."""
    if type(max_state_bytes) is not int or not 1 <= max_state_bytes <= 1024 * 1024:
        raise ValueError("max_state_bytes must be between 1 and 1048576")
    if not isinstance(initial, bytes) or memoryview(initial).nbytes > max_state_bytes:
        raise ValueError("initial must be bytes within max_state_bytes")
    if not callable(transition):
        raise TypeError("transition must be callable")
    if not isinstance(allowed_peers, (list, tuple)) or not 1 <= len(allowed_peers) <= 4096:
        raise ValueError("allowed_peers must be a list or tuple of 1 to 4096 principals")
    grants = (c.c_char_p * len(allowed_peers))(*(_text(peer) for peer in allowed_peers))
    args = (_path(directory), _text(node), _text(bind), _text(actor_path), _path(tls_dir))
    return _Inbox(library, args, grants, initial, max_state_bytes, transition)
