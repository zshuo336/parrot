// SPDX-License-Identifier: AGPL-3.0-only
use std::{path::PathBuf, sync::OnceLock};

mod fixture_build {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../parrot-abi/tests/common/build.rs"
    ));
}

pub fn fixture() -> &'static PathBuf {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../parrot-abi/tests/fixtures");
        fixture_build::build_fixtures(&root)
            .join(format!(
                "libparrot_abi_hostcomp.{}",
                std::env::consts::DLL_EXTENSION
            ))
            .canonicalize()
            .unwrap()
    })
}
