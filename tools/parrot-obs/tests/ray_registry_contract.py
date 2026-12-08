# SPDX-License-Identifier: AGPL-3.0-only
"""Actual Ray worker deployment survives client retirement and stops by receipt."""
from contextlib import contextmanager
from pathlib import Path
import socket
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT / 'interop/python'))
from parrot_protocol import admin_v2, wire
from gateway_contract import expect, receive_frame, require


@contextmanager
def client(port):
    with socket.create_connection(('127.0.0.1', port), timeout=20) as sock:
        decoder = wire.FrameDecoder()
        sequence = 0

        def exchange(kind, path='', key='', payload=b''):
            nonlocal sequence
            sequence += 1
            sock.sendall(wire.build_frame(kind, sequence, path, key, payload))
            frame = receive_frame(sock, decoder)
            expect('Wire correlation ID', frame.cid, sequence)
            return frame

        hello = exchange(wire.FT_HANDSHAKE, key='__handshake__',
                         payload=wire.handshake_body('registry-contract'))
        expect('handshake reply', hello.ft, wire.FT_HANDSHAKE_ACK)

        def admin(kind, **fields):
            request = sequence + 1
            frame = exchange(wire.FT_SYSTEM_EVENT, path='admin', payload=
                admin_v2.encode_admin_cmd_v2({'kind':kind, 'req_id':request, **fields}))
            expect('admin frame', frame.ft, wire.FT_SYSTEM_EVENT)
            reply = admin_v2.decode_admin_reply_v2(frame.payload)
            expect('admin request ID', reply['req_id'], request)
            return reply

        yield admin, exchange


def check_ray_registry(port):
    with tempfile.TemporaryDirectory(prefix='parrot-registry-component-') as temporary:
        Path(temporary, 'registry_contract_component.py').write_text('''from parrot_protocol.ray_gw import ParrotDispatcher

def parrot_entry(ctx):
    dispatcher = ParrotDispatcher()
    @dispatcher.handler("bin:registry:Echo")
    def echo(key, payload):
        return key, payload + b"-worker"
    return dispatcher
''')
        component = {'name':'registry-contract', 'version':'1', 'artifact': {
            'kind':'pymodule', 'module':'registry_contract_component',
            'uri':Path(temporary).as_uri()}, 'instances':{'kind':'singleton'}, 'config':None}
        with client(port) as (admin, _):
            expect('deployment', admin('deploy', component=component)['kind'], 'deployed')
            measured = admin('measured_metrics')['metrics']
            epoch = measured['epoch']
            require(epoch, 'empty metrics epoch')
            expect('process kind', measured['process_kind'], 'python_threads')
            expect('deployed component count', measured['snapshot']['components'], 1)
        with client(port) as (admin, exchange):
            expect('deployed state', admin('status', path_prefix='/user/registry-contract')['states'], [
                {'path':'/user/registry-contract', 'state':'running', 'version':'1'}])
            measured = admin('measured_metrics')['metrics']
            expect('epoch after reconnect', measured['epoch'], epoch)
            deadline = time.monotonic() + 5
            while measured['snapshot']['connections'] != 1 and time.monotonic() < deadline:
                time.sleep(0.01)
                measured = admin('measured_metrics')['metrics']
            expect('live connections', measured['snapshot']['connections'], 1)
            expect('RSS availability', bool(measured['available'] & (1 << 15)), sys.platform == 'linux')
            sample = admin('metrics')['snapshot']
            expect('registry counts', (sample['components'], len(sample['component_states'])), (1, 1))
            frame = exchange(wire.FT_ASK, path='/user/registry-contract', key='bin:registry:Echo', payload=wire.with_reply_to_prefix('/test/replies', b'alive'))
            expect('worker reply', (frame.ft, frame.payload, frame.path),
                   (wire.FT_REPLY, b'alive-worker', '/test/replies'))
            expect('duplicate deployment', admin('deploy', component=component)['kind'], 'failed')
            expect('stop receipt', admin('stop', path_prefix='/user/registry-contract')['kind'], 'stopped')
            # The stop receipt must precede this request after remote unmount.
            frame = exchange(wire.FT_ASK, path='/user/registry-contract', key='bin:registry:Echo', payload=wire.with_reply_to_prefix('/test/replies', b'stopped'))
            expect('stopped actor reply', (frame.ft, frame.path), (wire.FT_REPLY_ERR, '/test/replies'))
            expect('stopped actor error', wire.decode_err_payload(frame.payload)[0], wire.ERR_ACTOR_NOT_FOUND)
            expect('component count after stop', admin('metrics')['snapshot']['components'], 0)
        with client(port) as (admin, _):
            expect('status after stop', admin('status', path_prefix='/user/registry-contract')['code'],
                   admin_v2.ERR_COMPONENT_NOT_FOUND)
            expect('deployment', admin('deploy', component=component)['kind'], 'deployed')
            drain = admin('drain', path_prefix='/user/registry-contract', timeout_ms=5000)
            expect('drain receipt', drain, {'kind':'drained', 'req_id':4, 'drained':1, 'aborted':0})
        print('RAY_REGISTRY_OK: actual worker, reconnect, metrics, business ASK, duplicate rejection, stop receipt and redeploy/drain', flush=True)


if __name__ == '__main__':
    check_ray_registry(int(sys.argv[1]))
