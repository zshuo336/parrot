# Linux Wire ledger benchmark

C++, Python and TypeScript write to the same JVM test component through the public Wire gateway. Each trial starts a fresh JVM, deploys the singleton through its admin interface, warms up with 256 one-byte appends, then measures 2,048 appends over loopback TCP. Each pair uses the same generated input and alternates client order. An independent connection checks refusal of a zero byte and reads the entire history. A successful trial also requires a stop receipt, rejection of a subsequent lookup, gateway exit and port release.

On Linux with JDK 21, Maven, Node.js, npm, Python 3.11+, and util-linux taskset, run the following from the repository root.

```sh
(cd interop/typescript-lite && npm ci)
make build-ts build-jvm
python3 bench/wire-ledger/run.py /tmp/parrot-ledger-serial --pairs 6
python3 bench/wire-ledger/run.py /tmp/parrot-ledger-four --pairs 6 --writers 4
python3 bench/wire-ledger/run.py /tmp/parrot-ledger-cpp --pairs 6 --clients cpp typescript
python3 bench/wire-ledger/run.py /tmp/parrot-shared-four --pairs 6 --clients cpp typescript --writers 4 --shared-connection
```

`--clients` selects two clients and defaults to Python and TypeScript. For C++, the runner compiles the driver and production Lite transport with a C++17 compiler (`CXX` or `c++`). The driver uses the public C ABI with `PL_CODEC_BIN`. Use one writer for a serial C++ trial. With `--shared-connection`, C++ threads call the public blocking ASK concurrently on the same process-local connection and TypeScript runs the same number of asynchronous writers on one socket. The C++ driver checks for zero active calls after warmup and again after measurement.

Choose a new output directory for each run. The first four logical CPUs in the launching process's affinity mask are used. The JVM runs on the first two, the client process on the next two. Use `taskset -c` on the runner to choose the CPUs. JVM dependencies come from the normal Maven classpath file. `PARROT_JVM_CP` can select other built artifacts and must include the version ledger test class.

`--writers` accepts 1 (default), 2, 4 or 8. Each writer waits for its previous ASK to finish. By default each uses a distinct node identity and persistent connection. Shared-connection trials use one node identity and multiplex correlations on one socket. All writers in a trial use the same client language, share a process and wait for every warmup reply before the measurement begins. Total work and CPU budgets stay fixed. The benchmark checks that the requested number of ASK intervals actually overlapped in the client process.

Writers use disjoint sets of nonzero byte values. An independent reader can therefore reconstruct each writer's exact sequence from the stored ledger and check the warmup boundary. The stored order must also respect replies observed before another invocation. Concurrent writes with overlapping request intervals may appear in either order. The runner saves the inputs, stored history, monotonic intervals, and per-request durations.

Throughput includes reply checks and loop overhead. P50 is the median of the individual durations and P99 is the nearest-rank percentile. After the connections close, each client reads Linux VmHWM from /proc/self/status. This measures the current executable's resident-memory high-water mark through the workload. The runner reads the JVM's VmHWM after ledger retirement. Memory includes runtime startup. The ledger lives in the JVM process. Disk durability and crash recovery require separate workloads.

## Erlang and JVM on the same workload

Install Erlang/OTP with `erlc` and `escript` in addition to the JVM build dependencies. Run the following on Linux for serial and concurrent measurements.

```sh
python3 bench/wire-ledger/engines.py /tmp/parrot-engines-serial --pairs 6
python3 bench/wire-ledger/engines.py /tmp/parrot-engines-four --pairs 6 --writers 4
```

The Python client uses the admin-published path `/user/version-ledger` on both gateways. The runner records each gateway’s resident set immediately after the measured writes, along with the separate deployment VM on Erlang. Each pair uses identical input, CPU affinity, warmup, client and history checks. After Stop the runner checks refusal on the old path, redeploys at the same path, reads an empty history and stops the replacement. On Erlang it also verifies that each guest PID and snapshot disappeared. The JVM ledger runs inside the gateway.
