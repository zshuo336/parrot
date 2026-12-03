// SPDX-License-Identifier: AGPL-3.0-only
import assert from 'node:assert/strict';
import test from 'node:test';
import {DatabaseSync} from 'node:sqlite';
import {mkdtemp, rm} from 'node:fs/promises';
import {tmpdir} from 'node:os';
import path from 'node:path';
import {SqliteInbox, ParrotLite, decodeDurableEnvelope, durableEnvelope} from '../../dist/index.js';

async function setup(t, overrides = {}) {
  const dir = await mkdtemp(path.join(tmpdir(), 'parrot-inbox-'));
  const options = {filename:path.join(dir, 'state.db'), receiver:'target', path:'/x', initialState:Uint8Array.of(0),
    transition:(state, m) => Uint8Array.of(state[0] + m.payload[0]), ...overrides};
  const inbox = await SqliteInbox.open(options);
  t.after(async () => { inbox.close(); await rm(dir,{recursive:true,force:true}); });
  return {inbox, options};
}
const message = (sequence, more = {}) => ({receiver:'target', path:'/x', source:'origin',
  session:'stream', sequence, typeKey:'add', payload:Uint8Array.of(3), ...more});

test('a failed watermark write rolls back the business state and the retry applies once', async t => {
  const {inbox, options} = await setup(t);
  const observer = new DatabaseSync(options.filename);
  try {
    observer.exec("CREATE TRIGGER reject_seq BEFORE INSERT ON parrot_stream_v1 BEGIN SELECT RAISE(ABORT,'forced rollback'); END");
    assert.throws(() => inbox.commit(message(1n)), /forced rollback/);
    assert.deepEqual([...inbox.snapshot()], [0]);
    observer.exec('DROP TRIGGER reject_seq');
    inbox.commit(message(1n));
    inbox.commit(message(1n));
    assert.deepEqual([...inbox.snapshot()], [3]);
  } finally { observer.close(); }
});

test('a concurrent SQLite writer cannot advance state; the second inbox observes committed watermarks', async t => {
  const {inbox, options} = await setup(t);
  const another = await SqliteInbox.open(options);
  const writer = new DatabaseSync(options.filename);
  try {
    writer.exec('BEGIN IMMEDIATE');
    assert.throws(() => inbox.commit(message(1n)), /locked/);
    writer.exec('ROLLBACK');
    another.commit(message(1n));
    inbox.commit(message(1n));
    another.commit(message(2n));
    assert.deepEqual([...inbox.snapshot()], [6]);
  } finally { writer.close(); another.close(); }
});

test('binding, gap, stream and state limits preserve the last committed state', async t => {
  const {inbox, options} = await setup(t, {maxStreams:1, maxStateBytes:1,
    transition: (_, m) => m.payload});
  await assert.rejects(SqliteInbox.open({...options, path:'/other'}), /binding/);
  assert.throws(() => inbox.commit(message(1n,{receiver:'other'})), /target/);
  assert.throws(() => inbox.commit(message(2n)), /gap/);
  inbox.commit(message(1n));
  assert.throws(() => inbox.commit(message(1n,{session:'next'})), /stream limit/);
  assert.throws(() => inbox.commit(message(2n,{payload:Uint8Array.of(8,9)})), /next inbox state/);
  assert.deepEqual([...inbox.snapshot()], [3]);
  inbox.commit(message(2n,{payload:Uint8Array.of(9)}));
  assert.deepEqual([...inbox.snapshot()], [9]);
  await assert.rejects(ParrotLite.connect({url:'tcp://127.0.0.1:1',nodeId:'target',durableInboxes:[inbox]}), /binding/);
});

test('durable decoder preserves full u64 and rejects truncated or invalid identities', () => {
  const m = message(0xffffffffffffffffn);
  const data = durableEnvelope(m.source, m, m.path, m.typeKey, m.payload, 2048);
  assert.deepEqual(decodeDurableEnvelope(data), m);
  for (let n=0;n<data.length-m.payload.length;n++) assert.throws(() => decodeDurableEnvelope(data.subarray(0,n)));
  const invalid = data.slice();
  invalid[19] = 255;
  assert.throws(() => decodeDurableEnvelope(invalid));
  invalid.set(data);
  invalid.fill(0,1,9);
  assert.throws(() => decodeDurableEnvelope(invalid), /sequence/);
});
