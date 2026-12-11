# SPDX-License-Identifier: AGPL-3.0-only
"""Exercise the bytes the observation clients send and correlate with replies."""
from contextlib import contextmanager
import socket
import unittest
from unittest.mock import patch

from gateway_metrics_contract import client as metrics_client
from ray_registry_contract import client as registry_client
from parrot_protocol import admin_v2, wire


@contextmanager
def peer(*replies):
    client, server = socket.socketpair()
    with client, server, patch.object(socket, 'create_connection', return_value=client):
        client.settimeout(1)
        server.settimeout(1)
        server.sendall(b''.join(replies))
        yield server


def handshake():
    return wire.build_frame(wire.FT_HANDSHAKE_ACK, 1, '', '__handshake__',
                            wire.handshake_ack_body('registry', wire.CAPS_BIN_PB | wire.CAPS_MEASURED_METRICS))


class ObservationContracts(unittest.TestCase):
    def test_registry_sends_handshake_before_any_admin_command(self):
        with peer(handshake()) as server, registry_client(0):
            decoder = wire.FrameDecoder()
            frame = decoder.next_frame()
            while frame is None:
                chunk = server.recv(4096)
                self.assertTrue(chunk, 'missing handshake')
                decoder.feed(chunk)
                frame = decoder.next_frame()
            self.assertEqual((frame.ft, frame.cid), (wire.FT_HANDSHAKE, 1))

    def test_metrics_rejects_wrong_admin_id_on_correct_wire_request(self):
        reply = admin_v2.encode_admin_reply_v2({
            'kind': 'measured_metrics', 'req_id': 3,
            'metrics': {'epoch': 'test', 'available': 0, 'process_kind': '', 'snapshot': {}},
        })
        with peer(handshake(), wire.build_frame(wire.FT_SYSTEM_EVENT, 2, '', '', reply)):
            with metrics_client(0) as (sample, _):
                with self.assertRaisesRegex(AssertionError, 'admin request ID'):
                    sample()

    def test_registry_rejects_wrong_wire_id(self):
        reply = wire.build_frame(wire.FT_SYSTEM_EVENT, 3, '', '',
                                 admin_v2.encode_admin_reply_v2({'kind': 'status', 'req_id': 2, 'states': []}))
        with peer(handshake(), reply), registry_client(0) as (admin, _):
            with self.assertRaisesRegex(AssertionError, 'Wire correlation ID'):
                admin('status', path_prefix='/user/test')

    def test_eof_during_handshake_stops_reading(self):
        # Raise on a second read so even a regressed busy loop terminates.
        for connect in (registry_client, metrics_client):
            with self.subTest(client=connect.__module__), patch.object(socket, 'create_connection') as create:
                sock = create.return_value.__enter__.return_value
                sock.recv.side_effect = [b'', RuntimeError('read again after EOF')]
                with self.assertRaisesRegex(EOFError, 'closed before reply'), connect(0):
                    self.fail('client accepted EOF')
                sock.recv.assert_called_once()
