# SPDX-License-Identifier: AGPL-3.0-only
import json
import threading

from parrot_protocol import wire
from parrot_protocol.ray_gw import ParrotDispatcher
from parrot_protocol.trace import TraceParent, parent_scope
from parrot_protocol.trace_recording import TraceConfig, TraceExportConfig, TraceRecorder
from test_causal_context import ask, gateway_connection
from test_trace_export import collector


def test_full_recorder_preserves_one_cause_for_both_downstream_asks(record_property):
    with collector() as slow, collector() as sink:
        slow.block = threading.Event()
        relay = TraceRecorder(TraceConfig(capacity=1, export=TraceExportConfig(
            slow.endpoint, request_timeout=10, max_attempts=1)))
        leaf = TraceConfig(service_name='leaf', export=TraceExportConfig(sink.endpoint))
        dispatcher = ParrotDispatcher()
        requests = []
        try:
            with gateway_connection(trace_config=leaf) as (peer, receive, calls, state):
                @dispatcher.handler('bin:fanout')
                def fanout(key, payload):
                    replies = []
                    for offset in range(2):
                        body = payload + bytes([offset])
                        frame = wire.trace_request(ask(len(requests) + 1, body, None), wire.CAPS_TRACE_CONTEXT)
                        peer.sendall(frame.encode())
                        reply = receive()
                        assert reply.ft == wire.FT_REPLY and reply.cid == frame.cid
                        assert reply.payload[25:] == body
                        child = TraceParent.decode(reply.payload[:25])
                        requests.append((body, child))
                        replies.append(body)
                    return key, b''.join(replies)

                def dispatch(body):
                    assert dispatcher.dispatch('bin:fanout', body, trace_recorder=relay,
                                               trace_path='/user/relay') == ('bin:fanout', body + b'\0' + body + b'\1')

                dispatch(b'A')
                assert slow.received.wait(5)
                dispatch(b'B')
                incoming = TraceParent(b'x' * 16, b'y' * 8)
                with parent_scope(incoming):
                    dispatch(b'C')
                held = relay.export_status()
                assert (held['pending'], held['exported'], held['dropped'], held['active']) == (1, 0, 2, 0)
                slow.block.set()
                assert relay.flush_export(5)['ok']
                dispatch(b'D')
                assert [body for body, _ in calls] == [body for body, _ in requests]
                assert state.local_runtime.trace_flush(timeout=5)['ok']
            receipt = relay.finish_export(5)
            assert receipt['ok'] and receipt['pending'] == receipt['sampled_out'] == 0
            assert receipt['exported'] == receipt['dropped'] == 2
            upstream = [(s['traceId'], s['spanId']) for s in slow.spans()]
            downstream = {s['spanId']: s for s in sink.spans()}
            assert len(upstream) == 2 and len(sink.spans()) == len(downstream) == len(requests) == 8
            causes = []
            for _, child in requests:
                span = downstream[child.span_id.hex()]
                assert span['traceId'] == child.trace_id.hex()
                causes.append((span['traceId'], span.get('parentSpanId')))
            assert causes[::2] == causes[1::2]
            assert all(parent for _, parent in causes)
            assert len({trace for trace, _ in causes}) == 4
            assert upstream == [causes[0], causes[6]]
            assert causes[4] == (incoming.trace_id.hex(), incoming.span_id.hex())
            assert receipt['complete'] is False
            record_property('business', json.dumps([body.hex() for body, _ in requests]))
            record_property('causes', json.dumps(causes))
            record_property('relay', json.dumps(receipt))
            record_property('before_release', json.dumps(held))
            record_property('exported_relay_ids', json.dumps(upstream))
            record_property('exported_leaf_spans', json.dumps(sink.spans()))
        finally:
            slow.block.set()
            relay.finish_export(5)
