// SPDX-License-Identifier: AGPL-3.0-only
//! Source observations for managed mirrors addressed by path.
use super::MirrorSessionId;
use crate::durable::{Wal, WalLimits, WalRecord};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, path::Path, sync::Arc};
use uuid::Uuid;

const KEY: &str = "parrot:mirror-path-observation#v1";
const PAGE: &str = "parrot:mirror-path-history#v1";
const PAGE_FACTS: usize = 256;
const PAGE_BYTES: usize = 512 * 1024;
// Dispatch, optional mailbox resolution, admission, and at most one group drain.
const FACTS_PER_DELIVERY: usize = 4;
mod archive;
pub use archive::{archive_settled, ArchiveReport};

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
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mailbox: Option<Uuid>,
    },
    Drained,
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
pub struct PathDelivery {
    pub type_key: String,
    pub payload_sha256: String,
    pub mailbox: Option<Uuid>,
    pub admitted: bool,
    pub drained: bool,
}

#[derive(Deserialize, Serialize, Default, PartialEq, Eq)]
pub struct PathHistory {
    pub group_drained: bool,
    pub deliveries: BTreeMap<u64, PathDelivery>,
}
impl PathHistory {
    fn apply(
        &mut self,
        fact: Fact,
        persist: impl FnOnce() -> Result<(), String>,
    ) -> Result<(), String> {
        if self.group_drained && !matches!(fact, Fact::Drained) {
            return Err("mirror path record after drain".into());
        }
        match fact {
            Fact::Dispatch { cid, key, digest } => {
                if self.deliveries.contains_key(&cid) {
                    return Err("duplicate mirror path dispatch".into());
                }
                persist()?;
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
                persist()?;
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
                persist()?;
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
                persist()?;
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
    admission_limits: WalLimits,
    writer: Arc<tokio::sync::Mutex<Usage>>,
}
#[derive(Default, Clone, Copy)]
struct Usage {
    facts: usize,
    bytes: usize,
}
impl Usage {
    fn charge(&mut self, wal: &Wal, record: &WalRecord, payload_len: usize) -> Result<(), String> {
        self.bytes = wal.reserve_receipt_fact(self.facts, self.bytes, record, KEY, payload_len)?;
        self.facts += 1;
        Ok(())
    }
}
type Histories = BTreeMap<Uuid, (PathScope, PathHistory)>;
impl PathJournal {
    fn open_wal(parent: &Path, create: bool) -> Result<Wal, String> {
        let root = super::receipts::child_directory(parent, "mirror-path-v1", create)?;
        Wal::open_selected(
            &root,
            64 * 1024 * 1024,
            WalLimits::default().with_completion_capacity(FACTS_PER_DELIVERY),
            super::receipt_archive::active,
        )
    }
    fn replay(node: &str, wal: &Wal, limits: WalLimits) -> Result<(Histories, Usage), String> {
        let mut histories = Histories::new();
        let mut usage = Usage::default();
        wal.visit_receipt_frames(|record| {
            if record.endpoint != node || record.sender != node || record.path != "/mirror-path" {
                return Err("invalid mirror path journal record".into());
            }
            let (id, scope, facts) = decode(&record)?;
            if record.seq != usage.facts as u64 + facts.len() as u64 {
                return Err("invalid mirror path logical sequence".into());
            }
            scope.validate()?;
            if scope.source != node {
                return Err("foreign mirror path scope".into());
            }
            let prefix = if record.type_key == KEY {
                None
            } else {
                // Each original payload was [id,scope,fact]. Count its shared
                // prefix for every fact, without materializing the expanded page.
                let prefix = serde_json::to_vec(&(id, &scope))
                    .map_err(|e| e.to_string())?
                    .len()
                    + 1;
                Some(prefix)
            };
            let entry = match histories.entry(id) {
                std::collections::btree_map::Entry::Vacant(entry) => {
                    entry.insert((scope, PathHistory::default()))
                }
                std::collections::btree_map::Entry::Occupied(entry) if entry.get().0 == scope => {
                    entry.into_mut()
                }
                _ => return Err("mirror path group identity changed".into()),
            };
            for fact in facts {
                let length = match prefix {
                    Some(n) => n + serde_json::to_vec(&fact).map_err(|e| e.to_string())?.len(),
                    None => record.payload.len(),
                };
                if matches!(fact, Fact::Dispatch { .. }) || entry.1.group_drained {
                    limits.reserve_receipt_fact(usage.facts, usage.bytes, &record, KEY, length)?;
                }
                usage.charge(wal, &record, length)?;
                entry.1.apply(fact, || Ok(()))?;
            }
            Ok(())
        })?;
        Ok((histories, usage))
    }
    pub(crate) fn open(
        node: &str,
        parent: &Path,
        target: Arc<super::path_target::Journal>,
    ) -> Result<Self, String> {
        let wal = Self::open_wal(parent, true)?;
        let (_, usage) = Self::checked(parent, node, &wal, Default::default(), |_| Ok(()))?;
        wal.sync()?;
        Ok(Self {
            node: node.into(),
            target,
            wal,
            admission_limits: Default::default(),
            writer: Arc::new(tokio::sync::Mutex::new(usage)),
        })
    }
    fn checked(
        parent: &Path,
        node: &str,
        wal: &Wal,
        limits: WalLimits,
        mut inspect: impl FnMut(Histories) -> Result<(), String>,
    ) -> Result<(Histories, Usage), String> {
        let (live, usage) = Self::replay(node, wal, limits)?;
        let minimum = archive::visit(parent, node, |old| {
            if old.keys().any(|id| live.contains_key(id)) {
                return Err("settled group present in active WAL".into());
            }
            inspect(old)
        })?;
        if usage.facts < minimum {
            return Err("incomplete active mirror generation".into());
        }
        Ok((live, usage))
    }
}

/// One installation of a managed path policy, including repeated revisions
/// that use the same source prefix and shadow path.
#[derive(Clone)]
pub(crate) struct PathStream {
    journal: Arc<PathJournal>,
    pub(crate) scope: Arc<PathScope>,
    pub(crate) id: Uuid,
    history: Arc<tokio::sync::Mutex<PathHistory>>,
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
            history: Default::default(),
        }
    }
    async fn record(&self, fact: Fact) -> Result<(), String> {
        let guard = self.journal.writer.clone().lock_owned().await;
        let stream = self.clone();
        tokio::task::spawn_blocking(move || {
            let mut usage = guard;
            let log = &stream.journal;
            let closing = matches!(fact, Fact::Drained);
            let mut history = stream.history.blocking_lock();
            if history.group_drained {
                return if closing {
                    Ok(())
                } else {
                    Err("mirror path group already drained".into())
                };
            }
            let payload = serde_json::to_vec(&(stream.id, stream.scope.as_ref(), &fact))
                .map_err(|e| e.to_string())?;
            let record = WalRecord {
                endpoint: log.node.clone(),
                sender: log.node.clone(),
                path: "/mirror-path".into(),
                type_key: KEY.into(),
                seq: usage.facts as u64 + 1,
                payload: payload.into(),
            };
            let mut next = *usage;
            if matches!(fact, Fact::Dispatch { .. }) {
                log.admission_limits.reserve_receipt_fact(
                    usage.facts,
                    usage.bytes,
                    &record,
                    KEY,
                    record.payload.len(),
                )?;
            }
            next.charge(&log.wal, &record, record.payload.len())?;
            history.apply(fact, || {
                log.wal.append(record)?;
                *usage = next;
                log.wal.sync()
            })?;
            if closing {
                history.deliveries.clear();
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
            && !self.history.lock().await.group_drained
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

#[derive(Deserialize)]
struct Page(
    Uuid,
    PathScope,
    #[serde(deserialize_with = "read_page_facts")] Vec<Fact>,
);

fn read_page_facts<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<Fact>, D::Error> {
    struct Visitor;
    impl<'de> serde::de::Visitor<'de> for Visitor {
        type Value = Vec<Fact>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a nonempty bounded array of mirror path facts")
        }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> Result<Self::Value, A::Error> {
            use serde::de::Error;
            let mut facts = Vec::new();
            while let Some(fact) = seq.next_element()? {
                if facts.len() == PAGE_FACTS {
                    return Err(A::Error::custom("too many mirror path facts"));
                }
                facts.push(fact);
            }
            if facts.is_empty() {
                return Err(A::Error::custom("empty mirror path page"));
            }
            Ok(facts)
        }
    }
    deserializer.deserialize_seq(Visitor)
}

fn decode(record: &WalRecord) -> Result<(Uuid, PathScope, Vec<Fact>), String> {
    if record.type_key == KEY {
        let (id, scope, fact) =
            serde_json::from_slice(&record.payload).map_err(|e| e.to_string())?;
        return Ok((id, scope, vec![fact]));
    }
    if record.type_key != PAGE || record.payload.len() > PAGE_BYTES {
        return Err("invalid mirror path history page".into());
    }
    let Page(id, scope, facts) =
        serde_json::from_slice(&record.payload).map_err(|e| e.to_string())?;
    Ok((id, scope, facts))
}

fn pack_segment(records: Vec<WalRecord>) -> Result<Vec<WalRecord>, String> {
    let mut input = records.into_iter().peekable();
    let mut output = Vec::new();
    while let Some(mut first) = input.next() {
        if first.type_key != KEY || first.payload.len() >= PAGE_BYTES {
            output.push(first);
            continue;
        }
        let (id, scope, mut facts) = decode(&first)?;
        let mut input_bytes = first.payload.len();
        while let Some(next) = input.peek() {
            if next.type_key != KEY
                || facts.len() == PAGE_FACTS
                || input_bytes + next.payload.len() + 2 > PAGE_BYTES
            {
                break;
            }
            let (other, _, mut more) = decode(next)?;
            if other != id {
                break;
            }
            input_bytes += next.payload.len();
            first.seq = next.seq;
            facts.append(&mut more);
            input.next();
        }
        if facts.len() > 1 {
            first.type_key = PAGE.into();
            first.payload = serde_json::to_vec(&(id, scope, facts))
                .map_err(|e| e.to_string())?
                .into();
            if first.payload.len() > PAGE_BYTES {
                return Err("packed mirror history exceeds page budget".into());
            }
        }
        output.push(first);
    }
    Ok(output)
}

#[derive(Serialize)]
pub struct Compaction {
    pub segments_replaced: usize,
    pub bytes_before: u64,
    pub bytes_after: u64,
}
/// Offline, lossless reclamation of repeated path scopes and frame headers.
pub fn compact(parent: &Path, node: &str) -> Result<Compaction, String> {
    parrot_config::endpoint::validate_node_id(node).map_err(|e| e.to_string())?;
    let wal = PathJournal::open_wal(parent, false)?;
    // Validate group identities and all state transitions before touching any segment.
    PathJournal::checked(parent, node, &wal, Default::default(), |_| Ok(()))?;
    let (segments_replaced, bytes_before, bytes_after) =
        wal.repack_receipt_segments(pack_segment)?;
    Ok(Compaction {
        segments_replaced,
        bytes_before,
        bytes_after,
    })
}

pub fn inspect_path(
    parent: &Path,
    scope: &PathScope,
) -> Result<BTreeMap<Uuid, PathHistory>, String> {
    scope.validate()?;
    let wal = PathJournal::open_wal(parent, false)?;
    let mut result = BTreeMap::new();
    let (histories, _) = PathJournal::checked(
        parent,
        &scope.source,
        &wal,
        Default::default(),
        |archived| {
            for (id, (key, history)) in archived {
                if key == *scope && result.insert(id, history).is_some() {
                    return Err("duplicate archived mirror group".into());
                }
            }
            Ok(())
        },
    )?;
    result.extend(
        histories
            .into_iter()
            .filter(|(_, (key, _))| key == scope)
            .map(|(id, (_, h))| (id, h)),
    );
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn scope() -> PathScope {
        PathScope {
            source: "source".into(),
            session: MirrorSessionId {
                incarnation: [1; 16],
                sequence: 3,
            },
            source_prefix: "/user/reader".into(),
            shadow_path: "parrot://target/user/shadow".into(),
        }
    }
    fn intent(seq: u64, group: Uuid, scope: &PathScope) -> WalRecord {
        let fact = Fact::Dispatch {
            cid: seq,
            key: "app:increment".into(),
            digest: hex::encode(Sha256::digest(seq.to_le_bytes())),
        };
        WalRecord {
            endpoint: scope.source.clone(),
            sender: scope.source.clone(),
            seq,
            path: "/mirror-path".into(),
            type_key: KEY.into(),
            payload: serde_json::to_vec(&(group, scope, fact)).unwrap().into(),
        }
    }
    #[tokio::test]
    async fn source_can_finish_existing_dispatch_at_capacity() {
        let s = scope();
        let first = intent(1, Uuid::new_v4(), &s);
        let one_dispatch = WalLimits::default()
            .reserve_receipt_fact(0, 0, &first, KEY, first.payload.len())
            .unwrap();
        for limits in [
            WalLimits {
                max_pending_records: 1,
                ..Default::default()
            },
            WalLimits {
                max_pending_bytes: one_dispatch,
                ..Default::default()
            },
        ] {
            let parent = tempfile::tempdir().unwrap();
            let wal = Wal::open_with_limits(
                parent.path().join("mirror-path-v1"),
                4096,
                limits.with_completion_capacity(FACTS_PER_DELIVERY),
            )
            .unwrap();
            let target = Arc::new(
                super::super::path_target::Journal::open("source", parent.path(), true).unwrap(),
            );
            let journal = Arc::new(PathJournal {
                node: "source".into(),
                target,
                wal,
                admission_limits: limits,
                writer: Default::default(),
            });
            let stream = PathStream::new(journal, s.session, &s.source_prefix, &s.shadow_path);
            stream.dispatch(1, "app:increment", b"a").await.unwrap();
            assert!(stream
                .dispatch(2, "app:increment", b"b")
                .await
                .unwrap_err()
                .contains("budget"));
            assert!(stream
                .admission(2, true, None)
                .await
                .unwrap_err()
                .contains("unknown"));
            assert!(stream.drained().await.unwrap_err().contains("incomplete"));
            stream.resolved(1, Uuid::new_v4()).await.unwrap();
            assert!(stream
                .resolved(1, Uuid::new_v4())
                .await
                .unwrap_err()
                .contains("duplicate"));
            stream.admission(1, true, None).await.unwrap();
            stream.drained().await.unwrap();
            stream.drained().await.unwrap();
            let id = stream.id;
            drop(stream);
            compact(parent.path(), "source").unwrap();
            let wal = PathJournal::open_wal(parent.path(), false).unwrap();
            assert_eq!(wal.pending_len().unwrap(), 1);
            let (histories, usage) = PathJournal::replay("source", &wal, limits).unwrap();
            assert_eq!(usage.facts, 4);
            assert!(histories[&id].1.group_drained);
        }
    }
    #[tokio::test]
    async fn packed_facts_charge_original_record_and_byte_limits_on_replay_and_append() {
        use crate::durable::WalLimits;
        let scope = scope();
        let id = Uuid::new_v4();
        let rows: Vec<_> = (1..=3).map(|n| intent(n, id, &scope)).collect();
        let page = pack_segment(rows.clone()).unwrap().pop().unwrap();
        let scratch = tempfile::tempdir().unwrap();
        let reference = Wal::open(scratch.path()).unwrap();
        let mut original = Usage::default();
        for row in &rows {
            original.charge(&reference, row, row.payload.len()).unwrap();
        }
        for by_count in [true, false] {
            let limits = if by_count {
                WalLimits {
                    max_pending_records: 3,
                    ..Default::default()
                }
            } else {
                WalLimits {
                    max_pending_bytes: original.bytes,
                    ..Default::default()
                }
            };
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("mirror-path-v1");
            let wal = Wal::open_with_limits(&path, 4096, limits).unwrap();
            wal.append(page.clone()).unwrap();
            let (_, usage) = PathJournal::replay("source", &wal, limits).unwrap();
            assert_eq!((usage.facts, usage.bytes), (3, original.bytes));
            let target = Arc::new(
                super::super::path_target::Journal::open("source", dir.path(), true).unwrap(),
            );
            let journal = Arc::new(PathJournal {
                admission_limits: limits,
                node: "source".into(),
                target,
                wal,
                writer: Arc::new(tokio::sync::Mutex::new(usage)),
            });
            let stream = PathStream::new(
                journal,
                scope.session,
                &scope.source_prefix,
                &scope.shadow_path,
            );
            let error = stream.dispatch(4, "app:test", b"full").await.unwrap_err();
            assert!(error.contains(if by_count {
                "logical count"
            } else {
                "logical byte"
            }));
            drop(stream);
            let smaller = if by_count {
                WalLimits {
                    max_pending_records: 2,
                    ..limits
                }
            } else {
                WalLimits {
                    max_pending_bytes: original.bytes - 1,
                    ..limits
                }
            };
            let wal = Wal::open_with_limits(&path, 4096, smaller).unwrap();
            assert_eq!(wal.pending_len().unwrap(), 1);
            assert!(PathJournal::replay("source", &wal, smaller)
                .err()
                .unwrap()
                .contains(if by_count {
                    "logical count"
                } else {
                    "logical byte"
                }));
        }
    }
    #[test]
    fn raw_ack_cannot_hide_invalid_receipt_history_from_compaction() {
        let dir = tempfile::tempdir().unwrap();
        let scope = scope();
        let wal = PathJournal::open_wal(dir.path(), true).unwrap();
        wal.append(intent(1, Uuid::new_v4(), &scope)).unwrap();
        wal.ack("source", "source", 1).unwrap();
        wal.sync().unwrap();
        drop(wal);
        assert!(inspect_path(dir.path(), &scope)
            .err()
            .unwrap()
            .contains("invalid mirror path journal record"));
        assert!(compact(dir.path(), "source")
            .err()
            .unwrap()
            .contains("invalid mirror path journal record"));
    }
    #[tokio::test]
    async fn partial_segment_replacement_preserves_incomplete_groups_and_next_sequence() {
        let dir = tempfile::tempdir().unwrap();
        let scope = scope();
        let group = Uuid::new_v4();
        let wal = Wal::open_with(dir.path().join("mirror-path-v1"), 3500).unwrap();
        for seq in 1..=80 {
            wal.append(intent(seq, group, &scope)).unwrap();
        }
        wal.sync().unwrap();
        assert!(compact(dir.path(), "source").is_err());
        let mut segment = 0;
        assert!(wal
            .repack_receipt_segments(|input| {
                segment += 1;
                if segment == 2 {
                    return Err("injected interruption after first rename".into());
                }
                pack_segment(input)
            })
            .is_err());
        assert_eq!(segment, 2);
        let read = || serde_json::to_value(inspect_path(dir.path(), &scope).unwrap()).unwrap();
        let mixed = read();
        assert_eq!(
            mixed[group.to_string()]["deliveries"]
                .as_object()
                .unwrap()
                .len(),
            80
        );
        assert!(compact(dir.path(), "other").is_err());
        let report = compact(dir.path(), "source").unwrap();
        assert!(report.segments_replaced > 0 && report.bytes_before > report.bytes_after);
        assert_eq!(read(), mixed);
        assert_eq!(compact(dir.path(), "source").unwrap().segments_replaced, 0);
        let target =
            Arc::new(super::super::path_target::Journal::open("source", dir.path(), true).unwrap());
        let log = Arc::new(PathJournal::open("source", dir.path(), target).unwrap());
        let s = PathStream::new(log, scope.session, &scope.source_prefix, &scope.shadow_path);
        s.dispatch(1, "app:test", b"new").await.unwrap();
        s.admission(1, true, None).await.unwrap();
        s.drained().await.unwrap();
        let new = s.id;
        drop(s);
        let all = read();
        assert_eq!(all[group.to_string()], mixed[group.to_string()]);
        assert_eq!(all[new.to_string()]["group_drained"], true);
    }

    #[test]
    #[ignore = "Linux disk measurement; set PARROT_TEST_RECEIPT_BENCH_DIR to the measured filesystem"]
    fn source_wal_sync_cost() {
        let parent =
            std::env::var_os("PARROT_TEST_RECEIPT_BENCH_DIR").expect("measurement directory");
        let scope = scope();
        let group = Uuid::new_v4();
        let records: Vec<_> = (1..=256).map(|n| intent(n, group, &scope)).collect();
        for round in 0..5 {
            for per_fact in [round % 2 == 0, round % 2 != 0] {
                let dir = tempfile::tempdir_in(&parent).unwrap();
                let wal = PathJournal::open_wal(dir.path(), true).unwrap();
                let mut lat = Vec::with_capacity(records.len());
                let start = Instant::now();
                for record in &records {
                    let t = Instant::now();
                    wal.append(record.clone()).unwrap();
                    if per_fact {
                        wal.sync().unwrap();
                    }
                    lat.push(t.elapsed().as_nanos() as u64);
                }
                wal.sync().unwrap();
                let elapsed = start.elapsed().as_nanos() as u64;
                drop(wal);
                let before =
                    serde_json::to_value(inspect_path(dir.path(), &scope).unwrap()).unwrap();
                assert_eq!(
                    before[group.to_string()]["deliveries"]
                        .as_object()
                        .unwrap()
                        .len(),
                    records.len()
                );
                let sizes = compact(dir.path(), "source").unwrap();
                assert_eq!(
                    serde_json::to_value(inspect_path(dir.path(), &scope).unwrap()).unwrap(),
                    before
                );
                lat.sort_unstable();
                eprintln!(
                    "WAL_SAMPLE {}",
                    serde_json::json!({"round":round,"per_fact_sync":per_fact,"records":records.len(),"elapsed_ns":elapsed,"append_p50_ns":lat[127],"append_p95_ns":lat[243],"append_p99_ns":lat[253],"compaction":sizes})
                );
            }
        }
    }
}
