# Envelope and message pool memory safety

This independent workspace imports the actual production `single_alloc.rs` by
path and runs the same allocation/unwind contracts as the root integration test.
It uses the real `parrot-api` types, production `parrot::thread::ReplyReceiver`,
and the repository's selected Tokio source;
there is no copied allocator implementation or substitute reply type.

This workspace is outside the root workspace. A root `cargo test --workspace`
does not execute its tests. For a native run, use
`cargo test --locked --manifest-path poc/envelope-safety/Cargo.toml --all-targets`.
Native allocation/unwind checks do not replace the interpreter run below.

Run `CARGO_BUILD_JOBS=2 ./scripts/miri.sh` from the repository root. The script
interprets all unit/integration targets with strict provenance and default leak
checking. It requires an installed nightly Miri component and rust-src. An
explicit test filter narrows the selected cases; an unmatched filter is an error.

The same script runs a core library test of the production timer registry.
`./scripts/miri.sh pinned_timer_owner` exercises abandonment before and after
the first poll, generation shutdown and normal completion. The test moves the
outer task and checks the inner future's address, registration and ticket
through disposal.

The shared message pool tests exercise the public production API. They check
the wrapper layout, the identity and contents of reused allocations, per-thread
counters, the 4 KiB inline admission boundary and exactly-once disposal across
acquisition, return and cache clearing.
Run `./scripts/miri.sh pool_` to select these tests.

The envelope tests check the standalone public envelope API. Thread mailboxes currently use
`AskEnvelope`/`AskPayload`; this harness does not claim that SingleAllocEnvelope
is their active path, nor does it replace engine, scheduler or end-to-end tests.
`new` allocates one message block; `new_ask` also allocates a oneshot state. Payload-
owned resources and complete actor exchanges have additional independent costs.
The shared contracts check independent reply ownership after transfer, mismatched
downcasts and over-aligned zero-sized payloads. The combined retirement test runs
all 12 combinations of three operations (drop, successful downcast, caller unwind)
and two independently failing callbacks (payload disposal and reply wake). It checks
which failure reaches the caller, how often each callback runs, whether the receiver
observes closure and whether the allocator frees the original message block.
Production integration, coverage and performance remain separate acceptance work
under K11/K21/K22/K26.

The `envelope_operations` target uses libFuzzer and AddressSanitizer to exercise
two public envelopes together. The first byte selects ask or tell for each
request. Up to 64 further bytes select a request and an operation. The model
checks disposal of each payload and reply after every step, one-time transfer
of each sender, and the identity of each delivered or rejected reply. The
regular Cargo and Miri suites replay fixed traces with the same model.

From the repository root, run a bounded campaign with

```sh
cargo install --locked cargo-fuzz --version 0.13.1
cargo fetch --locked --manifest-path poc/envelope-safety/Cargo.toml
cargo +nightly fuzz run --dev --fuzz-dir poc/envelope-safety --features fuzzing envelope_operations -- -max_len=65 -runs=15000
```

For exact replay, pass the saved input file immediately after
`envelope_operations` and before `--`. The standalone allocation test also
records where a large message's destructor runs and checks that its entire
body stays inside the original allocation when the envelope is discarded.
