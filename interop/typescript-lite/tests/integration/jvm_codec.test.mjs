// SPDX-License-Identifier: AGPL-3.0-only
import test from 'node:test';
import assert from 'node:assert/strict';
import { execFile, spawn } from 'node:child_process';
import { promisify } from 'node:util';
import { readFileSync } from 'node:fs';
import { delimiter } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

const { ParrotLite } = await import(process.env.PARROT_TS_ENTRY
  ? pathToFileURL(process.env.PARROT_TS_ENTRY).href : '../../dist/index.js');

// Run the real gateway, not an ACK imitation. Missing Java/artifacts are errors.
async function gateway() {
  const target = new URL('../../../jvm/target/', import.meta.url);
  const cp = process.env.PARROT_JVM_CP ?? [
    fileURLToPath(new URL('test-classes/', target)),
    fileURLToPath(new URL('parrot-protocol-jvm-0.1.0.jar', target)),
    readFileSync(new URL('cp.txt', target), 'utf8').trim(),
  ].join(delimiter);
  const child = spawn('java', ['-cp', cp, 'parrot.protocol.jvm.ParrotGatewayMain', '0', '60']);
  let output = '', count = 0, timer;
  const ended = new Promise(resolve => {
    child.once('error', resolve);
    child.once('close', (code, signal) => resolve({code, signal}));
  });
  const stop = async () => {
    clearTimeout(timer);
    if (child.exitCode === null && child.signalCode === null) child.kill('SIGTERM');
    const force = setTimeout(() => child.kill('SIGKILL'), 5000);
    try { await ended; } finally { clearTimeout(force); }
  };
  try {
    const port = await new Promise((resolve, reject) => {
      timer = setTimeout(() => reject(new Error(`JVM startup timeout: ${output}`)), 15000);
      ended.then(() => reject(new Error(`JVM exited before readiness: ${output}`)));
      const collect = bytes => {
        count += bytes.length;
        if (count > 65536) { reject(new Error('JVM startup output limit')); return; }
        output += bytes.toString();
        const match = output.match(/(?:^|\n)PARROT_JVM_PORT=(\d+)\r?\n/);
        if (match && Number(match[1]) > 0 && Number(match[1]) <= 65535) resolve(Number(match[1]));
      };
      child.stdout.on('data', collect);
      child.stderr.on('data', collect);
    });
    clearTimeout(timer);
    return {url: `tcp://127.0.0.1:${port}`, stop};
  } catch (error) { await stop(); throw error; }
}

test('explicit bin stack exchanges exact payloads with the real JVM gateway', {timeout: 45000}, async () => {
  const peer = await gateway();
  let client;
  try {
    await assert.rejects(ParrotLite.connect({url:peer.url, nodeId:'ts-pb', connectTimeoutMs:3000}));
    client = await ParrotLite.connect({url:peer.url, nodeId:'ts-bin', codec:'bin', connectTimeoutMs:5000});
    for (const payload of [Buffer.alloc(0), Buffer.from([0,255,7]), Buffer.alloc(128*1024, 97)]) {
      assert.deepEqual(Buffer.from(await client.ask('/jvm/user/echo','bin:parrot.interop.Echo#v1',payload)),payload);
    }
    const replies = await Promise.all(Array.from({length:32}, async (_, i) => {
      const payload = Buffer.from(`request-${i}`);
      assert.deepEqual(Buffer.from(await client.ask('/jvm/user/echo','bin:parrot.interop.Echo#v1',payload)),payload);
      return i;
    }));
    assert.equal(replies.length,32);
    await assert.rejects(client.ask('/jvm/user/missing','bin:parrot.interop.Echo#v1',Buffer.alloc(0)),/^Error: remote err 1: missing$/);
  } finally { client?.close(); await peer.stop(); }
});


test('production JVM CPU matches Rust bincode boundaries and rejects malformed payloads', {timeout:45000}, async()=>{
  const peer=await gateway();let client;
  try {
    client=await ParrotLite.connect({url:peer.url,nodeId:'ts-cpu-contract',codec:'bin'});
    const rows=readFileSync(new URL('../../../../protocol/vectors/jvm-codecs.tsv',import.meta.url),'utf8')
      .trimEnd().split('\n').filter(line=>line.startsWith('cpu\t')).map(line=>line.split('\t'));
    assert.equal(rows.length,32);
    await assert.rejects(client.ask('/jvm/user/cpu','pb:wrong',Buffer.from([41])),/^Error: remote err 6:/);
    for(const [,name,input,expected] of [...rows,['cpu','after-errors','29','2a']]) {
      const reply=client.ask('/jvm/user/cpu','bin:parrot.interop.Cpu#v1',Buffer.from(input,'hex'));
      if(expected==='ERR')await assert.rejects(reply,/^Error: remote err 5:/,name);
      else assert.deepEqual(Buffer.from(await reply),Buffer.from(expected,'hex'),name);
    }
  }finally{client?.close();await peer.stop();}
});

test('mixed success and error receipts stay with their requests across versions', {timeout:45000}, async () => {
  const mode = process.env.PARROT_RECEIPT_CONTRACT ?? 'completion';
  assert.ok(['legacy-client', 'legacy-peer', 'completion'].includes(mode));
  const peer = await gateway();
  let client;
  try {
    client = await ParrotLite.connect({url:peer.url, nodeId:'ts-version-contract', codec:'bin'});
    const missing = '/jvm/user/missing';
    const key = 'bin:parrot.interop.Echo#v1';
    for (let batch = 0; batch < 3; batch++) {
      await Promise.all(Array.from({length:24}, async (_, index) => {
        const value = Buffer.from([batch, index, 255-index]);
        if (index % 3 === 0) {
          await assert.rejects(client.ask(missing,key,value), /^Error: remote err 1: missing$/);
        } else {
          assert.deepEqual(Buffer.from(await client.ask('/jvm/user/echo',key,value)), value);
        }
      }));
    }
    if (mode === 'legacy-client') {
      assert.equal(typeof client.tellWithAck, 'undefined');
    } else {
      const expected = mode === 'legacy-peer' ? /^Error: peer lacks TELL completion$/ : /^Error: remote err 1: missing$/;
      await assert.rejects(client.tellWithAck(missing,key,Buffer.alloc(0)), expected);
    }
    const final = Buffer.from('after-errors');
    assert.deepEqual(Buffer.from(await client.ask('/jvm/user/echo',key,final)), final);
  } finally { client?.close(); await peer.stop(); }
});

test('a fresh connection reads acknowledged writes in order after a business rejection', {timeout:45000}, async () => {
  const peer = await gateway();
  const path = '/jvm/user/version-ledger';
  const connect = nodeId => ParrotLite.connect({url:peer.url, nodeId, codec:'bin'});
  let writer, reader;
  try {
    const setup = fileURLToPath(new URL('./deploy_order_ledger.py', import.meta.url));
    await promisify(execFile)('python3', ['-B', setup, new URL(peer.url).port], {timeout:15000});
    writer = await connect('ts-ledger-writer');
    const writes = [71, 3, 219, 3, 0, 9, 128, 2, 255];
    for (const value of writes) {
      const payload = Buffer.from([value]);
      const reply = writer.ask(path, 'bin:append', payload);
      if (value === 0) {
        await assert.rejects(reply, /^Error: remote err 5: invalid ledger entry$/);
      } else {
        assert.deepEqual(Buffer.from(await reply), payload);
      }
    }
    writer.close();
    writer = undefined;
    reader = await connect('ts-ledger-observer');
    const history = await reader.ask(path, 'bin:history', Buffer.alloc(0));
    assert.deepEqual(Buffer.from(history), Buffer.from([71, 3, 219, 3, 9, 128, 2, 255]),
      'actor history must contain exactly the accepted entries in acknowledgement order');
  } finally {
    writer?.close();
    reader?.close();
    await peer.stop();
  }
});
