# SPDX-License-Identifier: AGPL-3.0-only
import ctypes as c

import pytest

from parrot_protocol import inbox
from parrot_protocol.trace import TraceParent, current_parent, parent_scope


@pytest.mark.parametrize("option,value", [
    ("max_state_bytes", True), ("max_state_bytes", 0), ("max_state_bytes", 1048577),
    ("initial", b"too large"), ("initial", None), ("transition", 3),
    ("allowed_peers", "peer"), ("allowed_peers", []), ("allowed_peers", ["a\0b"]),
])
def test_invalid_configuration_rejected_before_open(option, value):
    options = dict(library="unused", node="receiver", bind="127.0.0.1:0", actor_path="/test",
                   tls_dir="tls", allowed_peers=["peer"], initial=b"", max_state_bytes=3,
                   transition=lambda state, msg: state)
    options[option] = value
    with pytest.raises((ValueError, TypeError)):
        inbox.durable_inbox("state", **options)


@pytest.mark.parametrize("result", [b"", b"\0a\0"])
def test_callback_copies_binary_values(result):
    committed = []

    class Library:
        @staticmethod
        def pl_inbox_set_state(update, next_state):
            committed.append(next_state.copy())
            return 0

    def apply(state, message):
        assert state == b"\0"
        assert message == ("peer", "session", "codec", b"a\0b", 83)
        return result

    view = inbox._Bytes.view
    message = inbox._Message(view(b"peer"), view(b"session"), view(b"codec"), view(b"a\0b"), 83)
    callback = inbox._callback(Library(), apply, 3)
    assert callback(view(b"\0"), c.pointer(message), None, None) == 0
    assert committed == [result]


@pytest.mark.parametrize("mode", ["legacy", "plain", "traced", "read-error"])
@pytest.mark.parametrize("refused", [False, True])
def test_transaction_identity_is_scoped_to_business_callback(mode, refused):
    outer = TraceParent(bytes([3]) * 16, bytes([4]) * 8)
    transaction = TraceParent(bytes([7]) * 16, bytes([9]) * 8)
    calls = []
    commits = []

    class Library:
        def pl_inbox_set_state(self, update, state):
            commits.append(state.copy())
            return 0

    lib = Library()
    if mode != "legacy":
        def read(update, identity):
            if mode == "traced":
                identity[:] = transaction.trace_id + transaction.span_id + bytes([8]) * 8
            return -7 if mode == "read-error" else 0
        lib.pl_inbox_transition_trace_v1 = read

    def transition(state, message):
        calls.append(current_parent())
        if refused:
            raise ValueError("business refusal")
        return b"next"

    view = inbox._Bytes.view
    message = inbox._Message(view(b"node"), view(b"s"), view(b"key"), view(b"x"), 1)
    with parent_scope(outer):
        result = inbox._callback(lib, transition, 4)(view(b""), c.pointer(message), None, None)
        assert current_parent() == outer
    if mode == "read-error":
        assert calls == []
    else:
        assert calls == [transaction if mode == "traced" else None]
    success = mode != "read-error" and not refused
    assert result == (0 if success else -1)
    assert commits == ([b"next"] if success else [])
