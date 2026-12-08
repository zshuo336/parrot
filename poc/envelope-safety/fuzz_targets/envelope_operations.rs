// SPDX-License-Identifier: AGPL-3.0-only
#![no_main]
#[path = "../../../crates/parrot/tests/support/single_alloc_operations.rs"]
mod operations;

libfuzzer_sys::fuzz_target!(|data: &[u8]| operations::replay(data));
