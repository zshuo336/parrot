// SPDX-License-Identifier: AGPL-3.0-only
use super::super::receipt_archive::*;
use super::*;
use crate::durable::WalLimits;
#[cfg(test)]
use std::fs;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    node: String,
    previous: Option<Head>,
    retained_facts: usize,
    groups: Histories,
}
fn snapshot(root: &Path, node: &str, h: &Head) -> Result<Snapshot, String> {
    let bytes = checked_bytes(root, h)?;
    let s: Snapshot = serde_json::from_slice(&bytes).map_err(error)?;
    if s.node != node
        || s.previous.as_ref().map_or(0, |p| p.height).checked_add(1) != Some(h.height)
        || s.groups.is_empty()
        || s.groups.values().any(|(scope, g)| {
            scope.source != node
                || !g.group_drained
                || g.deliveries.is_empty()
                || g.deliveries.values().any(|r| !r.admitted || !r.drained)
        })
    {
        return Err("invalid settled mirror history".into());
    }
    Ok(s)
}
pub(super) fn visit(
    parent: &Path,
    node: &str,
    mut apply: impl FnMut(Histories) -> Result<(), String>,
) -> Result<usize, String> {
    let root = parent.join("mirror-path-v1");
    let mut required = None;
    visit_chain(&root, |h| {
        let s = snapshot(&root, node, h)?;
        required.get_or_insert(s.retained_facts);
        apply(s.groups)?;
        Ok(s.previous)
    })?;
    Ok(required.unwrap_or(0))
}
#[derive(Serialize, Debug)]
pub struct ArchiveReport {
    pub archived_groups: usize,
    pub released_facts: usize,
    pub active_facts: usize,
}
pub fn archive_settled(parent: &Path, node: &str) -> Result<ArchiveReport, String> {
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
    let root = super::super::receipts::child_directory(parent, "mirror-path-v1", false)?;
    let physical = limits.with_completion_capacity(FACTS_PER_DELIVERY);
    let wal = Wal::open_selected(&root, segment_max, physical, active)?;
    let (all, usage) = PathJournal::checked(parent, node, &wal, limits, |_| Ok(()))?;
    let (settled, pending): (Histories, Histories) =
        all.into_iter().partition(|(_, (_, g))| g.group_drained);
    let archived_groups = settled.len();
    if archived_groups == 0 {
        return Ok(ArchiveReport {
            archived_groups,
            released_facts: 0,
            active_facts: usage.facts,
        });
    }
    let previous = head(&root)?;
    let staged = tempfile::Builder::new()
        .prefix(".mirror-archive-")
        .tempdir_in(&root)
        .map_err(error)?;
    let next = Wal::open_with_limits(staged.path(), segment_max, physical)?;
    let mut sequence = 0;
    wal.visit_receipt_frames(|mut row| {
        let (id, _, facts) = decode(&row)?;
        if pending.contains_key(&id) {
            sequence += facts.len() as u64;
            row.seq = sequence;
            next.append(row)?;
        }
        Ok(())
    })?;
    next.sync()?;
    drop(next);
    let next = Wal::open_with_limits(staged.path(), segment_max, physical)?;
    let (restored, active_usage) = PathJournal::replay(node, &next, limits)?;
    if restored != pending || active_usage.facts as u64 != sequence {
        return Err("active mirror copy differs".into());
    }
    drop(next);
    let s = Snapshot {
        node: node.into(),
        previous,
        retained_facts: active_usage.facts,
        groups: settled,
    };
    let bytes = serde_json::to_vec(&s).map_err(error)?;
    install(&root, staged, s.previous.as_ref(), &bytes, before_switch)?;
    Ok(ArchiveReport {
        archived_groups,
        released_facts: usage.facts - active_usage.facts,
        active_facts: active_usage.facts,
    })
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    mod crash_recovery;

    use super::*;
    fn scope() -> PathScope {
        PathScope {
            source: "source".into(),
            session: MirrorSessionId {
                incarnation: [9; 16],
                sequence: 1,
            },
            source_prefix: "/user/main".into(),
            shadow_path: "parrot://target/user/ledger".into(),
        }
    }
    fn row(id: Uuid, seq: u64, fact: Fact) -> WalRecord {
        WalRecord {
            endpoint: "source".into(),
            sender: "source".into(),
            path: "/mirror-path".into(),
            type_key: KEY.into(),
            seq,
            payload: serde_json::to_vec(&(id, scope(), fact)).unwrap().into(),
        }
    }
    fn dispatch() -> Fact {
        Fact::Dispatch {
            cid: 7,
            key: "work".into(),
            digest: hex::encode(Sha256::digest(b"seven")),
        }
    }
    fn admission() -> Fact {
        Fact::Admission {
            cid: 7,
            drained: true,
            mailbox: None,
        }
    }
    #[tokio::test]
    #[ignore = "requires the frozen parrot-app CLI and Linux measurement directory"]
    async fn default_capacity_can_archive_through_cli_and_resume() {
        let dir = tempfile::tempdir_in(std::env::var_os("PARROT_TEST_RECEIPT_BENCH_DIR").unwrap())
            .unwrap();
        let parent = dir.path();
        let wal = PathJournal::open_wal(parent, true).unwrap();
        let settled = Uuid::new_v4();
        let pending = Uuid::new_v4();
        let mut batch = Vec::new();
        let mut seq = 0;
        let mut append = |id, fact| {
            seq += 1;
            batch.push(row(id, seq, fact));
            if batch.len() == PAGE_FACTS || seq == 99_999 {
                for packed in pack_segment(std::mem::take(&mut batch)).unwrap() {
                    wal.append(packed).unwrap();
                }
            }
        };
        for cid in 1..=49_998 {
            append(
                settled,
                Fact::Dispatch {
                    cid,
                    key: "work".into(),
                    digest: hex::encode(Sha256::digest(cid.to_le_bytes())),
                },
            );
            append(
                settled,
                Fact::Admission {
                    cid,
                    drained: true,
                    mailbox: None,
                },
            );
        }
        append(pending, dispatch());
        append(
            pending,
            Fact::Dispatch {
                cid: 8,
                key: "work".into(),
                digest: hex::encode(Sha256::digest(b"eight")),
            },
        );
        append(settled, Fact::Drained);
        wal.sync().unwrap();
        drop(wal);
        let open = || {
            let target = Arc::new(
                super::super::super::path_target::Journal::open("source", parent, true).unwrap(),
            );
            let journal = Arc::new(PathJournal::open("source", parent, target).unwrap());
            let s = scope();
            PathStream::new(journal, s.session, &s.source_prefix, &s.shadow_path)
        };
        let stream = open();
        stream.dispatch(0, "work", b"last").await.unwrap();
        assert!(stream
            .dispatch(1, "work", b"new")
            .await
            .unwrap_err()
            .contains("logical count budget"));
        let mailbox = Uuid::new_v4();
        stream.resolved(0, mailbox).await.unwrap();
        stream.admission(0, false, None).await.unwrap();
        stream.drained().await.unwrap();
        let completed = stream.id;
        drop(stream);
        let before = inspect_path(parent, &scope()).unwrap();
        let output =
            std::process::Command::new(std::env::var_os("PARROT_TEST_ARCHIVE_CLI").unwrap())
                .arg("archive-mirror-path")
                .arg("--directory")
                .arg(parent)
                .args(["--node", "source"])
                .output()
                .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["released_facts"], 100_001);
        assert_eq!(report["active_facts"], 2);
        let stream = open();
        stream.dispatch(1, "work", b"new").await.unwrap();
        let new = stream.id;
        drop(stream);
        let mut after = inspect_path(parent, &scope()).unwrap();
        assert_eq!(after.remove(&new).unwrap().deliveries.len(), 1);
        assert!(after == before);
        assert_eq!(after[&settled].deliveries.len(), 49_998);
        assert_eq!(after[&completed].deliveries[&0].mailbox, Some(mailbox));
        assert!(after[&completed].group_drained);
        assert!(!after[&pending].deliveries[&7].admitted);
        eprintln!(
            "DEFAULT_CAPACITY {report} settled_deliveries=49999 pending_deliveries=2 post_limit_completions=3 appended=1"
        );
    }
    #[tokio::test]
    async fn full_mixed_journal_switch_retry_and_next_generation_preserve_history() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path();
        let root = parent.join("mirror-path-v1");
        let limits = WalLimits {
            max_pending_records: 4,
            ..Default::default()
        };
        let open = || Wal::open_selected(&root, 450, limits, active).unwrap();
        let first = Uuid::new_v4();
        let pending = Uuid::new_v4();
        let wal = open();
        for r in [
            row(first, 1, dispatch()),
            row(pending, 2, dispatch()),
            row(first, 3, admission()),
            row(first, 4, Fact::Drained),
        ] {
            wal.append(r).unwrap();
        }
        wal.sync().unwrap();
        assert!(wal
            .append(row(Uuid::new_v4(), 5, dispatch()))
            .unwrap_err()
            .contains("budget"));
        assert!(archive(parent, "source", 450, limits, || Ok(())).is_err());
        drop(wal);
        let inspect = || serde_json::to_value(inspect_path(parent, &scope()).unwrap()).unwrap();
        let before = inspect();
        assert!(
            archive(parent, "source", 450, limits, || Err(
                "cut before switch".into()
            ))
            .unwrap_err()
                == "cut before switch"
        );
        assert_eq!(inspect(), before);
        let report = archive(parent, "source", 450, limits, || Ok(())).unwrap();
        assert_eq!(
            (
                report.archived_groups,
                report.released_facts,
                report.active_facts
            ),
            (1, 3, 1)
        );
        assert_eq!(inspect(), before);
        assert_eq!(
            archive(parent, "source", 450, limits, || Ok(()))
                .unwrap()
                .archived_groups,
            0
        );
        assert!(Wal::open(&root)
            .err()
            .unwrap()
            .contains("invalid segment name"));
        let wal = open();
        let (_, usage) = PathJournal::checked(parent, "source", &wal, limits, |_| Ok(())).unwrap();
        let target = Arc::new(
            super::super::super::path_target::Journal::open("source", parent, true).unwrap(),
        );
        let journal = Arc::new(PathJournal {
            admission_limits: limits,
            node: "source".into(),
            target,
            wal,
            writer: Arc::new(tokio::sync::Mutex::new(usage)),
        });
        let s = scope();
        let stream = PathStream::new(journal, s.session, &s.source_prefix, &s.shadow_path);
        let later = stream.id;
        stream.dispatch(9, "work", b"later").await.unwrap();
        stream.admission(9, true, None).await.unwrap();
        stream.drained().await.unwrap();
        drop(stream);
        let second = inspect();
        assert_eq!(second[later.to_string()]["group_drained"], true);
        assert_eq!(second[pending.to_string()], before[pending.to_string()]);
        assert_eq!(
            archive(parent, "source", 450, limits, || Ok(()))
                .unwrap()
                .released_facts,
            3
        );
        assert_eq!(inspect(), second);
        let current = head(&root).unwrap().unwrap();
        let live = current.directory(&root).join("seg-00000001.log");
        let saved = fs::read(&live).unwrap();
        fs::write(&live, []).unwrap();
        assert!(inspect_path(parent, &scope())
            .err()
            .unwrap()
            .contains("incomplete active mirror generation"));
        fs::write(&live, saved).unwrap();
        let prior = snapshot(&root, "source", &current)
            .unwrap()
            .previous
            .unwrap();
        std::fs::write(prior.directory(&root).join(SNAPSHOT), b"{}").unwrap();
        assert!(inspect_path(parent, &scope())
            .err()
            .unwrap()
            .contains("digest mismatch"));
        assert!(archive_settled(parent, "source")
            .err()
            .unwrap()
            .contains("digest mismatch"));
        std::fs::remove_file(root.join(POINTER)).unwrap();
        assert!(PathJournal::open_wal(parent, true)
            .err()
            .unwrap()
            .contains("missing active"));
    }
}
