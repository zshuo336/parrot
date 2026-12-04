# SPDX-License-Identifier: AGPL-3.0-only
"""Exercise the listening gateway's socket and handler retirement in a child process."""
import json
import os
from pathlib import Path
import sys
import time

from parrot_protocol.ray_gw import ParrotDispatcher, RayAdminState, _ComponentRuntime, _GatewayResources, _serve_network, serve
from parrot_protocol.ray_startup import graceful_sigterm
from parrot_protocol.trace import current_parent
from parrot_protocol.trace_recording import TraceConfig, TraceExportConfig


def main():
    root, endpoint, phase = Path(sys.argv[1]), sys.argv[2], sys.argv[3]
    dispatcher = ParrotDispatcher()

    def journal(line):
        with (root / 'ledger.log').open('a') as ledger:
            ledger.write(line + '\n')
            ledger.flush()
            os.fsync(ledger.fileno())

    @dispatcher.handler('bin:example.ReplayCount#v1')
    def count(key, payload):
        assert current_parent() is not None and payload == b'\x0e'
        if phase == 'ray-graceful':
            (root / 'worker.pid').write_text(str(os.getpid()))
        journal('entered 7')
        if phase in ('reply', 'kill-after'):
            journal('committed 7')
        if phase != 'reply':
            (root / 'barrier').touch()
            deadline = time.monotonic() + 15
            while not (root / 'release').exists():
                if time.monotonic() >= deadline:
                    raise TimeoutError('test business barrier')
                time.sleep(0.01)
        if phase in ('graceful', 'ray-graceful', 'kill-before'):
            journal('committed 7')
        return key, payload

    config = TraceConfig(service_name='exit-receiver', export=TraceExportConfig(endpoint))
    if phase == 'ray-graceful':
        import ray
        sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
        from ray_test_cluster import owned_ray_cluster
        with graceful_sigterm(), owned_ray_cluster(ray, evidence=root / 'cluster'):
            try:
                serve(0, dispatcher, trace_config=config)
            except KeyboardInterrupt:
                pass
        cluster = json.loads((root / 'cluster/cluster-retirement.json').read_bytes())
        worker_pid = int((root / 'worker.pid').read_text())
        assert worker_pid != os.getpid() and cluster['ok'] and not cluster['errors']
        (root / 'receiver.json').write_text(json.dumps(dict(
            driver_pid=os.getpid(), worker_pid=worker_pid, cluster=cluster), indent=2))
        return

    state = RayAdminState()
    runtime = _ComponentRuntime(dispatcher, trace_config=config)
    state.local_runtime = runtime
    resources = _GatewayResources(None, state)
    with graceful_sigterm():
        try:
            _serve_network(0, dispatcher, None, None, state, None)
        except KeyboardInterrupt:
            pass
        finally:
            resources.close()
            receipt = runtime.trace_finish(5)
    assert receipt['complete'] and receipt['exported'] == 1
    assert state.ask_admission.pending == state.ask_admission.bytes == 0
    (root / 'receiver.json').write_text(json.dumps(receipt, indent=2))


if __name__ == '__main__':
    if not __debug__:
        raise RuntimeError('Python assertions required')
    main()
