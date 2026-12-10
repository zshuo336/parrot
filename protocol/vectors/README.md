# Shared Codec Vectors

`wire1.json` is an append-only Wire1.0 codec corpus. The original four named
objects and their bytes are frozen. Candidate563 adds29 rows, producing33:
every one of the16 recognized frame types, each individual16-bit flag position,
all flags together, unsigned64 IDs around the JavaScript precision and signed64
boundaries, unsigned32 sequence boundaries, and unsigned8 hop extremes.
Paths and keys include multibyte Unicode; the full-header reply also includes
a BOM, quote, backslash, newline and braces. Payloads remain arbitrary bytes.

These are **structural codec fixtures**. A recognized frame type, arbitrary
control payload or preserved flag does not imply that an ingress dispatcher
can execute it. In particular, FRAGMENT and unsupported payload flags can be
structurally decoded while execution is rejected. This corpus does not change
handshake phases, trace propagation, ordering or durable-delivery guarantees.

All integers are exact unsigned JSON integer tokens. `flags` and `sequence`
default to zero when absent; zero fields remain omitted by the Rust exporter
to preserve the original four objects. Do not convert a64-bit ID through a
floating-point number before comparing it with a codec result.

The canonical definitions are the independent frame fields and literal bytes
in Rust `frame::golden_vectors()`. The `dump-vectors` binary exports the same
objects, including nonzero flags and sequence. Its unit test compares the
complete document with this JSON. All available language consumers must read
every row; adding rows must not require changing a four-row count assertion.

The test layers serve different contracts:

- `wire1.json`: valid structural frames, independently stated fields/bytes,
  encode/decode agreement, every split point and complete pipeline order.
- `wire1-boundaries.tsv`: malformed and partial frame classification.
- `error-payloads.tsv`: typed error payload acceptance/rejection.
- `admin_v2.json`: administrative command/reply payloads.

Required Rust verification includes `frame_golden*` library tests and
`wire_export_matches_shared_frozen_objects` in the `dump-vectors` binary, in
debug and release configurations. Candidate563 has only Rust syntax/static
data inspection until those builds run. The local C++/JVM/Python/TS/Erlang
results do not substitute for Rust compilation or cross-host interoperability.
