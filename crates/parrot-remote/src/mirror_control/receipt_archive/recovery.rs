// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use std::collections::HashSet;

const NEXT: &str = ".mirror-archive-next-";
const DISCARD: &str = ".mirror-archive-discard-";

// The stable root WAL lock is held for both archive publication and recovery.
// A pending pointer moves atomically to POINTER on commit. Its directory may
// have been installed before the previous writer died.
pub(super) fn pointer(root: &Path, bytes: &[u8]) -> Result<tempfile::NamedTempFile, String> {
    let file = tempfile::Builder::new()
        .prefix(NEXT)
        .tempfile_in(root)
        .map_err(error)?;
    write_synced(file, bytes)
}

fn suffix(name: &str, prefix: &str) -> bool {
    name.strip_prefix(prefix)
        .is_some_and(|s| s.len() == 6 && s.bytes().all(|c| c.is_ascii_alphanumeric()))
}

fn is_discard(name: &str) -> bool {
    name.strip_prefix(DISCARD).is_some_and(|id| {
        Uuid::try_parse(id).is_ok_and(|parsed| parsed.hyphenated().to_string() == id)
    })
}

pub(super) fn discard_candidate(root: &Path, h: &Head) -> Result<(), String> {
    let candidate = h.directory(root);
    let trash = root.join(format!("{DISCARD}{}", h.generation));
    fs::rename(candidate, &trash).map_err(error)?;
    sync(root)?;
    // A restart recognizes the directory even if removal stops halfway.
    fs::remove_dir_all(trash).map_err(error)
}

fn recover(root: &Path, committed: &HashSet<Uuid>) -> Result<(), String> {
    let mut changed = false;
    for entry in fs::read_dir(root).map_err(error)? {
        let entry = entry.map_err(error)?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let path = entry.path();
        let kind = entry.file_type().map_err(error)?;
        if kind.is_dir() && (suffix(name, ".mirror-archive-") || is_discard(name)) {
            fs::remove_dir_all(path).map_err(error)?;
        } else if kind.is_file() && (suffix(name, NEXT) || suffix(name, ".tmp")) {
            let owned = suffix(name, NEXT);
            let bytes = match read(&path, 512) {
                Ok(bytes) => bytes,
                Err(e) if owned => return Err(e),
                Err(_) => continue,
            };
            let h = serde_json::from_slice::<Head>(&bytes).ok();
            if let Some(h) = h {
                let dir = h.directory(root);
                match fs::symlink_metadata(&dir) {
                    Ok(m) if m.is_dir() && checked_bytes(root, &h).is_ok() => {
                        if !committed.contains(&h.generation) {
                            discard_candidate(root, &h)?;
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound && owned => {}
                    _ if !owned => continue,
                    _ => return Err("invalid pending mirror archive generation".into()),
                }
            } else if !owned {
                continue;
            }
            fs::remove_file(path).map_err(error)?;
        } else {
            continue;
        }
        changed = true;
    }
    if changed {
        sync(root)?;
    }
    Ok(())
}

pub(in crate::mirror_control) fn visit_chain(
    root: &Path,
    mut visit: impl FnMut(&Head) -> Result<Option<Head>, String>,
) -> Result<(), String> {
    let mut current = head(root)?;
    let mut committed = HashSet::new();
    while let Some(h) = current {
        if !committed.insert(h.generation) {
            return Err("repeated mirror archive generation".into());
        }
        current = visit(&h)?;
    }
    // Each journal has validated the full ancestry, including snapshot digests
    // and predecessor heights. A corrupt chain must never authorize deletion.
    if !committed.is_empty() {
        match fs::symlink_metadata(root.join(REQUIRED)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                publish(&root.join(REQUIRED), b"mirror-path-archive-v1")?;
            }
            Err(e) => return Err(error(e)),
            Ok(_) => {}
        }
    }
    recover(root, &committed)
}
