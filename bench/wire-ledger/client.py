# SPDX-License-Identifier: AGPL-3.0-only
"""Sequential Python Wire client for the JVM ledger benchmark."""
import asyncio
import json
import resource
import sys
import time
from pathlib import Path

from parrot_protocol import wire
from parrot_protocol.loopback_client import session

TARGET = "/jvm/user/version-ledger"
NODE = "ledger-writer"


async def ask(writer, receive, cid, key, value):
    body = wire.with_reply_to_prefix(NODE + "/lite", value)
    writer.write(wire.build_frame(wire.FT_ASK, cid, TARGET, key, body))
    await writer.drain()
    reply = await receive()
    if reply.ft != wire.FT_REPLY or reply.cid != cid or reply.type_key != "bin:accepted":
        raise ValueError(f"unexpected append receipt at request {cid}")
    return reply.payload


async def measure(port, inputs, warmup):
    samples = []
    async with session(port, node_id=NODE) as (writer, receive):
        for index, value in enumerate(inputs):
            payload = bytes([value])
            if index == warmup:
                start = time.perf_counter_ns()
            before = time.perf_counter_ns()
            if await ask(writer, receive, index + 2, "bin:append", payload) != payload:
                raise ValueError(f"wrong acknowledged byte at request {index}")
            if index >= warmup:
                samples.append(time.perf_counter_ns() - before)
        elapsed = time.perf_counter_ns() - start
    return dict(elapsed_ns=elapsed, samples_ns=samples,
                client_peak_kib=resource.getrusage(resource.RUSAGE_SELF).ru_maxrss)


if __name__ == "__main__":
    port, source, warmup = sys.argv[1:]
    result = asyncio.run(asyncio.wait_for(measure(int(port), Path(source).read_bytes(), int(warmup)), 60))
    print(json.dumps(result))
