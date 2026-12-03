// SPDX-License-Identifier: AGPL-3.0-only
import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';

export async function checkFullAsks(ParrotLite, url, tls, seconds) {
  assert.ok(Number.isSafeInteger(seconds) && seconds >= 0 && seconds <= 3600);
  const nodeId = 'reader.test', path = '/user/echo', key = 'bin:u:Echo';
  const lanes = 8, bodyBytes = 1 << 20;
  const size = bodyBytes - 28 - 4 - Buffer.byteLength(path + key + nodeId + '/lite');
  const values = Array.from({length:lanes}, (_, lane) => Buffer.alloc(size, lane + 1));
  const node = await ParrotLite.connect({url, tls, nodeId, maxPending: lanes + 1,
    maxPendingBytes: lanes * (bodyBytes + 4)});
  const start = performance.now();
  let elapsed = 0, rounds = 0, lastSample = -Infinity;
  try {
    do {
      const requests = values.map((value, lane) => {
        value.writeUInt32LE(rounds);
        return node.ask(path, key, value, 10000).then(reply => {
          const actual = Buffer.from(reply.buffer, reply.byteOffset, reply.byteLength);
          assert.ok(value.equals(actual), `incorrect echo in round ${rounds} lane ${lane}`);
        });
      });
      // Socket callbacks cannot run between these synchronous submissions.
      requests.push(assert.rejects(node.ask(path, key, values[0]), /pending byte limit reached/));
      await Promise.all(requests);
      rounds++;
      elapsed = performance.now() - start;
      if (elapsed - lastSample >= 5000 || (rounds >= 2 && elapsed >= seconds * 1000)) {
        const sample = {rounds, elapsed_ms: Math.round(elapsed), client_rss_bytes: process.memoryUsage().rss};
        if (process.platform === 'linux') {
          const status = await readFile(`/proc/${process.ppid}/status`, 'utf8');
          sample.rust_test_rss_kib = Number(/^VmRSS:\s+(\d+)/m.exec(status)[1]);
        }
        console.log('LITE-FULL-SAMPLE', JSON.stringify(sample));
        lastSample = elapsed;
      }
    } while (rounds < 2 || elapsed < seconds * 1000);
  } finally {
    node.close();
  }
  console.log('LITE-FULL-PASS', JSON.stringify({rounds, lanes, bodyBytes, payloadBytes:size,
    echoes:rounds * lanes, rejected:rounds, elapsed_ms:Math.round(elapsed), client_peak_kib:process.resourceUsage().maxRSS}));
}
