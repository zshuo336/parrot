# SPDX-License-Identifier: AGPL-3.0-only
"""Persistent Python Wire sessions for the ledger benchmark."""
import asyncio
import json
import re
import sys
import time
from contextlib import AsyncExitStack
from pathlib import Path

from parrot_protocol import wire
from parrot_protocol.loopback_client import session

TARGET = "/jvm/user/version-ledger"


async def write_entries(connection, node, entries, first_index, origin, target):
    writer, receive = connection
    windows = []
    for index, value in enumerate(entries, first_index):
        cid = index + 2
        payload = bytes([value])
        before = time.perf_counter_ns()
        body = wire.with_reply_to_prefix(node + "/lite", payload)
        writer.write(wire.build_frame(wire.FT_ASK, cid, target, "bin:append", body))
        await writer.drain()
        reply = await receive()
        if (reply.ft != wire.FT_REPLY or reply.cid != cid or
                reply.type_key != "bin:accepted" or reply.payload != payload):
            raise ValueError(f"wrong append receipt for {node} at request {cid}")
        if origin is not None:
            windows.append((before - origin, time.perf_counter_ns() - origin))
    return windows


async def measure(port, inputs, warmup, writers, target=TARGET):
    async with AsyncExitStack() as stack:
        streams = []
        for lane in range(writers):
            node = f"ledger-writer-{lane}"
            conn = await stack.enter_async_context(session(port, node_id=node))
            streams.append((conn, node))
        await asyncio.gather(*(write_entries(conn, node, inputs[lane:warmup:writers], 0, None, target)
                               for lane, (conn, node) in enumerate(streams)))
        start = time.perf_counter_ns()
        windows = await asyncio.gather(*(
            write_entries(conn, node, inputs[warmup + lane::writers], warmup // writers, start, target)
            for lane, (conn, node) in enumerate(streams)))
        elapsed = time.perf_counter_ns() - start
    return dict(elapsed_ns=elapsed, windows_ns=windows, connections=len(streams),
                samples_ns=[end - begin for lane in windows for begin, end in lane],
                client_peak_kib=int(re.search(r"^VmHWM:\s+(\d+) kB$", Path("/proc/self/status").read_text(), re.M)[1]))


if __name__ == "__main__":
    port, source, warmup, *lanes = sys.argv[1:]
    result = asyncio.run(asyncio.wait_for(
        measure(int(port), Path(source).read_bytes(), int(warmup), int(lanes[0]) if lanes else 1,
                lanes[1] if len(lanes) > 1 else TARGET), 60))
    print(json.dumps(result))
