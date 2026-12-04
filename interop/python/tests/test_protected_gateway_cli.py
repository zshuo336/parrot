# SPDX-License-Identifier: AGPL-3.0-only
import asyncio
import json
import os
from pathlib import Path
import re
import signal
import struct
import subprocess
import sys

from parrot_protocol import wire
from parrot_protocol.loopback_client import exchange
from parrot_protocol.wire_protection import WireProtection
from test_trace_export import wait_for


def test_protected_ray_gateway_business_through_opaque_tcp_proxy(tmp_path):
    # The optional evidence directory contains only public Wire bytes and receipts.
    out = Path(os.environ.get('PARROT_PROTECTED_EVIDENCE', tmp_path / 'evidence'))
    out.mkdir(parents=True, exist_ok=True)
    key = tmp_path / 'endpoint.key'
    key.write_bytes(os.urandom(32))
    key.chmod(0o600)
    support = Path(__file__).parent / 'support'
    env = dict(os.environ, PARROT_NODE_ID='receiver', PARROT_WIRE_PEER='sender',
               PARROT_WIRE_KEY_FILE=str(key), PYTHONUNBUFFERED='1')
    log = out / 'gateway.log'
    with log.open('wb') as stream:
        gateway = subprocess.Popen([sys.executable, str(support / 'cli_trace_gateway.py'), str(out), '0'],
                                   env=env, stdout=stream, stderr=subprocess.STDOUT, start_new_session=True)
        try:
            def ready():
                assert gateway.poll() is None, log.read_text()
                return re.search(r'RAY_GW_PORT=(\d+)', log.read_text())

            wait_for(ready, timeout=45)
            proxy = subprocess.Popen([sys.executable, str(support / 'opaque_wire_proxy.py'), ready()[1]],
                                     env={'PATH': os.defpath}, stdout=subprocess.PIPE, text=True)
            try:
                port = int(proxy.stdout.readline())
                values = (214371397, 847922673)
                payload = struct.pack('<QQ', *values)
                request = wire.Frame(wire.FT_ASK, 17, '/user/probe', 'bin:u:Add',
                                     wire.with_reply_to_prefix('/client', payload))
                reply = asyncio.run(asyncio.wait_for(exchange(port, request, node_id='sender',
                                    protection=WireProtection('receiver', key), record_to=out / 'capture.jsonl'), 15))
                assert reply.ft == wire.FT_REPLY and reply.type_key == 'bin:u:AddR'
                assert struct.unpack('<Q', reply.payload) == (sum(values) + 1000,)
                wire_hex = json.loads(proxy.communicate(timeout=15)[0])
                assert proxy.returncode == 0
            finally:
                if proxy.poll() is None:
                    proxy.kill()
                    proxy.wait()
            frames = [wire._parse_body(bytes.fromhex(row)[4:]) for row in wire_hex]
            assert [f.ft for f in frames] == [wire.FT_HANDSHAKE, wire.FT_HANDSHAKE_ACK, wire.FT_ASK, wire.FT_REPLY]
            assert all(f.flags == wire.FLAG_APP_ENCRYPTED for f in frames[2:])
            assert payload not in frames[2].payload and reply.payload not in frames[3].payload
            rows = [json.loads(line) for line in (out / 'capture.jsonl').read_bytes().splitlines()]
            assert rows[0] == {'start': {'version': 1}}
            assert rows[-1] == {'end': {'written': 4, 'complete': True,
                                        'stats': {'observed': 4, 'queued': 4, 'lost': 0}}}
            assert len(rows) == 6
            for seq, (frame, row) in enumerate(zip(frames, rows[1:-1])):
                record = row['frame']
                assert (record['seq'], record['dir']) == (seq, ('tx', 'rx')[seq % 2])
                meta = record['wire']
                assert (meta['local_node'], meta['peer_node'], meta['connection']) == ('sender', 'receiver', 1)
                observed = wire.Frame(record['frame_type'], record['cid'], record['path'], record['type_key'],
                                      bytes.fromhex(record['payload_hex']), meta['flags'], meta['hop_count'],
                                      meta['hop_limit'], meta['wire_seq'])
                assert observed == frame
            (out / 'wire.json').write_text(json.dumps(wire_hex))
            (out / 'business.json').write_text(json.dumps(dict(inputs=values, reply=sum(values) + 1000,
                        cid=reply.cid, type_key=reply.type_key, flags=[f.flags for f in frames])))
        finally:
            if gateway.poll() is None:
                gateway.send_signal(signal.SIGTERM)
            try:
                code = gateway.wait(35)
            except subprocess.TimeoutExpired:
                os.killpg(gateway.pid, signal.SIGKILL)
                gateway.wait()
                raise
        assert code == 0 and (out / 'finished.txt').read_text().strip() == 'retired'
