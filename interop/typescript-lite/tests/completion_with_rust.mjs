// SPDX-License-Identifier: AGPL-3.0-only
import assert from 'node:assert/strict';
import { appendFile, readFile } from 'node:fs/promises';
import path from 'node:path';

export async function checkCompletion(node, effects) {
  const key = 'bin:u:Echo';
  const ledger = name => path.join(effects, name);
  let gate;
  node.spawn('worker', {onTell: async (type, bytes) => {
    assert.equal(type, key);
    assert.equal(bytes.length, 1);
    if (bytes[0] === 13) throw new Error('rejected worker input');
    if (gate?.value === bytes[0]) {
      gate.enter();
      await gate.released;
    }
    await appendFile(ledger('typescript'), bytes);
  }});
  const forward = (value, signal) => node.tellWithAck('/user/forward', key, Uint8Array.of(value), 5000, signal);
  async function gated(value, cancel) {
    let enter, release;
    const entered = new Promise(resolve => { enter = resolve; });
    const released = new Promise(resolve => { release = resolve; });
    gate = { value, enter, released };
    const control = new AbortController();
    const outcome = forward(value, control.signal).then(() => 'success', error => error);
    try {
      await Promise.race([entered, outcome.then(result => {
        throw new Error('forward settled before worker entry: ' + result);
      })]);
      // A second call on this single-slot client must see the outer receipt still pending.
      await assert.rejects(node.ask('/user/echo', key, Uint8Array.of(1)), /pending limit/);
      if (cancel) {
        const reason = new Error('stop waiting for the worker');
        control.abort(reason);
        assert.equal(await outcome, reason);
        assert.deepEqual(await node.ask('/user/echo', key, Uint8Array.of(99)), Uint8Array.of(99));
      }
    } finally { release(); gate = undefined; }
    if (!cancel) assert.equal(await outcome, 'success');
  }

  await gated(7, false);
  for (const name of ['typescript', 'rust']) assert.deepEqual([...await readFile(ledger(name))], [7]);
  await gated(11, true);
  // The Rust actor serializes these two messages. Its last receipt covers both business writes.
  await forward(17);
  await assert.rejects(forward(13), /rejected worker input/);
  await assert.rejects(forward(19), /^Error: remote err (?:3: actor stopped|1: \/user\/forward)$/);
  for (const name of ['typescript', 'rust']) assert.deepEqual([...await readFile(ledger(name))], [7,11,17]);
  console.log('LITE-COMPLETION PASS both ledgers [7,11,17]; 13 rejected; 11 applied once after local abort');
}
