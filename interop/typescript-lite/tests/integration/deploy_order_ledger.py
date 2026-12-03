# SPDX-License-Identifier: AGPL-3.0-only
"""Deploy the version-matrix test component on the gateway's real admin port."""
import asyncio
from pathlib import Path
import sys

sys.path.insert(0, str(Path(__file__).resolve().parents[3] / "python"))
from parrot_protocol import admin_v2, wire
from parrot_protocol.loopback_client import exchange


async def deploy(port):
    component = dict(name="version-ledger", version="1", instances=dict(kind="singleton"),
                     artifact=dict(kind="jvm", main_class="parrot.protocol.jvm.VersionOrderLedger"))
    body = admin_v2.encode_admin_cmd_v2(dict(kind="deploy", req_id=2, component=component))
    request = wire.Frame(wire.FT_SYSTEM_EVENT, 2, "", "", body)
    frame = await exchange(port, request, node_id="version-ledger-admin")
    if frame.ft != wire.FT_SYSTEM_EVENT:
        raise RuntimeError(f"unexpected admin reply frame {frame.ft}")
    reply = admin_v2.decode_admin_reply_v2(frame.payload)
    if reply != dict(kind="deployed", req_id=2, instances=["/user/version-ledger"]):
        raise RuntimeError(f"ledger deployment failed: {reply}")


if __name__ == "__main__":
    asyncio.run(asyncio.wait_for(deploy(int(sys.argv[1])), timeout=10))
