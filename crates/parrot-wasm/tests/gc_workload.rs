// SPDX-License-Identifier: AGPL-3.0-only
#![cfg(feature = "runtime")]

use parrot_wasm::{HostCtx, WasmConfig, WasmRuntime};
use std::sync::Barrier;

#[test]
fn concurrent_engines_compile_and_sum_batches_in_guest_gc_arrays() {
    let start = Barrier::new(4);
    std::thread::scope(|scope| {
        for worker in 0..4 {
            let start = &start;
            scope.spawn(move || {
                let runtime = WasmRuntime::new(WasmConfig {
                    epoch_deadline: 1000,
                    ..Default::default()
                })
                .unwrap();
                start.wait();
                let mut guest = runtime
                    .instantiate_bytes(include_bytes!("fixtures/gc-sum.wat"), HostCtx::default())
                    .unwrap();
                guest.on_start().unwrap();
                for batch in 0..512 {
                    let sample = ((batch + worker) % 251) as u8;
                    let result = guest.handle("sum", &[sample; 256]).unwrap();
                    assert_eq!(result, (u32::from(sample) * 256).to_le_bytes());
                }
                guest.on_drain().unwrap();
            });
        }
    });
}
