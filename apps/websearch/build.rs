// SPDX-License-Identifier: AGPL-3.0-only
use std::{env, process::Command};

fn main() {
    let status = Command::new("python3")
        .args(["source_bundle.py", "--pack"])
        .arg(env::var_os("OUT_DIR").expect("Cargo OUT_DIR"))
        .status()
        .expect("Python 3 is required to package the Websearch source");
    assert!(status.success(), "could not package the Websearch source");
}
