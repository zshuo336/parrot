# Linux Wire ledger benchmark

Python and TypeScript each write to the same JVM test component through the public Wire gateway. Each process uses one loopback TCP connection and waits for each ASK reply. The runner starts a fresh JVM, deploys the stateful component through the admin interface, warms up with 256 appends, then measures 2,048 appends. Each pair uses the same generated input and alternates client order. After the writer exits, an independent session checks a refused zero byte and reads the complete history. The runner requires component stop, rejection of a subsequent lookup, gateway exit and port release before accepting a trial.

On Linux with JDK 21, Maven, Node.js, npm, Python 3.11+, and util-linux taskset, run the following from the repository root.

```sh
(cd interop/typescript-lite && npm ci)
make build-ts build-jvm
python3 bench/wire-ledger/run.py /tmp/parrot-ledger-run --pairs 6
```

Choose a new output directory. The first four logical CPUs in the launching process's affinity mask are used. The JVM runs on the first two, the measured client on the next two. Use `taskset -c` on the runner to choose the CPUs. JVM dependencies come from the normal Maven classpath file. `PARROT_JVM_CP` can select other built artifacts and must include the version ledger test class.

Each trial saves the submitted bytes, independently read history, per-request durations, JVM output and a verified result. Throughput includes reply checks and loop overhead. P50 is the median of the individual durations and P99 is the nearest-rank percentile. Linux reports the writer's lifetime peak RSS after the connection closes and the JVM's high-water RSS after ledger retirement. Memory includes runtime startup. This workload exercises a singleton actor with one-byte appends at concurrency one. Report any additional load, hardware and runtime versions with the results.
