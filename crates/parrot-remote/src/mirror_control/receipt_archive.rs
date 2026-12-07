// SPDX-License-Identifier: AGPL-3.0-only
mod recovery;
pub(super) use recovery::visit_chain;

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
fn synced_temp_file(parent: &Path, bytes: &[u8]) -> Result<tempfile::NamedTempFile, String> {
    write_synced(
        tempfile::NamedTempFile::new_in(parent).map_err(error)?,
        bytes,
    )
}
fn write_synced(
    mut file: tempfile::NamedTempFile,
    bytes: &[u8],
) -> Result<tempfile::NamedTempFile, String> {
    file.write_all(bytes)
        .and_then(|_| file.as_file().sync_all())
        .map_err(error)?;
    Ok(file)
}

fn publish(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path.parent().ok_or("missing mirror archive parent")?;
    synced_temp_file(parent, bytes)?
        .persist(path)
        .map_err(error)?;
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
    let pointer = recovery::pointer(root, &serde_json::to_vec(&h).map_err(error)?)?;
    // Persist the recovery record before its candidate can become visible.
    sync(root)?;
    let pointer = pointer.into_temp_path().keep().map_err(error)?;
    let generation = h.directory(root);
    if let Err(e) = fs::rename(staged.path(), &generation) {
        fs::remove_file(&pointer).map_err(error)?;
        return Err(error(e));
    }
    let switch = || -> Result<(), String> {
        sync(root)?;
        checked_bytes(root, &h)?;
        before_switch()?;
        fs::rename(&pointer, root.join(POINTER)).map_err(error)?;
        Ok(())
    };
    if let Err(cause) = switch() {
        // The old pointer is still authoritative. Only discard this attempt.
        recovery::discard_candidate(root, &h)
            .map_err(|e| format!("{cause}; removing {}: {e}", generation.display()))?;
        fs::remove_file(pointer).map_err(error)?;
        sync(root).map_err(error)?;
        return Err(cause);
    }
    // Once the pointer rename succeeds, recovery can select the new directory
    // even if a later sync or required-marker write reports an error.
    sync(root)?;
    publish(&root.join(REQUIRED), b"mirror-path-archive-v1")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stage(root: &Path) -> tempfile::TempDir {
        let staged = tempfile::tempdir_in(root).unwrap();
        fs::write(staged.path().join("seg-00000001.log"), b"pending").unwrap();
        staged
    }

    fn generations(root: &Path) -> Vec<PathBuf> {
        fs::read_dir(root)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("generation-")
            })
            .collect()
    }

    #[test]
    fn rejected_switch_keeps_only_the_active_generation() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        install(root, stage(root), None, b"first", || Ok(())).unwrap();
        let first = head(root).unwrap().unwrap();
        for _ in 0..2 {
            let error = install(root, stage(root), Some(&first), b"second", || {
                Err("stop".into())
            });
            assert_eq!(error.unwrap_err(), "stop");
            assert_eq!(
                checked_bytes(root, &head(root).unwrap().unwrap()).unwrap(),
                b"first"
            );
            assert_eq!(generations(root), [first.directory(root)]);
        }
        install(root, stage(root), Some(&first), b"second", || Ok(())).unwrap();
        assert_eq!(generations(root).len(), 2);
        assert_eq!(
            checked_bytes(root, &head(root).unwrap().unwrap()).unwrap(),
            b"second"
        );
    }

    #[test]
    fn pointer_rename_failure_removes_the_unpublished_generation() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        fs::create_dir(root.join(POINTER)).unwrap();
        assert!(install(root, stage(root), None, b"first", || Ok(())).is_err());
        assert!(generations(root).is_empty());
        fs::remove_dir(root.join(POINTER)).unwrap();
        install(root, stage(root), None, b"first", || Ok(())).unwrap();
        assert_eq!(generations(root).len(), 1);
    }

    #[test]
    fn failure_after_pointer_publication_keeps_the_selected_generation() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        fs::create_dir(root.join(REQUIRED)).unwrap();
        assert!(install(root, stage(root), None, b"first", || Ok(())).is_err());
        let committed = head(root).unwrap().unwrap();
        assert_eq!(checked_bytes(root, &committed).unwrap(), b"first");
        assert_eq!(
            fs::read(active(root).unwrap().join("seg-00000001.log")).unwrap(),
            b"pending"
        );
    }
}
