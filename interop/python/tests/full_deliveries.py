# SPDX-License-Identifier: AGPL-3.0-only
"""Saturate the Python receipt client while a real Rust ledger checks all bytes."""
import asyncio
import json
import os
from pathlib import Path
import sys
import time

from parrot_protocol import DeliveryError, delivery_session, wire


def expect(label, actual, expected):
    if actual != expected:
        raise AssertionError(f'{label}: expected {expected!r}, got {actual!r}')


async def run_full_deliveries(port, root):
    path, key = '/user/ledger', 'bin:u:Echo'
    lanes, frame_bytes = 8, (1 << 20) + 4
    size = (1 << 20) - 28 - len((path + key).encode())
    tails = [bytes([lane]) + bytes([lane + 1]) * (size - 5) for lane in range(lanes)]
    seconds = int(os.environ.get('PARROT_PYTHON_FULL_SECONDS', '0'))
    if not 0 <= seconds <= 3600:
        raise ValueError("invalid full delivery duration")
    async with delivery_session(
            '127.0.0.1', port, peer_id='rust.test', node_id='python.test',
            ca_path=root/'ca.pem', cert_path=root/'cert.pem', key_path=root/'key.pem',
            max_pending=lanes + 1, max_pending_bytes=lanes * frame_bytes) as client:
        rounds = 0
        try:
            await client.deliver_with_ack(path, key, bytes(size + 1))
        except ValueError as error:
            if 'negotiated frame limit' not in str(error):
                raise AssertionError(f'unexpected size refusal: {error}') from error
        else:
            raise AssertionError('oversize delivery was accepted')
        start = time.monotonic()
        last_sample = -5
        while True:
            prefix = rounds.to_bytes(4, 'little')
            calls = [asyncio.create_task(client.deliver_with_ack(path, key, prefix + tail)) for tail in tails]
            try:
                await asyncio.sleep(0)
                expect('full pending budget', (client.pending_count, client.pending_bytes),
                       (lanes, lanes * frame_bytes))
                try:
                    await client.deliver_with_ack(path, key, b'x')
                except DeliveryError as error:
                    expect('byte budget refusal', error.code, wire.ERR_OVERLOADED)
                    if 'byte limit' not in error.detail:
                        raise AssertionError(f'unexpected overload detail: {error.detail}') from error
                else:
                    raise AssertionError('full pending byte budget admitted an extra delivery')
                await asyncio.gather(*calls)
            finally:
                for task in calls:
                    if not task.done():
                        task.cancel()
                await asyncio.gather(*calls, return_exceptions=True)
            expect('completed round', (client.pending_count, client.pending_bytes), (0, 0))
            rounds += 1
            elapsed = time.monotonic() - start
            finished = rounds >= 2 and elapsed >= seconds
            if elapsed - last_sample >= 5 or finished:
                sample = dict(rounds=rounds, elapsed_s=round(elapsed, 3))
                if sys.platform == 'linux':
                    for name, pid in [('python', os.getpid()), ('rust_test', os.getppid())]:
                        line = next(s for s in Path(f'/proc/{pid}/status').read_text().splitlines() if s.startswith('VmRSS:'))
                        sample[name + '_rss_kib'] = int(line.split()[1])
                print('PYTHON-FULL-SAMPLE', json.dumps(sample), flush=True)
                last_sample = elapsed
            if finished:
                break
        print('PYTHON-FULL-PASS', json.dumps(dict(rounds=rounds, lanes=lanes, body_bytes=frame_bytes-4,
              payload_bytes=size, committed=rounds*lanes, rejected=rounds, elapsed_s=round(elapsed, 3))), flush=True)
