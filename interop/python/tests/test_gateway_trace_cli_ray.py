"""Actual CLI options must reach a collector before successful signal exit."""
import json
import os
from pathlib import Path
import re
import signal
import socket
import struct
import subprocess
import sys
import threading

import pytest

from parrot_protocol import wire
from parrot_protocol.trace import TraceParent
from test_causal_context import PARENT, OTHER, ask
from test_trace_export import collector, wait_for


@pytest.mark.parametrize('transport,rate',[('listen',None),('register',None),
                                          ('listen',500_000),('register',0)])
def test_actual_module_cli_exports_before_exit_in_both_network_modes(tmp_path,transport,rate):
    configured=os.environ.get('PARROT_CLI_TRACE_EVIDENCE')
    case = transport if rate is None else f'{transport}-{rate}'
    root=(Path(configured)/case) if configured else tmp_path
    root.mkdir(parents=True,exist_ok=True)
    fixture=Path(__file__).with_name('support')/'cli_trace_gateway.py'
    log_path=root/'gateway.log'
    with socket.socket() as listener,collector() as sink,log_path.open('xb') as log:
        sink.block=threading.Event()
        listener.bind(('127.0.0.1',0));listener.listen(1);listener.settimeout(30)
        argv=['0']
        if transport=='register':argv+=['parrot=127.0.0.1:'+str(listener.getsockname()[1])]
        argv+=['--trace-export-endpoint',sink.endpoint,'--trace-service-name','cli-test-service',
               '--trace-capacity','4','--trace-batch-size','1','--trace-interval','0.01']
        requests = [(PARENT, 40), (OTHER, None)]
        expected = requests
        if rate is not None:
            argv += ['--trace-sample-per-million', str(rate)]
            # Same four boundary vectors as the production Rust CLI regression.
            suffixes = [0, (1 << 55) - 1, 1 << 55, (1 << 56) - 1]
            requests = [(TraceParent(b'\xf1' * 9 + low.to_bytes(7, 'big'), b'\x03' * 8), value)
                        for low, value in zip(suffixes, [7, 14, 21, 28])]
            expected = requests[2:] if rate else []
        python=[sys.executable]+(['-O'] if sys.flags.optimize else [])
        process=subprocess.Popen(python+[str(fixture),str(root)]+argv,
            env=dict(os.environ,PYTHONUNBUFFERED='1',
                     PYTHONPATH=str(Path(__file__).resolve().parents[1])),
            stdout=log,stderr=subprocess.STDOUT,start_new_session=True)
        try:
            if transport=='listen':
                def ready():
                    if process.poll() is not None:raise AssertionError(log_path.read_text())
                    return re.search(r'RAY_GW_PORT=([0-9]+)',log_path.read_text())
                wait_for(ready,timeout=30)
                peer=socket.create_connection(('127.0.0.1',int(ready()[1])),timeout=10)
            else:
                peer,_=listener.accept()
                peer.settimeout(10)
            with peer:
                decoder=wire.FrameDecoder()
                def receive():
                    while True:
                        frame=decoder.next_frame()
                        if frame is not None:return frame
                        data=peer.recv(65536)
                        assert data
                        decoder.feed(data)
                caps=3|wire.CAPS_TRACE_CONTEXT
                if transport=='listen':
                    peer.sendall(wire.build_frame(wire.FT_HANDSHAKE,1,'','',wire.handshake_body('cli-client',caps)))
                    assert receive().ft==wire.FT_HANDSHAKE_ACK
                else:
                    hello=receive();assert hello.ft==wire.FT_HANDSHAKE
                    wire.decode_handshake(hello.payload)
                    peer.sendall(wire.build_frame(wire.FT_HANDSHAKE_ACK,hello.cid,'','',
                                                 wire.handshake_ack_body('cli-client',caps)))
                replies = []
                for cid,(parent,value) in enumerate(requests, 2):
                    payload = b'invalid' if value is None else struct.pack('<Q', value)
                    frame=ask(cid,payload,parent);frame.path='/user/probe';frame.type_key='bin:u:Ping'
                    peer.sendall(frame.encode());reply=receive()
                    assert reply.cid==cid
                    if value is None:
                        assert reply.ft==wire.FT_REPLY_ERR
                        replies.append('error')
                    else:
                        assert reply.ft==wire.FT_REPLY and reply.payload==struct.pack('<Q',value + 2)
                        replies.append(value + 2)
                if expected:
                    assert sink.received.wait(5)
                process.send_signal(signal.SIGTERM)
                # A received HTTP request is not an acknowledgement. The CLI
                # must retain its owner until the collector releases its reply.
                if expected:
                    with pytest.raises(subprocess.TimeoutExpired):process.wait(timeout=0.15)
                sink.block.set()
                assert process.wait(timeout=30)==0,log_path.read_text()
            assert (root/'finished.txt').read_text()=='retired\n'
            retirement=json.loads((root/'cluster/cluster-retirement.json').read_text())
            assert retirement['ok'] and retirement['observed'] and not retirement['errors']
            records=sink.spans()
            assert len(records)==len(expected)
            for record,(parent,value) in zip(records,expected):
                assert record['status']['code'] == (2 if value is None else 1)
                assert record['traceId']==parent.trace_id.hex()
                assert record['parentSpanId']==parent.span_id.hex() and record['spanId']!=parent.span_id.hex()
            for document in sink.documents():
                for resource in document['resourceSpans']:
                    assert dict((a['key'],a['value']['stringValue']) for a in resource['resource']['attributes'])['service.name']=='cli-test-service'
            (root/'documents.json').write_text(json.dumps(sink.documents(),indent=2))
            (root/'receipt.json').write_text(json.dumps(dict(transport=transport,cli=True,exit=0,
                collector_release_required=bool(expected),retired=True,spans=len(records),
                sample_per_million=1_000_000 if rate is None else rate,replies=replies),indent=2))
        finally:
            sink.block.set()
            if process.poll() is None:
                process.send_signal(signal.SIGTERM)
                try:
                    process.wait(timeout=30)
                except subprocess.TimeoutExpired:
                    os.killpg(process.pid,signal.SIGKILL);process.wait(timeout=10)
                    (root/'forced-kill.json').write_text(json.dumps(dict(
                        timeout=True,process_group=process.pid,retirement_confirmed=False)))
