# SPDX-License-Identifier: AGPL-3.0-only
import asyncio

import pytest

from parrot_protocol.trace import TraceParent, current_parent, parent_scope
from parrot_protocol.trace_recording import TraceConfig, TraceExportConfig, TraceRecorder
from test_trace_export import collector


@pytest.mark.parametrize('rate', [-1, 1_000_001, False, 0.5, '10'])
def test_invalid_sample_rate(rate):
    with pytest.raises(ValueError):
        TraceConfig(sample_per_million=rate)


def test_sampling_is_independent_of_buffer_pressure_and_uses_an_integer_threshold():
    recorder = TraceRecorder(TraceConfig(capacity=1, sample_per_million=1))
    threshold = (1 << 56) - (1 << 56) // 1_000_000
    for low in [threshold, threshold - 1, threshold + 1]:
        parent = TraceParent(b'\xff' * 9 + low.to_bytes(7, 'big'), b'r' * 8)
        with parent_scope(parent), recorder.handler('x', 'k', 'ask'):
            assert current_parent().trace_id == parent.trace_id
    snapshot = recorder.snapshot()
    record, = snapshot['records']
    assert record['trace_id'] == (b'\xff' * 9 + threshold.to_bytes(7, 'big')).hex()
    assert snapshot['dropped'] == snapshot['sampled_out'] == 1


def test_unsampled_root_propagates_and_close_waits_for_cancelled_business():
    with collector() as sink:
        recorder = TraceRecorder(TraceConfig(export=TraceExportConfig(sink.endpoint),
                                             sample_per_million=0))
        try:
            with pytest.raises(asyncio.CancelledError), recorder.handler('root', 'k', 'ask') as root:
                assert current_parent() == root and root is not None
                with recorder.handler('child', 'k', 'ask') as child:
                    assert child == root
                    receipt = recorder.finish_export(0.05)
                    assert not receipt['ok'] and receipt['active'] == 2
                    assert receipt['sampled_out'] == 2 and receipt['dropped'] == 0
                    raise asyncio.CancelledError()
            assert current_parent() is None
        finally:
            receipt = recorder.finish_export()
        assert receipt['ok'] and receipt['active'] == receipt['exported'] == 0
        assert not sink.documents()
