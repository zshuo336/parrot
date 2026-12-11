// SPDX-License-Identifier: AGPL-3.0-only
use std::ffi::OsString;
use std::fs;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};

pub fn create_native_subdir(root: &Path, label: &str) -> PathBuf {
    let mut name = label.as_bytes().to_vec();
    name.extend_from_slice(b"-\xff");
    let path = root.join(OsString::from_vec(name));
    match fs::create_dir(&path) {
        Ok(()) => path,
        // APFS requires valid UTF-8. Still exercise the native CLI and FFI
        // path handling with a non-ASCII directory on that filesystem.
        Err(e) if e.raw_os_error() == Some(libc::EILSEQ) => {
            let path = root.join(format!("{label}-收件箱"));
            fs::create_dir(&path).unwrap();
            path
        }
        Err(e) => panic!("create {path:?}: {e}"),
    }
}
