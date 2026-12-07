// SPDX-License-Identifier: AGPL-3.0-only
import { readFile } from 'node:fs/promises';
import { ParrotLite } from '../../interop/typescript-lite/dist/index.js';

const [port, inputFile, warmupArg] = process.argv.slice(2);
const inputs = await readFile(inputFile);
const warmup = Number(warmupArg);
const client = await ParrotLite.connect({
  url: `tcp://127.0.0.1:${port}`, nodeId: 'ledger-writer', codec: 'bin',
});
const samples = [];
let elapsed;
try {
  let start;
  for (const [index, byte] of inputs.entries()) {
    const payload = Uint8Array.of(byte);
    if (index === warmup) start = process.hrtime.bigint();
    const before = process.hrtime.bigint();
    const reply = await client.ask('/jvm/user/version-ledger', 'bin:append', payload);
    if (reply.length !== 1 || reply[0] !== byte) {
      throw new Error(`wrong acknowledged byte at request ${index}`);
    }
    if (index >= warmup) samples.push(Number(process.hrtime.bigint() - before));
  }
  elapsed = Number(process.hrtime.bigint() - start);
} finally {
  client.close();
}
console.log(JSON.stringify({
  elapsed_ns: elapsed, samples_ns: samples, client_peak_kib: process.resourceUsage().maxRSS,
}));
