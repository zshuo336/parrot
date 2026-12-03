// SPDX-License-Identifier: AGPL-3.0-only
//! Receipts for generation-bound mirror copies on the target node.
use super::{MirrorSessionId, MirrorTarget};
use crate::durable::{Wal, WalRecord};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    path::Path,
    sync::{Arc, Mutex},
};

const DIRECTORY: &str = "mirror-target-v1";
const RECORD: &str = "parrot:mirror-target-receipt#v1";
const PATH: &str = "/mirror-target";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Side {
    Target,
    Source,
}

impl Side {
    fn format(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Self::Target => (DIRECTORY, RECORD, PATH),
            Self::Source => (
                "mirror-dispatch-v1",
                "parrot:mirror-dispatch#v1",
                "/mirror-dispatch",
            ),
        }
    }
    fn owner(self, scope: &Scope) -> &str {
        match self {
            Self::Target => &scope.target.address.node,
            Self::Source => &scope.target.source,
        }
    }
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) struct Scope {
    pub slot: MirrorSessionId,
    pub target: MirrorTarget,
}

#[derive(Serialize, Deserialize)]
enum Change {
    Begin {
        correlation: u64,
        type_key: String,
        payload_sha256: String,
    },
    Admit {
        correlation: u64,
    },
    Retire,
}

#[derive(Serialize, Clone)]
pub struct TargetDelivery {
    pub correlation: u64,
    pub type_key: String,
    pub payload_sha256: String,
    pub admitted: bool,
}

#[derive(Default, Serialize, Clone)]
pub struct TargetInspection {
    pub retired: bool,
    pub deliveries: BTreeMap<u64, TargetDelivery>,
}

impl TargetInspection {
    fn check(&self, change: &Change) -> Result<(), String> {
        match change {
            Change::Begin { correlation, .. }
                if self.retired || self.deliveries.contains_key(correlation) =>
            {
                Err("target mirror delivery is retired or already recorded".into())
            }
            Change::Admit { correlation }
                if self.retired || self.deliveries.get(correlation).is_none_or(|d| d.admitted) =>
            {
                Err("target mirror delivery has no open intent".into())
            }
            Change::Retire if self.retired => Err("duplicate target retirement".into()),
            _ => Ok(()),
        }
    }
    fn apply(&mut self, change: Change) {
        match change {
            Change::Begin {
                correlation,
                type_key,
                payload_sha256,
            } => {
                self.deliveries.insert(
                    correlation,
                    TargetDelivery {
                        correlation,
                        type_key,
                        payload_sha256,
                        admitted: false,
                    },
                );
            }
            Change::Admit { correlation } => {
                self.deliveries
                    .get_mut(&correlation)
                    .expect("validated intent")
                    .admitted = true
            }
            Change::Retire => self.retired = true,
        }
    }
}

pub(crate) struct TargetJournal {
    side: Side,
    node: String,
    wal: Wal,
    index: Mutex<BTreeMap<Scope, TargetInspection>>,
    writer: Arc<tokio::sync::Mutex<()>>,
}

impl TargetJournal {
    pub(crate) fn open(node: &str, parent: &Path, create: bool) -> Result<Self, String> {
        Self::open_for(node, parent, create, Side::Target)
    }
    pub(crate) fn open_dispatch(node: &str, parent: &Path, create: bool) -> Result<Self, String> {
        Self::open_for(node, parent, create, Side::Source)
    }
    fn open_for(node: &str, parent: &Path, create: bool, side: Side) -> Result<Self, String> {
        let (directory, record_key, path) = side.format();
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
        let wal = Wal::open(&dir)?;
        let mut index = BTreeMap::<Scope, TargetInspection>::new();
        for (seq, r) in (1u64..).zip(wal.records_in_append_order()?) {
            let (scope, change): (Scope, Change) =
                serde_json::from_slice(&r.payload).map_err(|e| e.to_string())?;
            if r.type_key != record_key
                || r.path != path
                || r.endpoint != node
                || r.sender != node
                || r.seq != seq
                || side.owner(&scope) != node
                || (side == Side::Source && !matches!(change, Change::Begin { .. }))
                || scope.slot.sequence == 0
            {
                return Err("invalid target mirror record".into());
            }
            scope.target.validate()?;
            let info = index.entry(scope).or_default();
            info.check(&change)?;
            info.apply(change);
        }
        wal.sync()?;
        Ok(Self {
            side,
            node: node.into(),
            wal,
            index: Mutex::new(index),
            writer: Default::default(),
        })
    }

    pub(crate) fn retired(&self, scope: &Scope) -> bool {
        self.index
            .lock()
            .unwrap()
            .get(scope)
            .is_some_and(|s| s.retired)
    }
    async fn record(self: &Arc<Self>, scope: Scope, change: Change) -> Result<(), String> {
        let guard = self.writer.clone().lock_owned().await;
        let journal = self.clone();
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            if journal.side.owner(&scope) != journal.node
                || (journal.side == Side::Source && !matches!(change, Change::Begin { .. }))
            {
                return Err("foreign target mirror scope".into());
            }
            {
                let index = journal.index.lock().unwrap();
                let empty = TargetInspection::default();
                let info = index.get(&scope).unwrap_or(&empty);
                if matches!(change, Change::Retire) && info.retired {
                    return Ok(());
                }
                info.check(&change)?;
            }
            let bytes = serde_json::to_vec(&(&scope, &change)).map_err(|e| e.to_string())?;
            let (_, record_key, path) = journal.side.format();
            journal.wal.append(WalRecord {
                endpoint: journal.node.clone(),
                sender: journal.node.clone(),
                path: path.into(),
                // No records are ACKed in this dedicated WAL. The writer guard
                // serializes the length read with append and sync.
                seq: u64::try_from(journal.wal.pending_len()?)
                    .ok()
                    .and_then(|n| n.checked_add(1))
                    .ok_or("target journal sequence exhausted")?,
                type_key: record_key.into(),
                payload: bytes.into(),
            })?;
            journal.wal.sync()?;
            journal
                .index
                .lock()
                .unwrap()
                .entry(scope)
                .or_default()
                .apply(change);
            Ok(())
        })
        .await
        .map_err(|e| e.to_string())?
    }
    pub(crate) async fn begin(
        self: &Arc<Self>,
        scope: &Scope,
        correlation: u64,
        key: &str,
        data: &[u8],
    ) -> Result<(), String> {
        use sha2::{Digest, Sha256};
        self.record(
            scope.clone(),
            Change::Begin {
                correlation,
                type_key: key.into(),
                payload_sha256: hex::encode(Sha256::digest(data)),
            },
        )
        .await
    }
    pub(crate) async fn admit(
        self: &Arc<Self>,
        scope: &Scope,
        correlation: u64,
    ) -> Result<(), String> {
        self.record(scope.clone(), Change::Admit { correlation })
            .await
    }
    pub(crate) async fn retire(self: &Arc<Self>, scope: Scope) -> Result<(), String> {
        self.record(scope, Change::Retire).await
    }
}

#[derive(Serialize)]
pub struct DispatchIntent {
    pub correlation: u64,
    pub type_key: String,
    pub payload_sha256: String,
}

/// Original source records are intentions persisted before submitting the frame.
pub fn inspect_dispatch(
    directory: &Path,
    slot: MirrorSessionId,
    target: MirrorTarget,
) -> Result<BTreeMap<u64, DispatchIntent>, String> {
    target.validate()?;
    if slot.sequence == 0 {
        return Err("invalid source mirror scope".into());
    }
    let journal = TargetJournal::open_dispatch(&target.source, directory, false)?;
    let info = journal
        .index
        .lock()
        .unwrap()
        .remove(&Scope { slot, target })
        .unwrap_or_default();
    Ok(info
        .deliveries
        .into_iter()
        .map(|(cid, delivery)| {
            (
                cid,
                DispatchIntent {
                    correlation: cid,
                    type_key: delivery.type_key,
                    payload_sha256: delivery.payload_sha256,
                },
            )
        })
        .collect())
}

/// Inspect all matching copies after the target node has released its WAL.
/// A recorded admission is an engine receipt. Business commits require their
/// own transactional evidence, including when the original mailbox drained.
pub fn inspect_target(
    directory: &Path,
    node: &str,
    slot: MirrorSessionId,
    target: MirrorTarget,
) -> Result<TargetInspection, String> {
    target.validate()?;
    if node != target.address.node || slot.sequence == 0 {
        return Err("invalid target mirror scope".into());
    }
    let journal = TargetJournal::open(node, directory, false)?;
    let result = journal
        .index
        .lock()
        .unwrap()
        .remove(&Scope { slot, target })
        .unwrap_or_default();
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::component_instance::ComponentAddress;

    fn scope() -> Scope {
        Scope {
            slot: MirrorSessionId {
                incarnation: [1; 16],
                sequence: 1,
            },
            target: MirrorTarget {
                source: "source".into(),
                source_session: MirrorSessionId {
                    incarnation: [2; 16],
                    sequence: 1,
                },
                address: ComponentAddress {
                    node: "target".into(),
                    component: "worker".into(),
                    generation: [3; 16],
                    path: "/user/worker".into(),
                },
            },
        }
    }

    #[tokio::test]
    async fn incomplete_intent_requires_its_own_unique_admission() {
        let temp = tempfile::tempdir().unwrap();
        let s = scope();
        let inspect = || inspect_target(temp.path(), "target", s.slot, s.target.clone());
        assert!(inspect().is_err());
        let journal = Arc::new(TargetJournal::open("target", temp.path(), true).unwrap());
        journal.begin(&s, 42, "work", b"1").await.unwrap();
        assert!(inspect().is_err());
        drop(journal);
        let pending = inspect().unwrap();
        assert!(!pending.retired && !pending.deliveries[&42].admitted);
        assert!(TargetJournal::open("other", temp.path(), false).is_err());
        let journal = Arc::new(TargetJournal::open("target", temp.path(), false).unwrap());
        assert!(journal.begin(&s, 42, "work", b"2").await.is_err());
        assert!(journal.admit(&s, 43).await.is_err());
        journal.admit(&s, 42).await.unwrap();
        assert!(journal.admit(&s, 42).await.is_err());
        journal.retire(s.clone()).await.unwrap();
        journal.retire(s.clone()).await.unwrap();
        assert!(journal.begin(&s, 43, "work", b"3").await.is_err());
        drop(journal);
        let completed = inspect().unwrap();
        assert!(completed.retired && completed.deliveries[&42].admitted);
        let mut other = s.target.clone();
        other.address.generation[0] ^= 1;
        let unrelated = inspect_target(temp.path(), "target", s.slot, other).unwrap();
        assert!(!unrelated.retired && unrelated.deliveries.is_empty());
    }

    #[test]
    fn recovery_rejects_missing_duplicate_and_reordered_sequences() {
        for sequences in [[1, 3], [1, 1], [2, 1]] {
            let temp = tempfile::tempdir().unwrap();
            let journal = TargetJournal::open("target", temp.path(), true).unwrap();
            for (i, seq) in sequences.into_iter().enumerate() {
                let mut s = scope();
                s.slot.sequence += i as u64;
                journal
                    .wal
                    .append(WalRecord {
                        endpoint: "target".into(),
                        sender: "target".into(),
                        path: PATH.into(),
                        seq,
                        type_key: RECORD.into(),
                        payload: serde_json::to_vec(&(s, Change::Retire)).unwrap().into(),
                    })
                    .unwrap();
            }
            journal.wal.sync().unwrap();
            drop(journal);
            assert!(TargetJournal::open("target", temp.path(), false).is_err());
        }
    }
}
