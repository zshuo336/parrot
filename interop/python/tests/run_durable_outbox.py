# SPDX-License-Identifier: AGPL-3.0-only
"""Python sender process used by the authenticated Rust inbox recovery gate."""
from pathlib import Path
import signal
import sys

from parrot_protocol.durable import OutboxError, OutboxStatus, durable_outbox
from parrot_protocol.trace import TraceParent, parent_scope


def run(library, root, port, phase):
    def sender(session="ledger"):
        return durable_outbox(root/"wal", library=library, source="reader.test",
                              peer=f"tcp://rust.test@127.0.0.1:{port}", actor_path="/user/counter",
                              session=session, tls_dir=root/"client-tls")

    if phase == "inspect":
        try:
            with sender("different-stream"):
                raise AssertionError("reopened WAL with different session")
        except OutboxError as error:
            assert error.code == -1
    with sender() as box:
        def first(trace, span):
            with parent_scope(TraceParent(bytes([trace, 0]) * 8, bytes([span, 0]) * 4)):
                return box.submit("first", "counter:add", b"\x07")

        if phase == "commit":
            assert first(7, 8) == 1
            try:
                box.wait(1, timeout_ms=150)
            except TimeoutError:
                pass
            else:
                raise AssertionError("received confirmation after receiver exit")
            assert box.status() == OutboxStatus(1, 0)
            assert first(17, 18) == 1
            (root/"pending").touch()
            while True:
                signal.pause()
        elif phase == "recover":
            box.wait(1, timeout_ms=10000)
            assert first(17, 18) == 1
            try:
                box.submit("first", "counter:add", b"\x03")
            except OutboxError as error:
                assert error.code == -5
            else:
                raise AssertionError("accepted conflicting request identity")
            assert box.submit("second", "counter:add", b"\x03") == 2
            box.wait(2, timeout_ms=10000)
        elif phase != "inspect":
            raise ValueError(phase)
        assert box.status() == OutboxStatus(2, 2)
        try:
            box.wait(3, timeout_ms=10)
        except OutboxError as error:
            assert error.code == -1
        else:
            raise AssertionError("confirmed unknown sequence")
    try:
        box.status()
    except OutboxError as error:
        assert error.code == -2
    else:
        raise AssertionError("closed handle still usable")


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("outbox verification requires Python assertions")
    run(sys.argv[1], Path(sys.argv[2]), int(sys.argv[3]), sys.argv[4])
