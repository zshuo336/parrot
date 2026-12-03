// SPDX-License-Identifier: AGPL-3.0-only
//! Source observations for managed mirrors addressed by path.
use super::MirrorSessionId;
use crate::durable::{Wal, WalRecord};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, path::Path, sync::Arc};
use uuid::Uuid;

const KEY: &str = "parrot:mirror-path-observation#v1";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PathScope {
    pub source: String,
    pub session: MirrorSessionId,
    pub source_prefix: String,
    pub shadow_path: String,
}
impl PathScope {
    pub(super) fn validate(&self) -> Result<(), String> {
        parrot_config::endpoint::validate_node_id(&self.source).map_err(|e| e.to_string())?;
        if self.session.sequence == 0
            || !crate::mirror::canonical(&self.source_prefix)
            || !(crate::mirror::canonical(&self.shadow_path)
                || crate::mirror::remote_shadow(&self.shadow_path).is_some())
        {
            return Err("invalid mirror path scope".into());
        }
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
enum Fact {
    Dispatch {
        cid: u64,
        key: String,
        digest: String,
    },
    Resolved {
        cid: u64,
        mailbox: Uuid,
    },
    Admission {
        cid: u64,
        drained: bool,
        #[serde(default)]
        mailbox: Option<Uuid>,
    },
    Drained,
}

#[derive(Serialize)]
pub struct PathDelivery {
    pub type_key: String,
    pub payload_sha256: String,
    pub mailbox: Option<Uuid>,
    pub admitted: bool,
    pub drained: bool,
}

#[derive(Serialize, Default)]
pub struct PathHistory {
    pub group_drained: bool,
    pub deliveries: BTreeMap<u64, PathDelivery>,
}
impl PathHistory {
    fn apply(&mut self, fact: Fact) -> Result<(), String> {
        if self.group_drained && !matches!(fact, Fact::Drained) {
            return Err("mirror path record after drain".into());
        }
        match fact {
            Fact::Dispatch { cid, key, digest } => {
                if self.deliveries.contains_key(&cid) {
                    return Err("duplicate mirror path dispatch".into());
                }
                self.deliveries.insert(
                    cid,
                    PathDelivery {
                        type_key: key,
                        payload_sha256: digest,
                        mailbox: None,
                        admitted: false,
                        drained: false,
                    },
                );
            }
            Fact::Resolved { cid, mailbox } => {
                let d = self
                    .deliveries
                    .get_mut(&cid)
                    .ok_or("unknown mirror path dispatch")?;
                if d.admitted || d.mailbox.is_some() {
                    return Err("duplicate mailbox resolution".into());
                }
                d.mailbox = Some(mailbox);
            }
            Fact::Admission {
                cid,
                drained,
                mailbox,
            } => {
                let d = self
                    .deliveries
                    .get_mut(&cid)
                    .ok_or("unknown mirror path dispatch")?;
                if d.admitted || (mailbox.is_some() && (d.mailbox.is_some() || !drained)) {
                    return Err("duplicate mirror path admission".into());
                }
                d.admitted = true;
                d.drained = drained;
                if mailbox.is_some() {
                    d.mailbox = mailbox;
                }
            }
            Fact::Drained => {
                if self.deliveries.is_empty() || self.deliveries.values().any(|d| !d.admitted) {
                    return Err("incomplete mirror path admissions".into());
                }
                self.group_drained = true;
                for d in self.deliveries.values_mut() {
                    d.drained = true;
                }
            }
        }
        Ok(())
    }
}

pub(crate) struct PathJournal {
    node: String,
    target: Arc<super::path_target::Journal>,
    wal: Wal,
    writer: Arc<tokio::sync::Mutex<()>>,
}
type Histories = BTreeMap<Uuid, (PathScope, PathHistory)>;
impl PathJournal {
    fn open_wal(parent: &Path, create: bool) -> Result<Wal, String> {
        super::receipts::open_child(parent, "mirror-path-v1", create)
    }
    fn replay(node: &str, wal: &Wal) -> Result<Histories, String> {
        let mut histories = Histories::new();
        for (seq, record) in (1u64..).zip(wal.records_in_append_order()?) {
            if record.seq != seq
                || record.endpoint != node
                || record.sender != node
                || record.type_key != KEY
                || record.path != "/mirror-path"
            {
                return Err("invalid mirror path journal record".into());
            }
            let (id, scope, fact): (Uuid, PathScope, Fact) =
                serde_json::from_slice(&record.payload).map_err(|e| e.to_string())?;
            scope.validate()?;
            if scope.source != node {
                return Err("foreign mirror path scope".into());
            }
            let entry = match histories.entry(id) {
                std::collections::btree_map::Entry::Vacant(entry) => {
                    entry.insert((scope, PathHistory::default()))
                }
                std::collections::btree_map::Entry::Occupied(entry) if entry.get().0 == scope => {
                    entry.into_mut()
                }
                _ => return Err("mirror path group identity changed".into()),
            };
            entry.1.apply(fact)?;
        }
        Ok(histories)
    }
    pub(crate) fn open(
        node: &str,
        parent: &Path,
        target: Arc<super::path_target::Journal>,
    ) -> Result<Self, String> {
        let wal = Self::open_wal(parent, true)?;
        Self::replay(node, &wal)?;
        wal.sync()?;
        Ok(Self {
            node: node.into(),
            target,
            wal,
            writer: Default::default(),
        })
    }
}

/// One installation of a managed path policy, including repeated revisions
/// that use the same source prefix and shadow path.
#[derive(Clone)]
pub(crate) struct PathStream {
    journal: Arc<PathJournal>,
    pub(crate) scope: Arc<PathScope>,
    pub(crate) id: Uuid,
    closed: Arc<std::sync::atomic::AtomicBool>,
}
impl PathStream {
    pub(crate) fn new(
        journal: Arc<PathJournal>,
        session: MirrorSessionId,
        source_prefix: &str,
        shadow_path: &str,
    ) -> Self {
        let scope = Arc::new(PathScope {
            source: journal.node.clone(),
            session,
            source_prefix: source_prefix.into(),
            shadow_path: shadow_path.into(),
        });
        Self {
            journal,
            scope,
            id: Uuid::new_v4(),
            closed: Default::default(),
        }
    }
    async fn record(&self, fact: Fact) -> Result<(), String> {
        let guard = self.journal.writer.clone().lock_owned().await;
        let stream = self.clone();
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            let log = &stream.journal;
            use std::sync::atomic::Ordering;
            let closing = matches!(fact, Fact::Drained);
            if stream.closed.load(Ordering::Relaxed) {
                return if closing {
                    Ok(())
                } else {
                    Err("mirror path group already drained".into())
                };
            }
            let payload = serde_json::to_vec(&(stream.id, stream.scope.as_ref(), fact))
                .map_err(|e| e.to_string())?;
            let seq = u64::try_from(log.wal.pending_len()?)
                .ok()
                .and_then(|n| n.checked_add(1))
                .ok_or("mirror path journal exhausted")?;
            log.wal.append(WalRecord {
                endpoint: log.node.clone(),
                sender: log.node.clone(),
                path: "/mirror-path".into(),
                type_key: KEY.into(),
                seq,
                payload: payload.into(),
            })?;
            log.wal.sync()?;
            if closing {
                stream.closed.store(true, Ordering::Relaxed);
            }
            Ok(())
        })
        .await
        .map_err(|e| e.to_string())?
    }
    pub(crate) async fn dispatch(&self, cid: u64, key: &str, data: &[u8]) -> Result<(), String> {
        self.record(Fact::Dispatch {
            cid,
            key: key.into(),
            digest: hex::encode(Sha256::digest(data)),
        })
        .await
    }
    pub(crate) async fn resolved(&self, cid: u64, mailbox: Uuid) -> Result<(), String> {
        self.record(Fact::Resolved { cid, mailbox }).await
    }
    pub(crate) async fn admission(
        &self,
        cid: u64,
        drained: bool,
        mailbox: Option<Uuid>,
    ) -> Result<(), String> {
        self.record(Fact::Admission {
            cid,
            drained,
            mailbox,
        })
        .await
    }
    pub(crate) async fn drained(&self) -> Result<(), String> {
        if crate::mirror::canonical(&self.scope.shadow_path)
            && !self.closed.load(std::sync::atomic::Ordering::Relaxed)
        {
            self.journal
                .target
                .local_group_drained(&self.identity())
                .await?;
        }
        self.record(Fact::Drained).await
    }
    fn identity(&self) -> super::path_target::Identity {
        super::path_target::Identity {
            group: self.id,
            scope: (*self.scope).clone(),
        }
    }
    pub(crate) async fn local_begin(
        &self,
        cid: u64,
        key: &str,
        data: &[u8],
        mailbox: Option<Uuid>,
    ) -> Result<(), String> {
        self.journal
            .target
            .begin(&self.identity(), cid, key, data, mailbox)
            .await
    }
    pub(crate) async fn local_admit(&self, cid: u64) -> Result<(), String> {
        self.journal.target.admit(&self.identity(), cid).await
    }
}

pub fn inspect_path(
    parent: &Path,
    scope: &PathScope,
) -> Result<BTreeMap<Uuid, PathHistory>, String> {
    scope.validate()?;
    let wal = PathJournal::open_wal(parent, false)?;
    let histories = PathJournal::replay(&scope.source, &wal)?;
    Ok(histories
        .into_iter()
        .filter(|(_, (key, _))| key == scope)
        .map(|(id, (_, history))| (id, history))
        .collect())
}
