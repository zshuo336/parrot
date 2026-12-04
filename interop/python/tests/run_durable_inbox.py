# SPDX-License-Identifier: AGPL-3.0-only
"""Real Python receiver for the mTLS lost-receipt and restart test."""
import os
import json
import sys
import time
from pathlib import Path

from parrot_protocol.inbox import InboxError, InboxSnapshot, durable_inbox
from parrot_protocol.trace import current_parent


def run(library, root, phase):
    def transition(state, message):
        parent = current_parent()
        row = dict(session=message.session, sequence=message.sequence, previous=state[0],
                   value=message.payload[0], trace=parent.trace_id.hex().upper() if parent else None,
                   span=parent.span_id.hex().upper() if parent else None)
        with (root / f"python-{phase}.jsonl").open("a", encoding="utf-8") as journal:
            print(json.dumps(row), file=journal, flush=True)
            os.fsync(journal.fileno())
        if message.source != "rust.test":
            (root / "guest-called").touch()
            raise ValueError("unexpected sender")
        if message.session == "bad-transition":
            if message.payload == bytes([1]):
                return None
            if message.payload == bytes([2]):
                return bytes(2)
            if message.payload == bytes([3]):
                raise ValueError("business refusal")
            raise SystemExit(1)
        assert message.session == "ledger" and message.type_key == "counter:add"
        if phase in ("commit", "admit"):
            assert message.sequence == 1
            (root / "in-handler").touch()
            while phase == "admit" or not (root / "disconnected").exists():
                time.sleep(0.005)
        elif phase == "recover-admit" and message.sequence == 1:
            assert not (root / "port").exists()
            try:
                manager.snapshot()
            except InboxError as error:
                assert error.code == -2
            else:
                raise AssertionError("snapshot exposed a partially opened inbox")
        else:
            assert message.sequence == 2, "duplicate handler invocation"
        return bytes([state[0] + message.payload[0]])

    manager = durable_inbox(
        root / "inbox", library=library, node="cpp.test", bind="127.0.0.1:0",
        actor_path="/counter", tls_dir=root / "tls", allowed_peers=["rust.test"],
        initial=b"\x00", transition=transition, max_state_bytes=1,
    )
    with manager as box:
        expected = {"commit": (bytes([0]), 0), "admit": (bytes([0]), 0),
                    "recover": (bytes([7]), 1), "recover-admit": (bytes([7]), 1),
                    "inspect": (bytes([10]), 2)}
        assert box.snapshot() == expected[phase], "recovered business state or revision differs"
        if phase != "inspect":
            temporary = root / "port.tmp"
            temporary.write_text(str(box.port))
            temporary.replace(root / "port")
            if phase == "admit":
                while not (root / "disconnected").exists():
                    time.sleep(0.005)
                assert box.snapshot() == InboxSnapshot(bytes([0]), 0)
                os._exit(86)
            if phase == "commit":
                while box.snapshot().revision == 0:
                    time.sleep(0.005)
                assert box.snapshot() == InboxSnapshot(bytes([7]), 1)
                os._exit(86)
            while not (root / "finish").exists():
                time.sleep(0.005)
            assert box.snapshot() == InboxSnapshot(bytes([10]), 2)
        assert not (root / "guest-called").exists()
    try:
        box.snapshot()
    except InboxError as error:
        assert error.code == -2
    else:
        raise AssertionError("closed receiver still usable")


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("inbox verification requires Python assertions")
    run(sys.argv[1], Path(sys.argv[2]), sys.argv[3])
