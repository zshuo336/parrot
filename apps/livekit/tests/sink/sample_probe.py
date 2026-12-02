"""Receive a bounded observation window in a deployed Ray component."""
# SPDX-License-Identifier: AGPL-3.0-only
from collections import deque
import json
import time

from parrot_protocol.ray_gw import ParrotDispatcher


def parrot_entry(_ctx):
    dispatcher = ParrotDispatcher()
    samples = deque(maxlen=256)
    count = 0

    @dispatcher.handler('bin:livekit/Rgb2x2')
    def record(_key, payload):
        nonlocal count
        count += 1
        samples.append(dict(at_ns=time.monotonic_ns(), size=len(payload), value=json.loads(payload)))
        return 'bin:livekit/Recorded', b''

    @dispatcher.handler('bin:livekit/ReadSamples')
    def read(_key, _payload):
        return 'bin:livekit/Samples', json.dumps(dict(count=count, samples=list(samples))).encode()

    return dispatcher
