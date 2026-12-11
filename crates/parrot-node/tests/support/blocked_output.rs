// SPDX-License-Identifier: AGPL-3.0-only
use std::{io::Write, os::fd::OwnedFd, os::unix::net::UnixStream, process::Stdio};

// Block the CLI at its first flushed progress line after participant publication.
pub(crate) fn full_output() -> (UnixStream, Stdio) {
    let (reader, mut writer) = UnixStream::pair().unwrap();
    writer.set_nonblocking(true).unwrap();
    for bytes in [&[0u8; 4096][..], &[0u8][..]] {
        loop {
            match writer.write(bytes) {
                Ok(n) => assert!(n > 0),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) => panic!("fill output socket: {e}"),
            }
        }
    }
    writer.set_nonblocking(false).unwrap();
    (reader, OwnedFd::from(writer).into())
}
