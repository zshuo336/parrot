// SPDX-License-Identifier: AGPL-3.0-only
import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { existsSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { promisify } from "node:util";

const [port, root] = process.argv.slice(2);
const { ParrotLite } = await import(process.env.PARROT_TS_ENTRY ?? "../../dist/index.js");
const pem = (file) => readFileSync(join(root, "ts", file), "utf8");
const peer = await ParrotLite.connect({
  url: `tls://127.0.0.1:${port}`, nodeId: "ts.test", codec: "bin",
  tls: { ca: pem("ca.pem"), cert: pem("cert.pem"), key: pem("key.pem"), serverName: "rust.test" },
});
const ledger = [];
let rejected = 0;
const unsupported = process.env.PARROT_TS_NO_COMPLETION === "1";
try {
  peer.spawn("ledger", {
    async onTell(key, bytes) {
      assert.equal(key, "bin:u:Echo");
      assert.equal(bytes.length, 1);
      const value = bytes[0];
      if (value === 255) {
        ++rejected;
        throw new Error("ledger rejected 255");
      }
      if (!ledger.length) {
        writeFileSync(join(root, "jvm", "entered"), "");
        const deadline = Date.now() + 4000;
        while (!existsSync(join(root, "jvm", "release"))) {
          if (Date.now() >= deadline) throw new Error("sender did not release first write");
          await delay(5);
        }
      }
      ledger.push(value);
    },
  });
  const { stdout } = await promisify(execFile)("java", [
    "-cp", process.env.PARROT_JVM_CP, "parrot.protocol.jvm.TypeScriptDeliverySender",
    port, join(root, "jvm"), ...(unsupported ? ["unsupported"] : []),
  ], { timeout: 25000, killSignal: "SIGKILL" });
  process.stdout.write(stdout);
  if (unsupported) {
    assert.deepEqual(ledger, []);
    assert.equal(rejected, 0);
    assert.equal(existsSync(join(root, "jvm", "entered")), false, "legacy handler ran without completion support");
    console.log("TS legacy ledger: callbacks=0");
  } else {
    assert.deepEqual(ledger, [7, 3, 7], "TypeScript ledger differs from acknowledged writes");
    assert.equal(rejected, 1, "expected exactly one rejected callback");
    console.log("TS ledger: 7 3 7; rejected=1");
  }
} finally {
  peer.close();
}
