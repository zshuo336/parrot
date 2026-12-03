# SPDX-License-Identifier: AGPL-3.0-only
import ctypes as c

import pytest

from parrot_protocol import inbox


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
