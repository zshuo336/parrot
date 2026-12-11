# SPDX-License-Identifier: AGPL-3.0-only
"""Verify direct mTLS traffic across two physical hosts, including hub replacement."""
import argparse
import asyncio
from contextlib import AsyncExitStack, asynccontextmanager
import ipaddress
import json
import os
from pathlib import Path, PurePosixPath
import secrets
import shlex
import sys
import time

from cross_host_side import nodes


@asynccontextmanager
async def endpoint(command, env=None):
    process = await asyncio.create_subprocess_exec(
        *command, env=env, stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE)
    try:
        yield process
    finally:
        process.stdin.close()
        try:
            code = await asyncio.wait_for(process.wait(), 40)
        except asyncio.TimeoutError:
            process.kill()
            await process.wait()
            raise
        if code and sys.exc_info()[0] is None:
            raise RuntimeError(f"test agent exited {code}")


async def reply(proc):
    line = await asyncio.wait_for(proc.stdout.readline(), 150)
    if not line:
        raise RuntimeError("test agent closed before acknowledging the phase")
    return json.loads(line)


async def ask(proc, op, **fields):
    proc.stdin.write((json.dumps(dict(op=op, **fields)) + "\n").encode())
    await proc.stdin.drain()
    return await reply(proc)


def record(phase, **fields):
    print(json.dumps(dict(phase=phase, **fields)), flush=True)


async def exercise(args):
    source = Path(__file__).resolve()
    remote_root = PurePosixPath(args.remote_root)
    remote = ["env", "PYTHONDONTWRITEBYTECODE=1", f"PYTHONPATH={remote_root}/interop/python", "python3",
              str(remote_root / "tools/federation-lab/tests/folded/cross_host_side.py"),
              args.remote_bin, "b", str(args.remote_nodes)]
    local = [sys.executable, str(source.with_name("cross_host_side.py")), str(args.local_bin.resolve()),
             "a", str(args.local_nodes)]
    ssh = ["ssh", "-T", "-oBatchMode=yes", "-p", str(args.port), "--", args.ssh, shlex.join(remote)]
    env = dict(os.environ, PYTHONPATH=str(source.parents[4] / "interop/python"), PYTHONDONTWRITEBYTECODE="1")
    async with AsyncExitStack() as stack:
        a = await stack.enter_async_context(endpoint(local, env))
        b = await stack.enter_async_context(endpoint(ssh))
        cert_a, cert_b = await asyncio.gather(reply(a), reply(b))
        if cert_a["ca"] == cert_b["ca"]:
            raise RuntimeError("expected independent host test authorities")
        await asyncio.gather(ask(a, "trust", ca=cert_b["ca"]), ask(b, "trust", ca=cert_a["ca"]))
        hub_a, *workers_a = nodes("a", args.local_nodes)
        _, *workers_b = nodes("b", args.remote_nodes)
        addr_a = (await ask(a, "hub", bind=f"{args.bind}:0", seeds=[]))["endpoint"]
        seeds = [hub_a + "=" + addr_a]
        hub_b = await ask(b, "hub", bind="127.0.0.1:0", seeds=seeds)
        counts = await asyncio.gather(ask(a, "workers"), ask(b, "workers"))
        if counts != [len(workers_a), len(workers_b)]:
            raise RuntimeError(f"wrong worker counts {counts}")
        record("started", local_sha256=cert_a["sha256"], remote_sha256=cert_b["sha256"], workers=counts)

        async def routes(phase):
            ia, ib = await asyncio.gather(ask(a, "inventory"), ask(b, "inventory"))
            if ia["external"][1] != addr_a or ib["external"][2] != addr_a:
                raise RuntimeError(f"hub sockets do not match listener: {ia['external']}, {ib['external']}")
            record(phase + "_sessions", local=ia, remote=ib)
            gen = secrets.token_hex(16)
            visibility = await asyncio.gather(ask(a, "reachable", targets=workers_b, generation=gen),
                                              ask(b, "reachable", targets=workers_a, generation=gen))
            if [v["count"] for v in visibility] != counts[::-1]:
                raise RuntimeError(f"incomplete {phase} route verification")
            writes = await asyncio.gather(ask(a, "write", targets=workers_b, generation=gen),
                                          ask(b, "write", targets=workers_a, generation=gen))
            reads = await asyncio.gather(ask(b, "read", targets=workers_b, generation=gen),
                                         ask(a, "read", targets=workers_a, generation=gen))
            if writes != counts[::-1] or reads != writes:
                raise RuntimeError(f"unexpected {phase} receipts: {writes}, {reads}")
            record(phase + "_receipts", visibility=visibility, writes=writes, reads=reads)
            return gen

        initial = await routes("initial")
        if await ask(b, "stop_hub") != hub_b["pid"]:
            raise RuntimeError("wrong hub stopped")
        # Both sides can still read the earlier generation locally. A refusal at
        # the remote boundary alone would also be consistent with a blanket outage.
        refused_key = secrets.token_hex(16)
        refusals, remote_reads = await asyncio.gather(
            ask(a, "unreachable", targets=[workers_b[-1]], generation=refused_key),
            ask(b, "read", targets=workers_b, generation=initial))
        local_reads = await ask(a, "read", targets=workers_a, generation=initial)
        if refusals != 1 or remote_reads != len(workers_b) or local_reads != len(workers_a):
            raise RuntimeError("incomplete outage controls")
        record("outage", refused=refusals, local_reads=[local_reads, remote_reads])
        start = time.monotonic()
        replacement = await ask(b, "hub", bind=hub_b["endpoint"], seeds=seeds)
        if replacement["endpoint"] != hub_b["endpoint"] or replacement["pid"] == hub_b["pid"]:
            raise RuntimeError("replacement hub must have a new PID at the original listener")
        await routes("recovered")
        elapsed = time.monotonic() - start
        if await ask(b, "missing", targets=[workers_b[-1]], generation=refused_key) != 1:
            raise RuntimeError("missing destination check after refused write")
        record("complete", refused_key_absent=True, old_pid=hub_b["pid"], new_pid=replacement["pid"],
               restart_to_all_readbacks_s=elapsed)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--ssh", required=True)
    parser.add_argument("--port", type=int, default=22)
    parser.add_argument("--bind", required=True, type=ipaddress.IPv4Address,
                        help="local IPv4 address reachable directly from the remote host")
    parser.add_argument("--local-bin", required=True, type=Path)
    parser.add_argument("--remote-root", required=True, help="remote checkout with the same test scripts")
    parser.add_argument("--remote-bin", required=True)
    parser.add_argument("--local-nodes", type=int, default=2)
    parser.add_argument("--remote-nodes", type=int, default=2)
    args = parser.parse_args()
    if args.bind.is_loopback or args.bind.is_unspecified or not all(
            2 <= n <= 200 for n in (args.local_nodes, args.remote_nodes)):
        parser.error("use a routable local address and 2..200 nodes per host")
    asyncio.run(exercise(args))
