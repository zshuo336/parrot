// SPDX-License-Identifier: AGPL-3.0-only
use super::{MirrorControl, MirrorControlReply, MirrorSessionId};
use crate::durable::{Wal, WalRecord};
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    path::Path,
    sync::{Arc, Mutex},
};

const RECORD: &str = "parrot:mirror-source-receipt#v1";

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Seek, SeekFrom, Write};

    #[tokio::test]
    async fn source_receipts_require_exclusive_intact_storage_and_original_node() {
        let dir = tempfile::tempdir().unwrap();
        let session = MirrorSessionId {
            incarnation: [3; 16],
            sequence: 1,
        };
        let key = Key::for_command(&MirrorControl::Close { session })
            .unwrap()
            .unwrap();
        let log = Arc::new(ReceiptLog::open("source", dir.path()).unwrap());
        assert!(ReceiptLog::open("source", dir.path()).is_err());
        log.record(key, &MirrorControlReply::Retired { session })
            .await
            .unwrap();
        drop(log);
        assert!(ReceiptLog::open("other", dir.path()).is_err());
        let log = ReceiptLog::open("source", dir.path()).unwrap();
        assert_eq!(
            log.lookup(&key),
            Some(MirrorControlReply::Retired { session })
        );
        drop(log);
        let segment = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|f| f.path())
            .find(|p| p.extension().is_some_and(|e| e == "log"))
            .unwrap();
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(segment)
            .unwrap();
        file.seek(SeekFrom::End(-1)).unwrap();
        let mut byte = [0];
        file.read_exact(&mut byte).unwrap();
        file.seek(SeekFrom::End(-1)).unwrap();
        file.write_all(&[byte[0] ^ 1]).unwrap();
        file.sync_all().unwrap();
        assert!(ReceiptLog::open("source", dir.path()).is_err());
    }
}

#[derive(Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
pub(super) struct Key {
    incarnation: [u8; 16],
    sequence: u64,
    // No digest denotes source retirement. Admission proofs also bind the
    // original owner and the ordered contents of the installed policies.
    admissions: Option<[u8; 32]>,
}

impl Key {
    pub(super) fn for_command(command: &MirrorControl) -> Result<Option<Self>, String> {
        let (session, admissions) = match command {
            MirrorControl::ConfirmLegacyAdmissions {
                session,
                owner,
                policies,
            } => {
                let bytes = serde_json::to_vec(&(owner, policies)).map_err(|e| e.to_string())?;
                (session, Some(Sha256::digest(bytes).into()))
            }
            MirrorControl::Close { session } | MirrorControl::Status { session } => (session, None),
            _ => return Ok(None),
        };
        Ok(Some(Self {
            incarnation: session.incarnation,
            sequence: session.sequence,
            admissions,
        }))
    }

    fn reply(&self, applied: bool) -> MirrorControlReply {
        let session = MirrorSessionId {
            incarnation: self.incarnation,
            sequence: self.sequence,
        };
        if self.admissions.is_some() {
            MirrorControlReply::LegacyAdmissions { session, applied }
        } else {
            MirrorControlReply::Retired { session }
        }
    }
}

pub(super) struct ReceiptLog {
    node: String,
    wal: Wal,
    saved: Mutex<BTreeMap<Key, bool>>,
    writer: Arc<tokio::sync::Mutex<()>>,
}

impl ReceiptLog {
    pub(super) fn open(node: &str, directory: &Path) -> Result<Self, String> {
        if !std::fs::symlink_metadata(directory).is_ok_and(|m| m.is_dir()) {
            return Err("mirror receipts require an existing dedicated directory".into());
        }
        let wal = Wal::open(directory)?;
        let records = wal.replay(node)?;
        if records.len() != wal.pending_len()? {
            return Err("mirror receipt directory belongs to a different node".into());
        }
        let mut saved = BTreeMap::new();
        for record in records {
            let (key, applied): (Key, bool) =
                serde_json::from_slice(&record.payload).map_err(|e| e.to_string())?;
            if record.type_key != RECORD
                || record.sender != node
                || record.seq != key.sequence
                || record.path != "/mirror"
                || (key.admissions.is_none() && applied)
                || saved.insert(key, applied).is_some_and(|old| old != applied)
            {
                return Err("invalid durable source mirror receipt".into());
            }
            // Every recovered confirmation was synced after joining the
            // original source groups. The live slot died with its owner.
            saved.insert(
                Key {
                    incarnation: key.incarnation,
                    sequence: key.sequence,
                    admissions: None,
                },
                false,
            );
        }
        wal.sync()?;
        Ok(Self {
            node: node.into(),
            wal,
            saved: Mutex::new(saved),
            writer: Default::default(),
        })
    }

    pub(super) fn lookup(&self, key: &Key) -> Option<MirrorControlReply> {
        self.saved
            .lock()
            .unwrap()
            .get(key)
            .map(|&applied| key.reply(applied))
    }

    pub(super) async fn record(
        self: &Arc<Self>,
        key: Key,
        reply: &MirrorControlReply,
    ) -> Result<(), String> {
        let applied = match reply {
            MirrorControlReply::Retired { .. } => false,
            MirrorControlReply::LegacyAdmissions { applied, .. } => *applied,
            _ => return Err("unexpected source mirror receipt".into()),
        };
        // At most one disk operation per node, including after cancellation.
        let writer = self.writer.clone().lock_owned().await;
        let log = self.clone();
        tokio::task::spawn_blocking(move || {
            let _writer = writer;
            if let Some(&old) = log.saved.lock().unwrap().get(&key) {
                return if old == applied {
                    Ok(())
                } else {
                    Err("conflicting source mirror receipt".into())
                };
            }
            let payload = serde_json::to_vec(&(&key, applied)).map_err(|e| e.to_string())?;
            log.wal.append(WalRecord {
                endpoint: log.node.clone(),
                sender: log.node.clone(),
                seq: key.sequence,
                path: "/mirror".into(),
                type_key: RECORD.into(),
                payload: Bytes::from(payload),
            })?;
            log.wal.sync()?;
            log.saved.lock().unwrap().insert(key, applied);
            Ok(())
        })
        .await
        .map_err(|e| e.to_string())?
    }
}
#[cfg(test)]
pub(super) fn open_child(
    parent: &std::path::Path,
    directory: &str,
    create: bool,
) -> Result<crate::durable::Wal, String> {
    crate::durable::Wal::open(child_directory(parent, directory, create)?)
}
pub(super) fn child_directory(
    parent: &std::path::Path,
    directory: &str,
    create: bool,
) -> Result<std::path::PathBuf, String> {
    let dir = parent.join(directory);
    if create {
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        match builder.create(&dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.to_string()),
        }
        std::fs::File::open(parent)
            .and_then(|f| f.sync_all())
            .map_err(|e| e.to_string())?;
    }
    if !std::fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir())
        || (!create && !dir.join(".parrot-wal.lock").is_file())
    {
        return Err(format!("expected an existing {directory} journal"));
    }
    Ok(dir)
}
