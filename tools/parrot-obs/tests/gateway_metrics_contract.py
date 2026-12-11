# SPDX-License-Identifier: AGPL-3.0-only
"""Read actual gateway producers from Python and reconcile complete Wire traffic."""
from contextlib import contextmanager
from pathlib import Path
import socket
import sys
import time

ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT / 'interop/python'))
from parrot_protocol import admin_v2, wire
from gateway_contract import expect, receive_frame, require


@contextmanager
def client(port):
    with socket.create_connection(('127.0.0.1', port), timeout=10) as sock:
        decoder = wire.FrameDecoder()
        sequence = 0

        def exchange(kind, *, payload=b'', path='', key=''):
            nonlocal sequence
            sequence += 1
            encoded = wire.build_frame(kind, sequence, path, key, payload)
            sock.sendall(encoded)
            frame = receive_frame(sock, decoder)
            if kind != wire.FT_HANDSHAKE:
                expect('Wire correlation ID', frame.cid, sequence)
            return frame, len(encoded), len(frame.encode())

        hello, _, _ = exchange(wire.FT_HANDSHAKE, payload=wire.handshake_body('gateway-metrics-contract'))
        expect('handshake reply', hello.ft, wire.FT_HANDSHAKE_ACK)
        peer = wire.decode_handshake(hello.payload, acknowledgement=True)
        require(peer['capabilities'] & wire.CAPS_MEASURED_METRICS, 'gateway did not advertise measured metrics')

        def sample():
            request_id = sequence + 1
            request = admin_v2.encode_admin_cmd_v2({'kind': 'measured_metrics', 'req_id': request_id})
            response, sent, received = exchange(wire.FT_SYSTEM_EVENT, payload=request, path='admin')
            expect('admin frame', response.ft, wire.FT_SYSTEM_EVENT)
            reply = admin_v2.decode_admin_reply_v2(response.payload)
            expect('admin request ID', reply['req_id'], request_id)
            expect('admin reply', reply['kind'], 'measured_metrics')
            return reply['metrics'], sent, received

        yield sample, exchange


def check_gateway_metrics(port, process_kind, label):
    with client(port) as (sample, exchange):
        before, _, snapshot_bytes = sample()
        expect('Linux metric availability', before['available'], admin_v2.METRICS_ALL)
        require(before['epoch'], 'empty metrics epoch')
        expect('process kind', before['process_kind'], process_kind)
        require(before['snapshot']['processes'] > 0, 'process count must be positive')
        require(before['snapshot']['memory_rss'] > 0, 'RSS must be positive')
        error, ask_bytes, error_bytes = exchange(wire.FT_ASK, path='/user/missing-metrics-probe',
            key='bin:missing', payload=wire.with_reply_to_prefix('', b'probe'))
        expect('missing actor reply', error.ft, wire.FT_REPLY_ERR)
        after, sample_bytes, sample_reply_bytes = sample()
        # A worker can be preempted between successful send and counter update.
        # Accumulate intervening samples before the exact byte comparison.
        sent_samples = sample_bytes
        deadline = time.monotonic() + 2
        while (after['snapshot']['replies_tx'] == before['snapshot']['replies_tx']
               or after['snapshot']['reply_errs'] == before['snapshot']['reply_errs']):
            require(time.monotonic() < deadline, 'reply accounting did not complete')
            snapshot_bytes += sample_reply_bytes
            after, sample_bytes, sample_reply_bytes = sample()
            sent_samples += sample_bytes
        expect('metrics epoch', after['epoch'], before['epoch'])
        a, b = after['snapshot'], before['snapshot']
        expect('asks_rx delta', a['asks_rx'] - b['asks_rx'], 1)
        expect('replies_tx delta', a['replies_tx'] - b['replies_tx'], 1)
        expect('reply_errs delta', a['reply_errs'] - b['reply_errs'], 1)
        expect('bytes_rx delta', a['bytes_rx'] - b['bytes_rx'], ask_bytes + sent_samples)
        expect('bytes_tx delta', a['bytes_tx'] - b['bytes_tx'], snapshot_bytes + error_bytes)
    with client(port) as (sample, _):
        deadline = time.monotonic() + 5
        while True:
            reopened, _, _ = sample()
            expect('epoch after reconnect', reopened['epoch'], before['epoch'])
            if reopened['snapshot']['connections'] == 1:
                break
            require(time.monotonic() < deadline, f'connection count did not settle: {reopened!r}')
            time.sleep(.01)
        require(reopened['snapshot']['handshakes_ok'] > after['snapshot']['handshakes_ok'],
                'reconnect handshake was not counted')
        require(reopened['snapshot']['asks_rx'] >= after['snapshot']['asks_rx'],
                'ASK count fell after reconnect')
        expect('start time after reconnect', reopened['snapshot']['uptime_start_ms'],
               before['snapshot']['uptime_start_ms'])
    print(f'{label}_MEASURED_OK: actual capabilities, units, epoch, exact Wire traffic, failed ASK, reconnect gauge', flush=True)
