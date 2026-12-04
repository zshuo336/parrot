# SPDX-License-Identifier: AGPL-3.0-only
"""Complete v1 replay capture for one protected loopback client connection."""
import asyncio
from contextlib import asynccontextmanager
import json
import os
import time

from . import wire


async def _io(operation, *args):
    # A cancelled executor wait does not stop the thread. Keep ownership until
    # it finishes before closing the descriptor or returning to the caller.
    work = asyncio.create_task(asyncio.to_thread(operation, *args))
    cancelled = None
    while not work.done():
        try:
            await asyncio.shield(work)
        except asyncio.CancelledError as exc:
            cancelled = exc
    result = work.result()
    if cancelled is not None:
        raise cancelled
    return result


class _Capture:
    MAX_BYTES = 64 * 1024 * 1024
    MAX_LINE = 40 * 1024 * 1024
    MAX_RECORDS = 100_000

    def __init__(self, local, peer):
        self.local = local
        self.peer = peer
        self.file = None
        self.seq = 0
        self.size = 0
        self.started = time.monotonic_ns()

    def _line(self, entry):
        line = (json.dumps(entry, separators=(",", ":"), ensure_ascii=False) + "\n").encode()
        if len(line) > self.MAX_LINE or self.size + len(line) > self.MAX_BYTES:
            raise ValueError("protected capture byte limit exceeded")
        self.file.write(line)
        self.size += len(line)

    def start(self, path):
        self.file = open(path, "xb", opener=lambda name, flags: os.open(name, flags, 0o600))
        if os.name == "posix":
            import fcntl
            fcntl.flock(self.file, fcntl.LOCK_EX | fcntl.LOCK_NB)
        self._line({"start": {"version": 1}})

    def _record(self, frame, direction, elapsed):
        if self.seq >= self.MAX_RECORDS:
            raise ValueError("protected capture record count exceeded")
        if direction == "tx":
            frame = wire._parse_body(frame[4:])
        self._line({"frame": dict(seq=self.seq, cid=frame.cid, dir=direction, frame_type=frame.ft,
                                  path=frame.path, type_key=frame.type_key, payload_hex=frame.payload.hex(),
                                  wire=dict(connection=1, local_node=self.local, peer_node=self.peer,
                                            scheme="tcp", elapsed_micros=elapsed, version=wire.WIRE_VERSION,
                                            flags=frame.flags, hop_count=frame.hop_count,
                                            hop_limit=frame.hop_limit, wire_seq=frame.sequence))})
        self.seq += 1

    async def observe(self, frame, direction):
        elapsed = (time.monotonic_ns() - self.started) // 1000
        await _io(self._record, frame, direction, elapsed)

    def finish(self):
        self.file.flush()
        end_of_frames = self.file.tell()
        try:
            self._line({"end": dict(written=self.seq, stats=dict(observed=self.seq, queued=self.seq, lost=0),
                                    complete=True)})
            self.file.flush()
            os.fsync(self.file.fileno())
        except OSError:
            self.file.truncate(end_of_frames)
            raise


@asynccontextmanager
async def recording(path, local, protection):
    if path is None:
        yield None
        return
    if protection is None:
        raise ValueError("record_to requires Wire protection")
    capture = _Capture(local, protection.peer_node)
    try:
        await _io(capture.start, path)
        yield capture
        await _io(capture.finish)
    finally:
        if capture.file is not None:
            await _io(capture.file.close)
