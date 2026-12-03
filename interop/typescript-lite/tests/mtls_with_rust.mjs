// SPDX-License-Identifier: AGPL-3.0-only
import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import { once } from 'node:events';
import { createServer } from 'node:tls';
import path from 'node:path';
import { pathToFileURL } from 'node:url';
import { checkCompletion } from './completion_with_rust.mjs';
import { checkFullAsks } from './full_asks_with_rust.mjs';

const [port, build, fixture, effects, soakSeconds = '0'] = process.argv.slice(2);
const { ParrotLite } = await import(pathToFileURL(path.join(build, 'lite.js')));
const { credentials: [reader, guest, wrongCN, wrongSAN], otherCa } = JSON.parse(await readFile(fixture, 'utf8'));
const url = `tls://127.0.0.1:${port}`;
const connect = (nodeId, tls) => ParrotLite.connect({ url, nodeId, tls, maxPending: 1 });
const payload = Uint8Array.of(0, 1, 127, 255);
const allowed = await connect('reader.test', reader);
try {
  assert.deepEqual(await allowed.ask('/user/echo', 'bin:u:Echo', payload), payload);
  const path = '/user/echo', key = 'bin:u:Echo';
  const size = (1 << 20) - 28 - 4 - Buffer.byteLength(path + key + 'reader.test/lite');
  const full = Uint8Array.from({length:size}, (_, i) => i % 251);
  await assert.rejects(allowed.ask(path, key, new Uint8Array(size + 1)), /frame too large/);
  assert.deepEqual(await allowed.ask(path, key, full), full);
  console.log(`LITE-MTLS full ASK body=1048576 payload=${size} verified after oversized rejection`);
  await checkCompletion(allowed, effects);
  const denied = await connect('guest.test', guest);
  try {
    await assert.rejects(denied.ask('/user/echo', 'bin:u:Echo', payload), /remote err 13:/);
  } finally {
    denied.close();
  }
  for (const [name, tls] of [
    ['reader.test', { ...reader, ca: otherCa }],
    ['reader.test', { ...reader, serverName: 'other.test' }],
    ['reader.test', guest],
  ]) {
    await assert.rejects(connect(name, tls), /transport error|connection lost/);
  }
  assert.deepEqual(await allowed.ask('/user/echo', 'bin:u:Echo', payload), payload);
} finally {
  allowed.close();
}

await checkFullAsks(ParrotLite, url, reader, Number(soakSeconds));

const { buildFrame, FT, handshakeAckBody } = await import(pathToFileURL(path.join(build, 'wire.js')));
for (const [credential, ackName, expected] of [
  [guest, 'other.test', /unexpected Parrot ACK identity/],
  [wrongCN, 'guest.test', /transport error/],
  [wrongSAN, 'guest.test', /transport error/],
]) {
  let receivedHello = false;
  const peer = createServer({ cert: credential.cert, key: credential.key, ca: reader.ca,
    requestCert: true, rejectUnauthorized: true }, socket => {
    socket.once('data', () => {
      receivedHello = true;
      socket.write(buildFrame(FT.HANDSHAKE_ACK, 0n, '', '', handshakeAckBody(ackName)));
    });
  });
  peer.listen(0, '127.0.0.1');
  await once(peer, 'listening');
  try {
    await assert.rejects(ParrotLite.connect({
      url: `tls://127.0.0.1:${peer.address().port}`, nodeId: 'reader.test',
      tls: { ...reader, serverName: 'guest.test' },
    }), expected);
    assert.equal(receivedHello, credential === guest);
  } finally {
    await new Promise((resolve, reject) => peer.close(err => err ? reject(err) : resolve()));
  }
}
console.log('LITE-MTLS PASS');
