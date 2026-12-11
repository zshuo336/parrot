// SPDX-License-Identifier: AGPL-3.0-only
//! Target observations, written before delivery, after admission and after drain.
use super::receipt_packing::{Format, Usage};
use super::{path_journal::PathScope, MirrorSessionId};
use crate::durable::{Wal, WalLimits, WalRecord};
use bytes::{BufMut, Bytes, BytesMut};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::{Arc, Mutex},
};
use uuid::Uuid;
mod archive;
pub use archive::{archive_drained, ArchiveReport};

const DIRECTORY: &str = "mirror-path-target-v1";
const KEY: &str = "parrot:mirror-path-target#v1";
const PATH: &str = "/mirror-path-target";
// Begin, admission, and either an individual or group drain.
const FACTS_PER_DELIVERY: usize = 3;
const FORMAT: Format = Format {
    key: KEY,
    path: PATH,
};

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Identity {
    pub group: Uuid,
    pub scope: PathScope,
}

pub(crate) fn encode(stream: &super::path_journal::PathStream, payload: &Bytes) -> Bytes {
    // The ordinary shadow deadline remains the first four bytes.
    let prefix = stream.scope.source_prefix.as_bytes();
    let mut bytes = BytesMut::with_capacity(payload.len() + 42 + prefix.len());
    bytes.extend_from_slice(&payload[..4]);
    bytes.extend_from_slice(stream.id.as_bytes());
    bytes.extend_from_slice(&stream.scope.session.incarnation);
    bytes.put_u64_le(stream.scope.session.sequence);
    bytes.put_u16_le(prefix.len() as u16);
    bytes.extend_from_slice(prefix);
    bytes.extend_from_slice(&payload[4..]);
    bytes.freeze()
}

pub(crate) fn decode(source: &str, shadow: &str, payload: &Bytes) -> Option<(Identity, Bytes)> {
    let (header, rest) = payload.split_first_chunk::<42>()?;
    let size = usize::from(u16::from_le_bytes(header[40..42].try_into().ok()?));
    let prefix = std::str::from_utf8(rest.get(..size)?).ok()?;
    if !crate::mirror::canonical(prefix) || crate::mirror::remote_shadow(shadow).is_none() {
        return None;
    }
    let scope = PathScope {
        source: source.into(),
        shadow_path: shadow.into(),
        source_prefix: prefix.into(),
        session: MirrorSessionId {
            incarnation: header[16..32].try_into().ok()?,
            sequence: u64::from_le_bytes(header[32..40].try_into().ok()?),
        },
    };
    scope.validate().ok()?;
    let group = Uuid::from_slice(&header[..16]).ok()?;
    Some((Identity { group, scope }, payload.slice(42 + size..)))
}

#[derive(Serialize, Deserialize)]
enum Change {
    Begin {
        key: String,
        digest: String,
        mailbox: Option<Uuid>,
    },
    Admit,
    Drain,
    LocalGroupDrained,
}
#[derive(Serialize, Deserialize, PartialEq, Eq)]
pub struct Delivery {
    pub type_key: String,
    pub payload_sha256: String,
    pub mailbox: Option<Uuid>,
    pub admitted: bool,
    pub drained: bool,
}
pub type Deliveries = BTreeMap<u64, Delivery>;
type Index = BTreeMap<(String, Uuid), (PathScope, Deliveries)>;
type Retired = BTreeMap<(String, Uuid), (PathScope, BTreeSet<u64>)>;

fn apply_live(
    index: &mut Index,
    retired: &Retired,
    id: Identity,
    cid: u64,
    change: Change,
) -> Result<(), String> {
    let key = (id.scope.source.clone(), id.group);
    if let Some((scope, ids)) = retired.get(&key) {
        if *scope != id.scope {
            return Err("conflicting archived path mirror scope".into());
        }
        if matches!(change, Change::LocalGroupDrained) {
            if !index.contains_key(&key) && cid == 0 && crate::mirror::canonical(&scope.shadow_path)
            {
                return Ok(());
            }
        } else if ids.contains(&cid) {
            return Err("path mirror delivery already drained".into());
        }
    }
    apply(index, id, cid, change)
}

fn apply(index: &mut Index, id: Identity, cid: u64, change: Change) -> Result<(), String> {
    use std::collections::btree_map::Entry;
    let group = match index.entry((id.scope.source.clone(), id.group)) {
        Entry::Vacant(slot) if matches!(change, Change::Begin { .. }) => {
            slot.insert((id.scope, Default::default()))
        }
        Entry::Occupied(slot) if slot.get().0 == id.scope => slot.into_mut(),
        _ => return Err("unknown or conflicting path mirror group".into()),
    };
    if matches!(change, Change::LocalGroupDrained) {
        if cid != 0
            || !crate::mirror::canonical(&group.0.shadow_path)
            || group.1.is_empty()
            || group.1.values().any(|row| !row.admitted)
        {
            return Err("incomplete local path target admissions".into());
        }
        for row in group.1.values_mut() {
            row.drained = true;
        }
        return Ok(());
    }
    match (group.1.entry(cid), change) {
        (
            Entry::Vacant(slot),
            Change::Begin {
                key,
                digest,
                mailbox,
            },
        ) => {
            slot.insert(Delivery {
                type_key: key,
                payload_sha256: digest,
                mailbox,
                admitted: false,
                drained: false,
            });
        }
        (Entry::Occupied(mut slot), Change::Admit) if !slot.get().admitted => {
            slot.get_mut().admitted = true
        }
        (Entry::Occupied(mut slot), Change::Drain)
            if slot.get().admitted && !slot.get().drained =>
        {
            slot.get_mut().drained = true
        }
        _ => return Err("invalid path mirror delivery transition".into()),
    }
    Ok(())
}

fn target_node(scope: &PathScope) -> &str {
    crate::mirror::remote_shadow(&scope.shadow_path).map_or(&scope.source, |(node, _)| node)
}

pub(crate) struct Journal {
    node: String,
    wal: Wal,
    admission_limits: WalLimits,
    retired: Retired,
    index: Mutex<Option<(Index, Usage)>>,
}
impl Journal {
    pub(crate) fn open(node: &str, directory: &Path, create: bool) -> Result<Self, String> {
        Self::load(
            node,
            directory,
            create,
            64 * 1024 * 1024,
            Default::default(),
            |_, _| Ok(()),
        )
    }
    fn load(
        node: &str,
        directory: &Path,
        create: bool,
        segment_max: u64,
        limits: crate::durable::WalLimits,
        visit: impl FnMut(&Identity, Deliveries) -> Result<(), String>,
    ) -> Result<Self, String> {
        let root = super::receipts::child_directory(directory, DIRECTORY, create)?;
        let wal = Wal::open_selected(
            &root,
            segment_max,
            limits.with_completion_capacity(FACTS_PER_DELIVERY),
            super::receipt_archive::active,
        )?;
        let (retired, minimum) = archive::history(&root, node, visit)?;
        let (index, usage) = Self::replay(node, &wal, &retired, limits)?;
        if usage.next_sequence() - 1 < minimum {
            return Err("incomplete active target mirror generation".into());
        }
        wal.sync()?;
        Ok(Self {
            node: node.into(),
            wal,
            admission_limits: limits,
            retired,
            index: Mutex::new(Some((index, usage))),
        })
    }
    fn replay(
        node: &str,
        wal: &Wal,
        retired: &Retired,
        limits: WalLimits,
    ) -> Result<(Index, Usage), String> {
        let mut index = Index::new();
        let usage = FORMAT.replay_frames(wal, node, |frame, payload, previous| {
            let (id, cid, change): (Identity, u64, Change) =
                serde_json::from_slice(payload).map_err(|e| e.to_string())?;
            id.scope.validate()?;
            if target_node(&id.scope) != node {
                return Err("invalid target path journal".into());
            }
            let needs_normal = match change {
                Change::Begin { .. } => true,
                Change::LocalGroupDrained => !index
                    .get(&(id.scope.source.clone(), id.group))
                    .is_some_and(|(_, rows)| rows.values().any(|r| !r.drained)),
                _ => false,
            };
            if needs_normal {
                previous.check(limits, frame, KEY, payload.len())?;
            }
            apply_live(&mut index, retired, id, cid, change)
        })?;
        Ok((index, usage))
    }
    async fn record(
        self: &Arc<Self>,
        id: &Identity,
        cid: u64,
        change: Change,
    ) -> Result<(), String> {
        if target_node(&id.scope) != self.node {
            return Err("wrong mirror path target".into());
        }
        let (log, id) = (self.clone(), id.clone());
        tokio::task::spawn_blocking(move || {
            let mut state = log.index.lock().unwrap();
            let bytes = serde_json::to_vec(&(&id, cid, &change)).map_err(|e| e.to_string())?;
            let (index, usage) = state
                .as_mut()
                .ok_or("target path journal requires recovery")?;
            if matches!(change, Change::LocalGroupDrained)
                && cid == 0
                && crate::mirror::canonical(&id.scope.shadow_path)
            {
                let key = (id.scope.source.clone(), id.group);
                let done = match index.get(&key) {
                    Some((scope, rows)) => {
                        scope == &id.scope && rows.values().all(|row| row.drained)
                    }
                    None => log
                        .retired
                        .get(&key)
                        .is_some_and(|(scope, _)| scope == &id.scope),
                };
                if done {
                    return Ok(());
                }
            }
            let record = WalRecord {
                endpoint: log.node.clone(),
                sender: log.node.clone(),
                path: PATH.into(),
                type_key: KEY.into(),
                seq: usage.next_sequence(),
                payload: bytes.into(),
            };
            if matches!(change, Change::Begin { .. }) {
                usage.check(log.admission_limits, &record, KEY, record.payload.len())?;
            }
            let next = usage.reserve(&log.wal, &record, KEY, record.payload.len())?;
            apply_live(index, &log.retired, id, cid, change)?;
            let result = log.wal.append(record).and_then(|_| log.wal.sync());
            // After an uncertain write, only disk replay may establish the next state.
            if result.is_err() {
                *state = None;
            } else {
                *usage = next;
            }
            result
        })
        .await
        .map_err(|e| e.to_string())?
    }
    pub(crate) async fn begin(
        self: &Arc<Self>,
        id: &Identity,
        cid: u64,
        key: &str,
        data: &[u8],
        mailbox: Option<Uuid>,
    ) -> Result<(), String> {
        self.record(
            id,
            cid,
            Change::Begin {
                key: key.into(),
                digest: hex::encode(Sha256::digest(data)),
                mailbox,
            },
        )
        .await
    }
    pub(crate) async fn admit(self: &Arc<Self>, id: &Identity, cid: u64) -> Result<(), String> {
        self.record(id, cid, Change::Admit).await
    }
    pub(crate) async fn drain(self: &Arc<Self>, id: &Identity, cid: u64) -> Result<(), String> {
        self.record(id, cid, Change::Drain).await
    }
    pub(crate) async fn local_group_drained(self: &Arc<Self>, id: &Identity) -> Result<(), String> {
        self.record(id, 0, Change::LocalGroupDrained).await
    }
}

pub fn compact(directory: &Path, node: &str) -> Result<super::path_journal::Compaction, String> {
    parrot_config::endpoint::validate_node_id(node).map_err(|e| e.to_string())?;
    let journal = Journal::open(node, directory, false)?;
    FORMAT.compact(journal.wal)
}

pub fn inspect(directory: &Path, scope: &PathScope) -> Result<BTreeMap<Uuid, Deliveries>, String> {
    scope.validate()?;
    let mut result = BTreeMap::<Uuid, Deliveries>::new();
    let log = Journal::load(
        target_node(scope),
        directory,
        false,
        64 * 1024 * 1024,
        Default::default(),
        |id, rows| {
            if &id.scope == scope {
                result.entry(id.group).or_default().extend(rows);
            }
            Ok(())
        },
    )?;
    let (index, _) = log
        .index
        .into_inner()
        .unwrap()
        .ok_or("target path journal requires recovery")?;
    for ((_, group), (s, rows)) in index {
        if &s == scope {
            result.entry(group).or_default().extend(rows);
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn duplicate_identity_and_invalid_order_do_not_poison_replay() {
        let dir = tempfile::tempdir().unwrap();
        let log = Arc::new(Journal::open("target", dir.path(), true).unwrap());
        let group = Uuid::new_v4();
        let mut id = Identity {
            group,
            scope: PathScope {
                source: "source".into(),
                session: MirrorSessionId {
                    incarnation: [2; 16],
                    sequence: 1,
                },
                source_prefix: "/user/src".into(),
                shadow_path: "parrot://target/user/ledger".into(),
            },
        };
        let original = id.scope.clone();
        log.begin(&id, 17, "msg", b"a", None).await.unwrap();
        assert!(log.begin(&id, 17, "msg", b"b", None).await.is_err());
        assert!(log.drain(&id, 17).await.is_err());
        assert!(log.local_group_drained(&id).await.is_err());
        id.scope.session.sequence += 1;
        assert!(log.begin(&id, 18, "msg", b"b", None).await.is_err());
        id.scope = original.clone();
        log.admit(&id, 17).await.unwrap();
        log.drain(&id, 17).await.unwrap();
        // Group UUID and cid can independently recur on another source.
        id.scope.source = "source-b".into();
        log.begin(&id, 17, "msg", b"b", None).await.unwrap();
        drop(log);
        let first = inspect(dir.path(), &original).unwrap();
        assert!(first[&group][&17].drained);
        let second = inspect(dir.path(), &id.scope).unwrap();
        assert!(!second[&group][&17].admitted);
        assert_ne!(
            first[&group][&17].payload_sha256,
            second[&group][&17].payload_sha256
        );
    }
}
