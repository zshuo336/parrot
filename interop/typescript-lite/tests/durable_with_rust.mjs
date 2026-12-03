// SPDX-License-Identifier: AGPL-3.0-only
import assert from 'node:assert/strict';
import {readFile, writeFile} from 'node:fs/promises';
import path from 'node:path';
import {pathToFileURL} from 'node:url';

const [build, directory, phase] = process.argv.slice(2);
const {ParrotLite} = await import(pathToFileURL(path.join(build, 'index.js')));
const read = name => readFile(path.join(directory, name), 'utf8');
const node = await ParrotLite.connect({
  url: 'tls://127.0.0.1:' + await read('port'), nodeId: 'reader.test',
  tls: {ca: await read('ca'), cert: await read('client-cert'), key: await read('client-key'), serverName: 'rust.test'},
});
try {
  if (phase === 'commit') {
    await writeFile(path.join(directory, 'delivery.json'), JSON.stringify({
      receiver: 'rust.test', session: 'ledger-1', sequence: '1', path: '/user/counter', key: 'counter:add', payload: [7],
    }), {flag:'wx'});
  }
  const entry = JSON.parse(await read('delivery.json'));
  const id = {receiver: entry.receiver, session: entry.session, sequence: BigInt(entry.sequence)};
  const deliver = () => node.tellDurable(id, entry.path, entry.key, Uint8Array.from(entry.payload));
  if (phase === 'commit') {
    await assert.rejects(deliver(), /connection lost|transport error/);
  } else {
    await deliver();
    await assert.rejects(node.tellDurable({...id, sequence: 3n}, entry.path, entry.key, Uint8Array.of(1)), /remote err/);
    await node.tellDurable({...id, sequence: 2n}, entry.path, entry.key, Uint8Array.of(3));
  }
} finally { node.close(); }
