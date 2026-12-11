// SPDX-License-Identifier: AGPL-3.0-only
//! Offline transfer under the existing receiver identity. Private directories
//! and the operator's seal receipt must be protected like the inbox itself.
use super::*;
use sha2::{Digest, Sha256};
use std::fs;
use uuid::Uuid;

const LOCK: &str = ".parrot-inbox.lock";
const RECEIVED: &str = "inbox.received";

fn exists(path: &Path) -> Result<bool, InboxError> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(storage(e)),
    }
}

fn bounded(path: &Path, limit: usize) -> Result<Vec<u8>, InboxError> {
    let file = open_regular(path, OpenKind::Read).map_err(InboxError::Storage)?;
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(storage)?;
    if bytes.len() > limit {
        return Err(InboxError::Capacity);
    }
    Ok(bytes)
}

fn sync(directory: &Path) -> Result<(), InboxError> {
    sync_dir(directory).map_err(InboxError::Storage)
}

fn create(path: &Path, bytes: &[u8]) -> Result<(), InboxError> {
    let parent = path
        .parent()
        .ok_or_else(|| InboxError::Invalid("missing parent".into()))?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent).map_err(storage)?;
    tmp.write_all(bytes).map_err(storage)?;
    tmp.as_file().sync_all().map_err(storage)?;
    tmp.persist_noclobber(path).map_err(|e| storage(e.error))?;
    sync(parent)
}

fn existing_owner(dir: &Path) -> Result<WalOwner, InboxError> {
    // Do not initialize a new receiver when a transfer argument names the wrong directory.
    if !exists(&dir.join(LOCK))? {
        return Err(InboxError::Invalid("missing inbox owner".into()));
    }
    inbox_owner(dir, &dir.join("inbox.state"))
}

fn marker(id: Uuid) -> String {
    format!("PINBOX-RECEIVE1:{id}")
}

/// Prepare an existing private, unused directory. The lock marker keeps old
/// and new runtimes from initializing an empty business state during transfer.
pub fn prepare(directory: &Path) -> Result<Uuid, InboxError> {
    let dir = directory.canonicalize().map_err(storage)?;
    let lock = dir.join(LOCK);
    if !exists(&lock)? {
        if exists(&dir.join("inbox.state"))?
            || exists(&dir.join("inbox.next"))?
            || exists(&dir.join(RECEIVED))?
        {
            return Err(InboxError::Invalid(
                "destination already contains inbox state".into(),
            ));
        }
        create(&lock, marker(Uuid::new_v4()).as_bytes())?;
    }
    let _owner = existing_owner(&dir)?;
    let data = bounded(&lock, 64)?;
    let id = std::str::from_utf8(&data)
        .ok()
        .and_then(|s| s.strip_prefix("PINBOX-RECEIVE1:"))
        .and_then(|s| Uuid::parse_str(s).ok())
        .ok_or_else(|| InboxError::Invalid("destination is not prepared for transfer".into()))?;
    sync(&dir)?;
    if let Some(parent) = dir.parent() {
        sync(parent)?;
    }
    Ok(id)
}

fn fingerprint(ticket: Uuid, data: &[u8]) -> String {
    let mut hash = Sha256::new();
    hash.update(b"parrot-inbox-handoff-v1");
    hash.update(ticket.as_bytes());
    hash.update(data);
    format!("{ticket}:{:x}", hash.finalize())
}

/// Fence an idle source before returning a receipt. Copy the returned file
/// to the recipient after success. Retrying with the same ticket recovers a
/// rename whose directory sync or acknowledgement was interrupted.
pub fn seal(
    dir: &Path,
    ticket: Uuid,
    node: &str,
    path: &str,
    limits: InboxLimits,
) -> Result<(PathBuf, String), InboxError> {
    lock_for_seal(dir, ticket, node, path, limits)?.finish()
}

/// An idle source reserved for an offline handoff. Dropping this guard before
/// finishing leaves the committed snapshot in place.
pub struct InboxSeal {
    _owner: WalOwner,
    main: PathBuf,
    sealed: PathBuf,
    needs_rename: bool,
    receipt: String,
}

/// Reserve and validate a member without sealing it. Group coordinators can
/// acquire every member first, then close public access before sealing any.
pub fn lock_for_seal(
    dir: &Path,
    ticket: Uuid,
    node: &str,
    path: &str,
    limits: InboxLimits,
) -> Result<InboxSeal, InboxError> {
    limits.validate()?;
    let main = dir.join("inbox.state");
    let sealed = dir.join(format!("inbox.sealed-{ticket}"));
    let needs_rename = exists(&main)?;
    let owner = if needs_rename {
        let (store, pending) = Store::open(dir.into(), node.into(), path.into(), None, limits)?;
        if pending.is_some() {
            return Err(InboxError::Invalid(
                "settle the admitted message before transfer".into(),
            ));
        }
        if exists(&sealed)? {
            return Err(InboxError::Invalid(
                "seal already exists for this ticket".into(),
            ));
        }
        store.owner
    } else {
        let owner = existing_owner(dir)?;
        if exists(&main)? || !exists(&sealed)? {
            return Err(InboxError::Invalid("no matching sealed source".into()));
        }
        owner
    };
    let source = if needs_rename { &main } else { &sealed };
    if !needs_rename {
        let file = open_regular(source, OpenKind::Read).map_err(InboxError::Storage)?;
        let (body, pending) = snapshot::read(file, limits)?;
        let saved = snapshot::decode_state(&body, limits)?;
        if pending.is_some() || saved.node != node || saved.path != path {
            return Err(InboxError::Invalid(
                "sealed receiver binding or phase mismatch".into(),
            ));
        }
    }
    let receipt = fingerprint(ticket, &bounded(source, limits.max_snapshot_bytes)?);
    Ok(InboxSeal {
        _owner: owner,
        main,
        sealed,
        needs_rename,
        receipt,
    })
}

impl InboxSeal {
    /// Make the source seal durable and return its snapshot and receipt.
    pub fn finish(self) -> Result<(PathBuf, String), InboxError> {
        if self.needs_rename {
            fs::rename(&self.main, &self.sealed).map_err(storage)?;
        }
        sync(self.sealed.parent().expect("snapshot in inbox directory"))?;
        Ok((self.sealed, self.receipt))
    }
}

/// Install a sealed snapshot into its prepared directory. Business conversion
/// finishes in private staging storage before the destination can open.
pub fn receive(
    dir: &Path,
    input: &Path,
    receipt: &str,
    node: &str,
    path: &str,
    schema: InboxStateMigration,
    limits: InboxLimits,
) -> Result<u64, InboxError> {
    limits.validate()?;
    let ticket = receipt
        .split_once(':')
        .and_then(|(t, _)| Uuid::parse_str(t).ok())
        .ok_or_else(|| InboxError::Invalid("invalid transfer receipt".into()))?;
    let bytes = bounded(input, limits.max_snapshot_bytes)?;
    if fingerprint(ticket, &bytes) != receipt {
        return Err(InboxError::Invalid("transfer digest mismatch".into()));
    }
    let owner = existing_owner(dir)?;
    let lock = bounded(&dir.join(LOCK), 64)?;
    let main = dir.join("inbox.state");
    let received = dir.join(RECEIVED);
    if lock.is_empty() {
        if !exists(&main)? || !exists(&received)? {
            return Err(InboxError::Invalid(
                "destination is not awaiting this transfer".into(),
            ));
        }
        let record = bounded(&received, 160)?;
        let revision = std::str::from_utf8(&record)
            .ok()
            .and_then(|s| s.split_once(' '))
            .and_then(|(r, v)| (r == receipt).then(|| v.parse::<u64>().ok()).flatten())
            .ok_or_else(|| {
                InboxError::Invalid("destination contains a different transfer".into())
            })?;
        let (body, _) = snapshot::read(
            open_regular(&main, OpenKind::Read).map_err(InboxError::Storage)?,
            limits,
        )?;
        let saved = snapshot::decode_state(&body, limits)?;
        if saved.node != node || saved.path != path || saved.revision < revision {
            return Err(InboxError::Invalid(
                "received snapshot binding or revision mismatch".into(),
            ));
        }
        match std::panic::catch_unwind(|| (schema.validate)(&saved.state)) {
            Ok(result) => result.map_err(InboxError::Invalid)?,
            Err(payload) => {
                drop_catching(payload);
                return Err(InboxError::Panicked);
            }
        }
        owner.file.sync_all().map_err(storage)?;
        sync(dir)?;
        return Ok(revision);
    }
    if lock != marker(ticket).as_bytes() {
        return Err(InboxError::Invalid(
            "transfer ticket does not match destination".into(),
        ));
    }
    let staging = tempfile::tempdir_in(dir).map_err(storage)?;
    let staged = staging.path().join("inbox.state");
    create(&staged, &bytes)?;
    let revision = schema.migrate_existing(staging.path(), node, path, limits)?;
    let record = format!("{receipt} {revision}");
    if exists(&received)? {
        if bounded(&received, 160)? != record.as_bytes() {
            return Err(InboxError::Invalid("different pending transfer".into()));
        }
    } else {
        if exists(&main)? {
            return Err(InboxError::Invalid(
                "destination already contains a snapshot".into(),
            ));
        }
        create(&received, record.as_bytes())?;
    }
    if exists(&main)? {
        if bounded(&main, limits.max_snapshot_bytes)?
            != bounded(&staged, limits.max_snapshot_bytes)?
        {
            return Err(InboxError::Invalid(
                "pending transfer snapshot mismatch".into(),
            ));
        }
    } else {
        fs::rename(staged, &main).map_err(storage)?;
    }
    sync(dir)?;
    // Old executables recognize an empty lock as committed. Publish it last.
    owner.file.set_len(0).map_err(storage)?;
    owner.file.sync_all().map_err(storage)?;
    Ok(revision)
}
