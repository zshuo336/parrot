// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use crate::durable::WalLimits;
use crate::mirror_control::receipt_archive::{checked_bytes, error, head, install, Head};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    node: String,
    previous: Option<Head>,
    retained_facts: u64,
    groups: Vec<(Identity, Deliveries)>,
}

pub(super) fn history(
    root: &Path,
    node: &str,
    mut visit: impl FnMut(&Identity, Deliveries) -> Result<(), String>,
) -> Result<(Retired, u64), String> {
    let mut retired = Retired::new();
    let mut current = head(root)?;
    let mut retained = None;
    while let Some(h) = current {
        let s: Snapshot = serde_json::from_slice(&checked_bytes(root, &h)?).map_err(error)?;
        if s.node != node
            || s.groups.is_empty()
            || s.previous.as_ref().map_or(0, |p| p.height).checked_add(1) != Some(h.height)
        {
            return Err("invalid target mirror archive generation".into());
        }
        retained.get_or_insert(s.retained_facts);
        for (id, rows) in s.groups {
            id.scope.validate()?;
            if target_node(&id.scope) != node || rows.is_empty() {
                return Err("invalid target mirror archive scope".into());
            }
            let (scope, ids) = retired
                .entry((id.scope.source.clone(), id.group))
                .or_insert_with(|| (id.scope.clone(), BTreeSet::new()));
            if *scope != id.scope
                || rows
                    .iter()
                    .any(|(cid, row)| !row.admitted || !row.drained || !ids.insert(*cid))
            {
                return Err("conflicting or unsettled archived target delivery".into());
            }
            visit(&id, rows)?;
        }
        current = s.previous;
    }
    Ok((retired, retained.unwrap_or(0)))
}

#[derive(Serialize, Debug)]
pub struct ArchiveReport {
    pub archived_deliveries: usize,
    pub released_facts: u64,
    pub active_facts: u64,
}

pub fn archive_drained(parent: &Path, node: &str) -> Result<ArchiveReport, String> {
    archive(parent, node, 64 * 1024 * 1024, WalLimits::default(), || {
        Ok(())
    })
}

fn archive(
    parent: &Path,
    node: &str,
    segment_max: u64,
    limits: WalLimits,
    before_switch: impl FnOnce() -> Result<(), String>,
) -> Result<ArchiveReport, String> {
    parrot_config::endpoint::validate_node_id(node).map_err(error)?;
    let root = parent.join(DIRECTORY);
    let journal = Journal::load(node, parent, false, segment_max, limits, |_, _| Ok(()))?;
    let (index, usage) = journal
        .index
        .into_inner()
        .unwrap()
        .ok_or("target path journal requires recovery")?;
    let mut pending = Index::new();
    let mut groups = Vec::new();
    let mut archived_deliveries = 0;
    for (key, (scope, rows)) in index {
        let (done, remaining): (Deliveries, Deliveries) =
            rows.into_iter().partition(|(_, row)| row.drained);
        if !done.is_empty() {
            archived_deliveries += done.len();
            groups.push((
                Identity {
                    group: key.1,
                    scope: scope.clone(),
                },
                done,
            ));
        }
        if !remaining.is_empty() {
            pending.insert(key, (scope, remaining));
        }
    }
    let original = usage.next_sequence() - 1;
    if archived_deliveries == 0 {
        return Ok(ArchiveReport {
            archived_deliveries,
            released_facts: 0,
            active_facts: original,
        });
    }
    let staged = tempfile::Builder::new()
        .prefix(".mirror-archive-")
        .tempdir_in(&root)
        .map_err(error)?;
    let physical = limits.with_completion_capacity(FACTS_PER_DELIVERY);
    let next = Wal::open_with_limits(staged.path(), segment_max, physical)?;
    let mut sequence = 0;
    // A local group drain settles every admission preceding it. Only Begin
    // and Admit can belong to a delivery that is still pending in this group.
    FORMAT.replay_frames(&journal.wal, node, |frame, bytes, _| {
        let (id, cid, change): (Identity, u64, Change) =
            serde_json::from_slice(bytes).map_err(error)?;
        if !matches!(change, Change::LocalGroupDrained)
            && pending
                .get(&(id.scope.source, id.group))
                .is_some_and(|(_, rows)| rows.contains_key(&cid))
        {
            let mut frame = frame.clone();
            sequence += 1;
            frame.seq = sequence;
            next.append(frame)?;
        }
        Ok(())
    })?;
    next.sync()?;
    drop(next);
    let next = Wal::open_with_limits(staged.path(), segment_max, physical)?;
    let (restored, usage) = Journal::replay(node, &next, &journal.retired, limits)?;
    if pending != restored || usage.next_sequence() - 1 != sequence {
        return Err("active target mirror copy differs".into());
    }
    drop(next);
    let snapshot = Snapshot {
        node: node.into(),
        previous: head(&root)?,
        retained_facts: sequence,
        groups,
    };
    let bytes = serde_json::to_vec(&snapshot).map_err(error)?;
    install(
        &root,
        staged,
        snapshot.previous.as_ref(),
        &bytes,
        before_switch,
    )?;
    Ok(ArchiveReport {
        archived_deliveries,
        released_facts: original - sequence,
        active_facts: sequence,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity() -> Identity {
        Identity {
            group: Uuid::new_v4(),
            scope: PathScope {
                source: "node".into(),
                source_prefix: "/user/src".into(),
                shadow_path: "/user/ledger".into(),
                session: MirrorSessionId {
                    incarnation: [8; 16],
                    sequence: 1,
                },
            },
        }
    }

    #[tokio::test]
    async fn target_can_finish_existing_delivery_at_capacity() {
        let key = "w".repeat(1024);
        for limits in [
            WalLimits {
                max_pending_records: 1,
                ..Default::default()
            },
            WalLimits {
                max_pending_bytes: 2048,
                ..Default::default()
            },
        ] {
            let dir = tempfile::tempdir().unwrap();
            let id = identity();
            let open = || {
                Arc::new(
                    Journal::load("node", dir.path(), true, 4096, limits, |_, _| Ok(())).unwrap(),
                )
            };
            let log = open();
            log.begin(&id, 1, &key, b"a", None).await.unwrap();
            assert!(log
                .begin(&id, 2, &key, b"b", None)
                .await
                .unwrap_err()
                .contains("budget"));
            assert!(log.admit(&id, 2).await.unwrap_err().contains("transition"));
            assert!(log
                .local_group_drained(&id)
                .await
                .unwrap_err()
                .contains("incomplete"));
            log.admit(&id, 1).await.unwrap();
            drop(log);
            let log = open();
            log.local_group_drained(&id).await.unwrap();
            log.local_group_drained(&id).await.unwrap();
            drop(log);
            compact(dir.path(), "node").unwrap();
            let log = open();
            assert_eq!(
                log.index
                    .lock()
                    .unwrap()
                    .as_ref()
                    .unwrap()
                    .1
                    .next_sequence(),
                4
            );
            drop(log);
            assert!(inspect(dir.path(), &id.scope).unwrap()[&id.group][&1].drained);
        }
    }
    #[tokio::test]
    async fn partial_group_preserves_dedup_and_pending_transitions_across_generations() {
        let tmp = tempfile::tempdir().unwrap();
        let parent = tmp.path();
        let id = identity();
        let limits = WalLimits {
            max_pending_records: 6,
            ..Default::default()
        };
        let open =
            || Arc::new(Journal::load("node", parent, true, 700, limits, |_, _| Ok(())).unwrap());
        let log = open();
        log.begin(&id, 0, "work", b"done", None).await.unwrap();
        log.admit(&id, 0).await.unwrap();
        log.local_group_drained(&id).await.unwrap();
        log.begin(&id, 4, "work", b"waiting", None).await.unwrap();
        log.admit(&id, 4).await.unwrap();
        log.begin(&id, 8, "work", b"started", None).await.unwrap();
        assert!(log
            .begin(&id, 9, "work", b"full", None)
            .await
            .unwrap_err()
            .contains("budget"));
        assert!(archive_drained(parent, "node")
            .unwrap_err()
            .contains("lock"));
        drop(log);
        let read = || inspect(parent, &id.scope).unwrap();
        let before = read();
        assert_eq!(
            archive(parent, "node", 700, limits, || Err("interrupted".into())).unwrap_err(),
            "interrupted"
        );
        assert!(read() == before);
        let report = archive(parent, "node", 700, limits, || Ok(())).unwrap();
        assert_eq!(
            (
                report.archived_deliveries,
                report.active_facts,
                report.released_facts
            ),
            (1, 3, 3)
        );
        assert!(read() == before);
        assert!(Wal::open(parent.join(DIRECTORY))
            .err()
            .unwrap()
            .contains("invalid segment name"));
        let log = open();
        assert!(log.begin(&id, 0, "work", b"retry", None).await.is_err());
        let mut foreign_scope = id.clone();
        foreign_scope.scope.session.sequence += 1;
        assert!(log
            .begin(&foreign_scope, 32, "work", b"new", None)
            .await
            .is_err());
        assert!(log.local_group_drained(&id).await.is_err());
        log.admit(&id, 8).await.unwrap();
        log.local_group_drained(&id).await.unwrap();
        drop(log);
        let report = archive(parent, "node", 700, limits, || Ok(())).unwrap();
        assert_eq!((report.archived_deliveries, report.active_facts), (2, 0));
        let log = open();
        log.local_group_drained(&id).await.unwrap();
        for cid in [0, 4, 8] {
            assert!(log.begin(&id, cid, "work", b"retry", None).await.is_err());
        }
        log.begin(&id, 12, "work", b"later", None).await.unwrap();
        drop(log);
        let result = read();
        assert_eq!(result[&id.group].len(), 4);
        assert!(result[&id.group][&4].drained && result[&id.group][&8].drained);
        assert!(!result[&id.group][&12].admitted);
        assert_eq!(archive_drained(parent, "node").unwrap().active_facts, 1);
        let root = parent.join(DIRECTORY);
        let h = head(&root).unwrap().unwrap();
        let s: Snapshot = serde_json::from_slice(&checked_bytes(&root, &h).unwrap()).unwrap();
        std::fs::write(
            s.previous.unwrap().directory(&root).join("settled.json"),
            b"{}",
        )
        .unwrap();
        assert!(Journal::open("node", parent, true)
            .err()
            .unwrap()
            .contains("digest mismatch"));
    }

    #[tokio::test]
    #[ignore = "requires the production CLI and a measurement directory"]
    async fn default_capacity_target_cli_reopens_and_rejects_retired_ids() {
        let dir = tempfile::tempdir_in(std::env::var_os("PARROT_TEST_RECEIPT_BENCH_DIR").unwrap())
            .unwrap();
        let parent = dir.path();
        let id = identity();
        let wal = super::super::super::receipts::open_child(parent, DIRECTORY, true).unwrap();
        let mut seq = 0;
        let mut append = |cid: u64, change: Change| {
            seq += 1;
            wal.append(WalRecord {
                endpoint: "node".into(),
                sender: "node".into(),
                path: PATH.into(),
                type_key: KEY.into(),
                seq,
                payload: serde_json::to_vec(&(&id, cid, change)).unwrap().into(),
            })
            .unwrap();
        };
        let begin = |cid: u64| Change::Begin {
            key: "work".into(),
            digest: hex::encode(Sha256::digest(cid.to_le_bytes())),
            mailbox: None,
        };
        for cid in 0..33_332 {
            append(cid, begin(cid));
            append(cid, Change::Admit);
            append(cid, Change::Drain);
        }
        append(33_332, begin(33_332));
        append(33_332, Change::Admit);
        append(33_333, begin(33_333));
        append(33_334, begin(33_334));
        wal.sync().unwrap();
        drop(wal);
        let open = || Arc::new(Journal::open("node", parent, true).unwrap());
        let log = open();
        assert!(log
            .begin(&id, 33_335, "work", b"new", None)
            .await
            .unwrap_err()
            .contains("budget"));
        log.drain(&id, 33_332).await.unwrap();
        log.admit(&id, 33_333).await.unwrap();
        log.drain(&id, 33_333).await.unwrap();
        drop(log);
        let before = inspect(parent, &id.scope).unwrap();
        let out = std::process::Command::new(std::env::var_os("PARROT_TEST_ARCHIVE_CLI").unwrap())
            .args(["archive-mirror-path-target", "--directory"])
            .arg(parent)
            .args(["--node", "node"])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(
            report,
            serde_json::json!({"archived_deliveries":33334,"released_facts":100002,"active_facts":1})
        );
        assert!(inspect(parent, &id.scope).unwrap() == before);
        let log = open();
        assert!(log.begin(&id, 0, "work", b"old", None).await.is_err());
        assert!(log.begin(&id, 33_334, "work", b"old", None).await.is_err());
        log.admit(&id, 33_334).await.unwrap();
        log.begin(&id, 33_335, "work", b"new", None).await.unwrap();
        drop(log);
        let result = inspect(parent, &id.scope).unwrap();
        assert_eq!(result[&id.group].len(), 33_336);
        assert!(result[&id.group][&33_333].drained);
        assert!(result[&id.group][&33_334].admitted && !result[&id.group][&33_334].drained);
        assert!(!result[&id.group][&33_335].admitted);
        eprintln!(
            "TARGET_DEFAULT_CAPACITY {report} duplicate_rejected=2 pending_admitted=1 post_limit_completions=3 appended=1"
        );
    }
}
