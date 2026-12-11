// SPDX-License-Identifier: AGPL-3.0-only
use std::{env, path::Path, process::Command};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let platform = env::var("CARGO_CFG_TARGET_OS").unwrap();
    if platform != "linux" && platform != "macos" {
        return;
    }

    // The host opens a verified copy from a fresh directory. An rpath relative
    // to Cargo's original output, or Cargo's test environment, cannot follow it.
    let flags = env::var("CARGO_ENCODED_RUSTFLAGS").unwrap_or_default();
    let result = Command::new(env::var_os("RUSTC").unwrap())
        .args(flags.split('\x1f').filter(|flag| !flag.is_empty()))
        .args([
            "--target",
            &env::var("TARGET").unwrap(),
            "--print",
            "target-libdir",
        ])
        .output()
        .expect("query the target Rust runtime directory");
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let libdir = std::str::from_utf8(&result.stdout).unwrap().trim_end();
    assert!(
        Path::new(libdir).is_absolute(),
        "expected an absolute target-libdir"
    );
    for argument in ["-Xlinker", "-rpath", "-Xlinker", libdir] {
        println!("cargo:rustc-link-arg-cdylib={argument}");
    }
}
