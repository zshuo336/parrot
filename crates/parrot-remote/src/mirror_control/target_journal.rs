// SPDX-License-Identifier: AGPL-3.0-only
//! Receipts for generation-bound mirror copies on the target node.
use super::receipt_packing::{Format, Usage};
use super::{MirrorSessionId, MirrorTarget};
use crate::durable::{Wal, WalLimits, WalRecord};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::{Arc, Mutex},
};
mod archive;
pub use archive::{archive_dispatch, archive_target, ArchiveReport};

const DIRECTORY: &str = "mirror-target-v1";
const RECORD: &str = "parrot:mirror-target-receipt#v1";
const PATH: &str = "/mirror-target";

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum Side {
    Target,
    Source,
}

impl Side {
    fn wal_limits(self, normal: WalLimits) -> WalLimits {
        if self == Side::Source {
            return normal;
        }
        // Each admitted Begin can still need one Admit and one slot Retire.
        // Their envelopes are smaller than Begin. Disk and segment limits stay fixed.
        let completion_capacity =
            |limit: usize| limit.saturating_mul(3).min(isize::MAX as usize - 1);
        WalLimits {
            max_pending_records: completion_capacity(normal.max_pending_records),
            max_pending_bytes: completion_capacity(normal.max_pending_bytes),
            ..normal
        }
    }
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
impl Change {
    fn completes_existing(&self, existing: Option<&TargetInspection>) -> bool {
        !matches!(self, Self::Begin { .. }) && existing.is_some_and(|s| !s.deliveries.is_empty())
    }
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq)]
pub struct TargetDelivery {
    pub correlation: u64,
    pub type_key: String,
    pub payload_sha256: String,
    pub admitted: bool,
}

#[derive(Default, Serialize, Deserialize, Clone, PartialEq, Eq)]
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
    archived: BTreeSet<Scope>,
    admission_limits: WalLimits,
    index: Mutex<BTreeMap<Scope, TargetInspection>>,
    writer: Arc<tokio::sync::Mutex<Usage>>,
}

impl TargetJournal {
    pub(crate) fn open(node: &str, parent: &Path, create: bool) -> Result<Self, String> {
        Self::open_for(node, parent, create, Side::Target)
    }
    pub(crate) fn open_dispatch(node: &str, parent: &Path, create: bool) -> Result<Self, String> {
        Self::open_for(node, parent, create, Side::Source)
    }
    fn open_for(node: &str, parent: &Path, create: bool, side: Side) -> Result<Self, String> {
        Self::load(node, parent, create, side, Default::default(), |_, _| {})
    }
    fn load(
        node: &str,
        parent: &Path,
        create: bool,
        side: Side,
        limits: crate::durable::WalLimits,
        visit: impl FnMut(&Scope, TargetInspection),
    ) -> Result<Self, String> {
        let root = super::receipts::child_directory(parent, side.format().0, create)?;
        let wal = Wal::open_selected(
            &root,
            64 * 1024 * 1024,
            side.wal_limits(limits),
            super::receipt_archive::active,
        )?;
        let (archived, minimum) = archive::history(&root, node, side, visit)?;
        let (index, usage) = Self::replay(node, side, &wal, &archived, limits)?;
        if usage.next_sequence() - 1 < minimum {
            return Err("incomplete active slot generation".into());
        }
        wal.sync()?;
        Ok(Self {
            side,
            node: node.into(),
            wal,
            archived,
            admission_limits: limits,
            index: Mutex::new(index),
            writer: Arc::new(tokio::sync::Mutex::new(usage)),
        })
    }
    fn replay(
        node: &str,
        side: Side,
        wal: &Wal,
        archived: &BTreeSet<Scope>,
        limits: WalLimits,
    ) -> Result<(BTreeMap<Scope, TargetInspection>, Usage), String> {
        let (_, record_key, path) = side.format();
        let mut index = BTreeMap::<Scope, TargetInspection>::new();
        let usage = Format {
            key: record_key,
            path,
        }
        .replay_frames(wal, node, |frame, payload, previous| {
            let (scope, change): (Scope, Change) =
                serde_json::from_slice(payload).map_err(|e| e.to_string())?;
            if side.owner(&scope) != node
                || (side == Side::Source && !matches!(change, Change::Begin { .. }))
                || scope.slot.sequence == 0
                || archived.contains(&scope)
            {
                return Err("invalid target mirror record".into());
            }
            scope.target.validate()?;
            if !change.completes_existing(index.get(&scope)) {
                previous.check(limits, frame, record_key, payload.len())?;
            }
            let info = index.entry(scope).or_default();
            info.check(&change)?;
            info.apply(change);
            Ok(())
        })?;
        Ok((index, usage))
    }

    pub(crate) fn retired(&self, scope: &Scope) -> bool {
        self.archived.contains(scope)
            || self
                .index
                .lock()
                .unwrap()
                .get(scope)
                .is_some_and(|s| s.retired)
    }
    async fn record(self: &Arc<Self>, scope: Scope, change: Change) -> Result<(), String> {
        let guard = self.writer.clone().lock_owned().await;
        let journal = self.clone();
        tokio::task::spawn_blocking(move || {
            let mut usage = guard;
            if journal.side.owner(&scope) != journal.node
                || scope.slot.sequence == 0
                || (journal.side == Side::Source && !matches!(change, Change::Begin { .. }))
            {
                return Err("foreign target mirror scope".into());
            }
            scope.target.validate()?;
            if journal.archived.contains(&scope) {
                return if matches!(change, Change::Retire) {
                    Ok(())
                } else {
                    Err("archived mirror slot is retired".into())
                };
            }
            let completion = {
                let index = journal.index.lock().unwrap();
                let empty = TargetInspection::default();
                let info = index.get(&scope).unwrap_or(&empty);
                if matches!(change, Change::Retire) && info.retired {
                    return Ok(());
                }
                info.check(&change)?;
                change.completes_existing(index.get(&scope))
            };
            let bytes = serde_json::to_vec(&(&scope, &change)).map_err(|e| e.to_string())?;
            let (_, record_key, path) = journal.side.format();
            let record = WalRecord {
                endpoint: journal.node.clone(),
                sender: journal.node.clone(),
                path: path.into(),
                seq: usage.next_sequence(),
                type_key: record_key.into(),
                payload: bytes.into(),
            };
            if !completion {
                usage.check(
                    journal.admission_limits,
                    &record,
                    record_key,
                    record.payload.len(),
                )?;
            }
            let next = usage.reserve(&journal.wal, &record, record_key, record.payload.len())?;
            journal.wal.append(record)?;
            journal.wal.sync()?;
            *usage = next;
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

fn compact_for(
    parent: &Path,
    node: &str,
    side: Side,
) -> Result<super::path_journal::Compaction, String> {
    parrot_config::endpoint::validate_node_id(node).map_err(|e| e.to_string())?;
    let journal = TargetJournal::open_for(node, parent, false, side)?;
    let (_, key, path) = side.format();
    Format { key, path }.compact(journal.wal)
}
pub fn compact_target(
    parent: &Path,
    node: &str,
) -> Result<super::path_journal::Compaction, String> {
    compact_for(parent, node, Side::Target)
}
pub fn compact_dispatch(
    parent: &Path,
    node: &str,
) -> Result<super::path_journal::Compaction, String> {
    compact_for(parent, node, Side::Source)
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
    let info = inspect_scope(directory, Side::Source, Scope { slot, target })?;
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
    inspect_scope(directory, Side::Target, Scope { slot, target })
}
fn inspect_scope(directory: &Path, side: Side, scope: Scope) -> Result<TargetInspection, String> {
    let mut old = None;
    let journal = TargetJournal::load(
        side.owner(&scope),
        directory,
        false,
        side,
        Default::default(),
        |s, info| {
            if *s == scope {
                old = Some(info);
            }
        },
    )?;
    Ok(journal
        .index
        .into_inner()
        .unwrap()
        .remove(&scope)
        .or(old)
        .unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::component_instance::ComponentAddress;

    pub(super) fn scope() -> Scope {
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
