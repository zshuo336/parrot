# SPDX-License-Identifier: AGPL-3.0-only
"""Local Parrot Wire client for the LiveKit bridge."""
import asyncio

from parrot_protocol import admin_v2, wire
from parrot_protocol.loopback_client import check, exchange


async def admin(port, command):
    frame = wire.Frame(wire.FT_SYSTEM_EVENT, command['req_id'], '/reply', '',
                       admin_v2.encode_admin_cmd_v2(command))
    reply = await asyncio.wait_for(exchange(port, frame), 50)
    check(reply.ft == wire.FT_SYSTEM_EVENT, 'missing admin reply')
    result = admin_v2.decode_admin_reply_v2(reply.payload)
    check(result['req_id'] == command['req_id'], 'wrong admin receipt')
    return result
