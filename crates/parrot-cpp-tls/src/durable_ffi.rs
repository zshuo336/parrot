// SPDX-License-Identifier: AGPL-3.0-only
use parrot_remote::tls::TlsConfig;
use std::{
    ffi::{c_char, CStr, OsStr},
    os::unix::ffi::OsStrExt,
    panic::{catch_unwind, AssertUnwindSafe},
    path::Path,
};

pub(super) const INVALID: i32 = -1;
pub(super) const CLOSED: i32 = -2;
pub(super) const RUNTIME: i32 = -7;

pub(super) fn status(f: impl FnOnce() -> Result<(), i32>) -> i32 {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(Ok(())) => 0,
        Ok(Err(rc)) => rc,
        Err(_) => RUNTIME,
    }
}

// These borrows are valid only while the synchronous C call is active.
unsafe fn cstr<'a>(value: *const c_char) -> Result<&'a CStr, i32> {
    if value.is_null() {
        Err(INVALID)
    } else {
        Ok(CStr::from_ptr(value))
    }
}
pub(super) unsafe fn text<'a>(value: *const c_char) -> Result<&'a str, i32> {
    cstr(value)?.to_str().map_err(|_| INVALID)
}
pub(super) unsafe fn path<'a>(value: *const c_char) -> Result<&'a Path, i32> {
    let bytes = cstr(value)?.to_bytes();
    if bytes.is_empty() {
        return Err(INVALID);
    }
    Ok(Path::new(OsStr::from_bytes(bytes)))
}
pub(super) unsafe fn credentials(directory: *const c_char) -> Result<TlsConfig, i32> {
    let dir = path(directory)?;
    TlsConfig::from_file_paths(
        &dir.join("cert.pem"),
        &dir.join("key.pem"),
        &dir.join("ca.pem"),
    )
    .map_err(|_| INVALID)
}
pub(super) fn runtime() -> Result<tokio::runtime::Runtime, i32> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|_| RUNTIME)
}
