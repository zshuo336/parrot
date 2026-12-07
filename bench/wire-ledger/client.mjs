// SPDX-License-Identifier: AGPL-3.0-only
import { readFile } from 'node:fs/promises';
import { ParrotLite } from '../../interop/typescript-lite/dist/index.js';

const [port, inputFile, warmupArg, writersArg = '1', topology = 'independent'] = process.argv.slice(2);
const inputs = await readFile(inputFile);
const warmup = Number(warmupArg);
const writers = Number(writersArg);
const clients = [];

async function writeEntries(client, lane, first, limit, origin) {
  const windows = [];
  for (let index = first + lane; index < limit; index += writers) {
    const byte = inputs[index];
    const payload = Uint8Array.of(byte);
    const before = process.hrtime.bigint();
    const reply = await client.ask('/jvm/user/version-ledger', 'bin:append', payload);
    if (reply.length !== 1 || reply[0] !== byte) {
      throw new Error(`wrong acknowledged byte at writer ${lane}, entry ${index}`);
    }
    if (origin !== undefined) {
      windows.push([Number(before - origin), Number(process.hrtime.bigint() - origin)]);
    }
  }
  return windows;
}

let elapsed, windows;
try {
  for (let lane = 0; lane < (topology === 'shared' ? 1 : writers); lane++) {
    clients.push(await ParrotLite.connect({
      url: `tcp://127.0.0.1:${port}`, nodeId: `ledger-writer-${lane}`, codec: 'bin',
    }));
  }
  const lanes = Array.from({ length: writers }, (_, i) => clients[i % clients.length]);
  await Promise.all(lanes.map((client, lane) => writeEntries(client, lane, 0, warmup)));
  const start = process.hrtime.bigint();
  windows = await Promise.all(lanes.map((client, lane) =>
    writeEntries(client, lane, warmup, inputs.length, start)));
  elapsed = Number(process.hrtime.bigint() - start);
} finally {
  for (const client of clients) client.close();
}
const status = await readFile('/proc/self/status', 'utf8');
const peak = /^VmHWM:\s+(\d+) kB$/m.exec(status);
if (!peak) throw new Error('missing Linux VmHWM for ledger client');
console.log(JSON.stringify({
  elapsed_ns: elapsed, windows_ns: windows, connections: clients.length,
  samples_ns: windows.flatMap(lane => lane.map(([begin, end]) => end - begin)),
  client_peak_kib: Number(peak[1]),
}));
