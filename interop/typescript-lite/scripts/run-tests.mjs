// SPDX-License-Identifier: AGPL-3.0-only
import { spawnSync } from 'node:child_process';
import { readdirSync } from 'node:fs';

const performanceTest = 'tests/decoder_perf.test.mjs';
const otherTests = readdirSync('tests').filter(name => name.endsWith('.test.mjs'))
  .map(name => 'tests/' + name).filter(file => file !== performanceTest).sort();

// Keep the 100 ms decoder budget independent of CPU use by sibling test processes.
for (const files of [[performanceTest], otherTests]) {
  const run = spawnSync(process.execPath, ['--test', ...files], {stdio: 'inherit'});
  if (run.error) throw run.error;
  if (run.status !== 0) process.exit(run.status ?? 1);
}
