# SPDX-License-Identifier: AGPL-3.0-only
"""Forward counter requests from the Rust client to a separately owned Rust host."""
import asyncio
import json
from pathlib import Path
import socket
import sys
import time

from parrot_protocol import wire
from parrot_protocol.loopback_client import exchange
from parrot_protocol.ray_gw import (
    ParrotDispatcher, RayAdminState, _ComponentRuntime, _serve_connection_guarded,
)
from parrot_protocol.trace_recording import TraceConfig, TraceExportConfig


def main():
    root, destination_port, endpoint, rate = sys.argv[1:]
    root = Path(root)
    dispatcher = ParrotDispatcher()

    @dispatcher.handler('bin:example.ReplayCount#v1')
    def forward(key, payload):
        request = wire.Frame(wire.FT_ASK, 2, '/user/counter', key,
                             wire.with_reply_to_prefix('/relay', payload))
        reply = asyncio.run(asyncio.wait_for(exchange(int(destination_port), request,
                                                      node_id='sampling-relay'), 5))
        if reply.ft != wire.FT_REPLY:
            raise RuntimeError('downstream counter rejected request')
        return reply.type_key, reply.payload

    state = RayAdminState()
    state.local_runtime = _ComponentRuntime(dispatcher, trace_config=TraceConfig(
        service_name='sampling-relay', sample_per_million=int(rate),
        export=TraceExportConfig(endpoint)))
    with socket.socket() as listener:
        listener.bind(('127.0.0.1', 0))
        listener.listen(1)
        listener.settimeout(15)
        (root / 'relay-ready.tmp').write_text(f'127.0.0.1:{listener.getsockname()[1]}')
        (root / 'relay-ready.tmp').replace(root / 'relay-ready')
        peer, _ = listener.accept()
        _serve_connection_guarded(peer, dispatcher, None, None, state)
    deadline = time.monotonic() + 10
    state.management.close(deadline)
    state.ask_admission.seal()
    state.ask_admission.wait(deadline)
    receipt = state.local_runtime.trace_finish()
    (root / 'relay-receipt.json').write_text(json.dumps(receipt, indent=2))
    if not receipt['ok']:
        raise RuntimeError('relay trace export did not drain')


if __name__ == '__main__':
    main()
