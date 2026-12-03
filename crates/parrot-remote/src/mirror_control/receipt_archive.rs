// SPDX-License-Identifier: AGPL-3.0-only
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
};
use uuid::Uuid;

// Older WAL readers reject a noncanonical name starting with "seg-".
pub(super) const POINTER: &str = "seg-path-archive.current";
pub(super) const REQUIRED: &str = "seg-path-archive.required";
pub(super) const SNAPSHOT: &str = "settled.json";
pub(super) const MAX_SNAPSHOT: usize = 256 * 1024 * 1024;

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Head {
    pub(super) generation: Uuid,
    pub(super) height: u64,
    pub(super) sha256: [u8; 32],
}
impl Head {
    pub(super) fn directory(&self, root: &Path) -> PathBuf {
        root.join(format!("generation-{}", self.generation))
    }
}

pub(super) fn error(e: impl std::fmt::Display) -> String {
    e.to_string()
}
pub(super) fn read(path: &Path, max: usize) -> Result<Vec<u8>, String> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path).map_err(error)?;
    let meta = file.metadata().map_err(error)?;
    if !meta.is_file() || meta.len() > max as u64 {
        return Err("invalid mirror archive file or size".into());
    }
    let mut bytes = Vec::new();
    file.take(max as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(error)?;
    if bytes.len() > max {
        return Err("mirror archive file exceeds limit".into());
    }
    Ok(bytes)
}
pub(super) fn head(root: &Path) -> Result<Option<Head>, String> {
    let path = root.join(POINTER);
    match fs::symlink_metadata(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            match fs::symlink_metadata(root.join(REQUIRED)) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                _ => Err("missing active mirror archive pointer".into()),
            }
        }
        Ok(_) => serde_json::from_slice(&read(&path, 512)?)
            .map(Some)
            .map_err(error),
        Err(e) => Err(error(e)),
    }
}
pub(super) fn directory(root: &Path, h: &Head) -> Result<PathBuf, String> {
    let dir = h.directory(root);
    if !fs::symlink_metadata(&dir).map_err(error)?.is_dir() {
        return Err("invalid mirror archive directory".into());
    }
    Ok(dir)
}
pub(crate) fn active(root: &Path) -> Result<PathBuf, String> {
    let Some(h) = head(root)? else {
        return Ok(root.into());
    };
    let dir = directory(root, &h)?;
    if !fs::symlink_metadata(dir.join("seg-00000001.log"))
        .map_err(error)?
        .is_file()
    {
        return Err("missing active mirror segment".into());
    }
    Ok(dir)
}
pub(super) fn sync(dir: &Path) -> Result<(), String> {
    fs::File::open(dir)
        .and_then(|f| f.sync_all())
        .map_err(error)
}
pub(super) fn publish(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path.parent().ok_or("missing mirror archive parent")?;
    let mut file = tempfile::NamedTempFile::new_in(parent).map_err(error)?;
    file.write_all(bytes)
        .and_then(|_| file.as_file().sync_all())
        .map_err(error)?;
    file.persist(path).map_err(error)?;
    sync(parent)
}

pub(super) fn checked_bytes(root: &Path, h: &Head) -> Result<Vec<u8>, String> {
    let bytes = read(&directory(root, h)?.join(SNAPSHOT), MAX_SNAPSHOT)?;
    if <[u8; 32]>::from(Sha256::digest(&bytes)) != h.sha256 {
        return Err("mirror archive digest mismatch".into());
    }
    Ok(bytes)
}

pub(super) fn install(
    root: &Path,
    staged: tempfile::TempDir,
    previous: Option<&Head>,
    bytes: &[u8],
    before_switch: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    if bytes.len() > MAX_SNAPSHOT {
        return Err("mirror archive snapshot exceeds limit".into());
    }
    publish(&staged.path().join(SNAPSHOT), bytes)?;
    let h = Head {
        generation: Uuid::new_v4(),
        height: previous
            .map_or(0, |p| p.height)
            .checked_add(1)
            .ok_or("mirror archive height exhausted")?,
        sha256: Sha256::digest(bytes).into(),
    };
    fs::rename(staged.path(), h.directory(root)).map_err(error)?;
    sync(root)?;
    checked_bytes(root, &h)?;
    before_switch()?;
    publish(&root.join(POINTER), &serde_json::to_vec(&h).map_err(error)?)?;
    publish(&root.join(REQUIRED), b"mirror-path-archive-v1")
}
