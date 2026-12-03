// SPDX-License-Identifier: AGPL-3.0-only
import assert from 'node:assert/strict';
import {readFile, writeFile} from 'node:fs/promises';
import path from 'node:path';
import {pathToFileURL} from 'node:url';
import {createServer} from 'node:tls';
import {once} from 'node:events';

const [build, dir, port, phase] = process.argv.slice(2);
const {SqliteInbox, ParrotLite, FT, FrameDecoder, buildFrame, handshakeAckBody, durableEnvelope,
  decodeErrPayload, DURABLE_KEY, TELL_ACK} = await import(pathToFileURL(path.join(build,'index.js')));
const tls = JSON.parse(await readFile(path.join(dir,'tls.json'),'utf8'));
const inbox = await SqliteInbox.open({
  filename:path.join(dir,'counter.db'), receiver:'ts.test', path:'/counter', initialState:Uint8Array.of(0),
  transition: (state, message) => {
    assert.equal(message.source, 'rust.test');
    assert.equal(message.session, 'ledger');
    assert.equal(message.typeKey, 'counter:add');
    assert.equal(message.payload.length, 1);
    return Uint8Array.of(state[0] + message.payload[0]);
  },
});
assert.equal(inbox.snapshot()[0], {commit:0, recover:7, verify:10}[phase]);
if (phase === 'verify') {
  const received = new Map();
  const peer = createServer({...tls, requestCert:true, rejectUnauthorized:true}, socket => {
    const decoder = new FrameDecoder();
    socket.on('data', bytes => {
      decoder.feed(bytes);
      for (let f = decoder.nextFrame(); f; f = decoder.nextFrame()) {
        if (f.ft === FT.HANDSHAKE) {
          socket.write(buildFrame(FT.HANDSHAKE_ACK, f.cid, '', '', handshakeAckBody('ts.test')));
          const id = {receiver:'ts.test', session:'denied', sequence:1n};
          for (const [cid, source, outer, hops] of [
            [1n,'other.test','/counter',0], [2n,'ts.test','/other',0], [3n,'ts.test','/counter',1],
          ]) {
            const body = durableEnvelope(source,id,'/counter','counter:add',Uint8Array.of(5),4096);
            socket.write(buildFrame(FT.TELL,cid,'parrot://ts.test'+outer,DURABLE_KEY,body,TELL_ACK,hops));
          }
        } else {
          assert.equal(f.ft, FT.REPLY_ERR);
          received.set(f.cid,decodeErrPayload(f.payload).code);
          if (received.size === 3) peer.emit('allRejected');
        }
      }
    });
  });
  peer.listen(0,'127.0.0.1');
  await once(peer,'listening');
  const replies = once(peer,'allRejected');
  const client = await ParrotLite.connect({url:'tls://127.0.0.1:'+peer.address().port,
    nodeId:'ts.test', tls:{...tls,serverName:'ts.test'}, durableInboxes:[inbox]});
  try {
    await replies;
    assert.deepEqual([...received],[[1n,13],[2n,12],[3n,13]]);
    assert.equal(inbox.snapshot()[0],10);
    console.log('SQLITE-INBOX BINDINGS PASS source, destination, relay denied');
  } finally {
    client.close();
    await new Promise(resolve=>peer.close(resolve));
  }
  inbox.close();
} else {
  const bound = {receiver:inbox.receiver, path:inbox.path, commit(message) {
    inbox.commit(message);
    if (phase === 'commit') process.exit(86);
  }};
  await ParrotLite.connect({
    url:'tls://127.0.0.1:'+port, nodeId:'ts.test', tls,
    durableInboxes:[bound],
  });
  if (phase === 'commit') await writeFile(path.join(dir,'ready'),'ready');
}
