# SPDX-License-Identifier: AGPL-3.0-only
"""Hold an admitted handler across the Rust caller's cancellation and disconnect."""
import json
from pathlib import Path
import socket
import sys
import threading
import time

from parrot_protocol.ray_gw import ParrotDispatcher, RayAdminState, _ComponentRuntime, _serve_connection_guarded
from parrot_protocol.trace import current_parent
from parrot_protocol.trace_recording import TraceConfig, TraceExportConfig


def main():
    root = Path(sys.argv[1])
    release = threading.Event()
    dispatcher = ParrotDispatcher()

    @dispatcher.handler('bin:example.ReplayCount#v1')
    def count(key, payload):
        identity = current_parent()
        assert identity is not None and payload == b'\x0e'
        with (root / 'ledger.log').open('a') as ledger:
            ledger.write('entered 7\n')
            ledger.flush()
            if not release.wait(15):
                raise TimeoutError('receiver business gate')
            ledger.write('committed 7\n')
        return key, payload

    state = RayAdminState()
    owner = _ComponentRuntime(dispatcher, trace_config=TraceConfig(
        service_name='cancel-receiver', export=TraceExportConfig(sys.argv[2])))
    state.local_runtime = owner
    try:
        with socket.socket() as listener:
            listener.bind(('127.0.0.1', 0))
            listener.listen(1)
            listener.settimeout(15)
            (root / 'ready.tmp').write_text(f'127.0.0.1:{listener.getsockname()[1]}')
            (root / 'ready.tmp').replace(root / 'ready')
            with listener.accept()[0] as sock:
                _serve_connection_guarded(sock, dispatcher, None, None, state)
        state.ask_admission.seal()
        before = owner.trace_finish(0.05)
        assert before['closed'] and before['active'] == 1 and not before['ok'], before
        assert (root / 'ledger.log').read_text() == 'entered 7\n'
        release.set()
        state.ask_admission.wait(time.monotonic() + 5)
        after = owner.trace_finish(5)
        assert after['complete'] and after['exported'] == 1 and after['active'] == 0
        assert state.ask_admission.pending == state.ask_admission.bytes == 0
        (root / 'receiver.json').write_text(json.dumps(dict(before=before, after=after,
            pending_asks=state.ask_admission.pending, pending_bytes=state.ask_admission.bytes), indent=2))
    finally:
        release.set()
        state.management.close(time.monotonic() + 5)
        owner.trace_finish(5)


if __name__ == '__main__':
    if not __debug__:
        raise RuntimeError('Python assertions required')
    main()
