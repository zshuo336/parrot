# SPDX-License-Identifier: AGPL-3.0-only
"""Actual Python client side of the Rust mTLS ledger regression."""
import asyncio
from pathlib import Path
import sys

from parrot_protocol import DeliveryError, delivery_session, wire
from full_deliveries import expect, run_full_deliveries


async def entered(root, value):
    while not (root / f'entered-{value}').exists():
        await asyncio.sleep(.01)


async def run(port, root):
    async with delivery_session('127.0.0.1', port, peer_id='rust.test', node_id='python.test',
                                ca_path=root/'ca.pem', cert_path=root/'cert.pem', key_path=root/'key.pem',
                                max_pending=1) as client:
        def add(value, **options):
            return client.deliver_with_ack('/user/ledger', 'bin:u:Echo', bytes([value]), **options)

        await add(7)
        for path, key, code in [('/user/other', 'bin:u:Echo', wire.ERR_FORBIDDEN),
                                ('/user/ledger', 'bin:unknown', wire.ERR_UNKNOWN_TYPE_KEY)]:
            try:
                await client.deliver_with_ack(path, key, b'x')
            except DeliveryError as error:
                expect('Rust refusal', error.code, code)
            else:
                raise AssertionError('Rust refusal became success')

        first = asyncio.create_task(add(11))
        await asyncio.wait_for(entered(root, 11), 4)
        expect('blocked delivery', (first.done(), client.pending_count), (False, 1))
        try:
            await add(99)
        except DeliveryError as error:
            expect('callback limit refusal', error.code, wire.ERR_OVERLOADED)
        else:
            raise AssertionError('oversubscribed the only callback slot')
        first.cancel()
        try:
            await first
        except asyncio.CancelledError:
            pass
        else:
            raise AssertionError('cancelled send returned a receipt')
        expect('cancelled delivery', (client.pending_count, client.pending_bytes), (0, 0))
        second = asyncio.create_task(add(3))
        (root/'release-11').touch()
        await asyncio.wait_for(entered(root, 3), 4)
        try:
            await asyncio.wait_for(asyncio.shield(second), .15)
        except asyncio.TimeoutError:
            pass
        else:
            raise AssertionError('late receipt completed the wrong call')
        (root/'release-3').touch()
        await second
        slow = asyncio.create_task(add(5, timeout=1))
        await asyncio.wait_for(entered(root, 5), 4)
        try:
            await slow
        except asyncio.TimeoutError:
            pass
        else:
            raise AssertionError('blocked handler reported completion before release')
        expect('timed-out delivery', (client.pending_count, client.pending_bytes), (0, 0))
        (root/'release-5').touch()
        await add(2)
        expect('last delivery', (client.pending_count, client.pending_bytes), (0, 0))
    await run_full_deliveries(port, root)


if __name__ == '__main__':
    asyncio.run(run(int(sys.argv[1]), Path(sys.argv[2])))
