// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use crate::durable::WalLimits;
use crate::mirror_control::receipt_archive::{checked_bytes, error, head, install, Head};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    node: String,
    side: Side,
    previous: Option<Head>,
    retained_facts: u64,
    slots: Vec<(Scope, TargetInspection)>,
}

pub(super) fn history(
    root: &Path,
    node: &str,
    side: Side,
    mut visit: impl FnMut(&Scope, TargetInspection),
) -> Result<(BTreeSet<Scope>, u64), String> {
    let mut scopes = BTreeSet::new();
    let mut current = head(root)?;
    let mut minimum = None;
    while let Some(h) = current {
        let snapshot: Snapshot =
            serde_json::from_slice(&checked_bytes(root, &h)?).map_err(error)?;
        if snapshot.node != node
            || snapshot.side != side
            || snapshot.slots.is_empty()
            || snapshot
                .previous
                .as_ref()
                .map_or(0, |p| p.height)
                .checked_add(1)
                != Some(h.height)
        {
            return Err("invalid slot archive generation".into());
        }
        minimum.get_or_insert(snapshot.retained_facts);
        for (scope, info) in snapshot.slots {
            scope.target.validate()?;
            if scope.slot.sequence == 0
                || side.owner(&scope) != node
                || info.retired != (side == Side::Target)
                || (side == Side::Source && info.deliveries.is_empty())
                || info.deliveries.iter().any(|(cid, row)| {
                    *cid != row.correlation || (side == Side::Source && row.admitted)
                })
                || !scopes.insert(scope.clone())
            {
                return Err("invalid archived mirror slot".into());
            }
            visit(&scope, info);
        }
        current = snapshot.previous;
    }
    Ok((scopes, minimum.unwrap_or(0)))
}

#[derive(Serialize, Debug)]
pub struct ArchiveReport {
    pub archived_slots: usize,
    pub released_facts: u64,
    pub active_facts: u64,
}

pub fn archive_target(parent: &Path, node: &str) -> Result<ArchiveReport, String> {
    archive(parent, node, None, Default::default(), || Ok(()))
}

pub fn archive_dispatch(
    parent: &Path,
    node: &str,
    target_parent: &Path,
    target_node: &str,
) -> Result<ArchiveReport, String> {
    archive(
        parent,
        node,
        Some((target_parent, target_node)),
        Default::default(),
        || Ok(()),
    )
}

fn matched(source: &TargetInspection, target: &TargetInspection) -> bool {
    target.retired
        && !source.deliveries.is_empty()
        && source.deliveries.iter().all(|(cid, s)| {
            target.deliveries.get(cid).is_some_and(|t| {
                t.admitted && t.type_key == s.type_key && t.payload_sha256 == s.payload_sha256
            })
        })
}

fn archive(
    parent: &Path,
    node: &str,
    target: Option<(&Path, &str)>,
    limits: WalLimits,
    before_switch: impl FnOnce() -> Result<(), String>,
) -> Result<ArchiveReport, String> {
    parrot_config::endpoint::validate_node_id(node).map_err(error)?;
    let side = if target.is_some() {
        Side::Source
    } else {
        Side::Target
    };
    let (directory, key, path) = side.format();
    let root = parent.join(directory);
    let log = TargetJournal::load(node, parent, false, side, limits, |_, _| {})?;
    let original = log.writer.try_lock().map_err(error)?.next_sequence() - 1;
    let index = log.index.into_inner().unwrap();
    let mut proved = BTreeSet::new();
    if let Some((target_parent, target_node)) = target {
        parrot_config::endpoint::validate_node_id(target_node).map_err(error)?;
        let mut check = |s: &Scope, t: &TargetInspection| {
            if index.get(s).is_some_and(|source| matched(source, t)) {
                proved.insert(s.clone());
            }
        };
        let proof = TargetJournal::load(
            target_node,
            target_parent,
            false,
            Side::Target,
            Default::default(),
            |s, t| check(s, &t),
        )?;
        for (s, t) in proof.index.into_inner().unwrap() {
            check(&s, &t);
        }
    }
    let (slots, pending): (BTreeMap<_, _>, BTreeMap<_, _>) = index
        .into_iter()
        .partition(|(s, info)| info.retired || proved.contains(s));
    let archived_slots = slots.len();
    if archived_slots == 0 {
        return Ok(ArchiveReport {
            archived_slots,
            released_facts: 0,
            active_facts: original,
        });
    }
    let staged = tempfile::Builder::new()
        .prefix(".mirror-archive-")
        .tempdir_in(&root)
        .map_err(error)?;
    let segment_max = 64 * 1024 * 1024;
    let next = Wal::open_with_limits(staged.path(), segment_max, side.wal_limits(limits))?;
    let mut sequence = 0;
    Format { key, path }.replay_frames(&log.wal, node, |frame, bytes, _| {
        let (scope, _): (Scope, serde::de::IgnoredAny) =
            serde_json::from_slice(bytes).map_err(error)?;
        if pending.contains_key(&scope) {
            let mut frame = frame.clone();
            sequence += 1;
            frame.seq = sequence;
            next.append(frame)?;
        }
        Ok(())
    })?;
    next.sync()?;
    drop(next);
    let next = Wal::open_with_limits(staged.path(), segment_max, side.wal_limits(limits))?;
    let (restored, usage) = TargetJournal::replay(node, side, &next, &log.archived, limits)?;
    if restored != pending || usage.next_sequence() - 1 != sequence {
        return Err("active slot copy differs".into());
    }
    drop(next);
    let snapshot = Snapshot {
        side,
        node: node.into(),
        previous: head(&root)?,
        retained_facts: sequence,
        slots: slots.into_iter().collect(),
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
        archived_slots,
        released_facts: original - sequence,
        active_facts: sequence,
    })
}

#[cfg(test)]
mod tests {
    use super::super::tests::scope;
    use super::*;
    use sha2::{Digest, Sha256};

    #[tokio::test]
    async fn only_pending_target_work_can_complete_at_saturation() {
        for count_limited in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let s = scope();
            let mut unseen = s.clone();
            unseen.slot.sequence += 1;
            let limits = if count_limited {
                WalLimits {
                    max_pending_records: 2,
                    ..Default::default()
                }
            } else {
                WalLimits {
                    max_pending_bytes: 1200,
                    ..Default::default()
                }
            };
            let open = || {
                Arc::new(
                    TargetJournal::load(
                        "target",
                        dir.path(),
                        true,
                        Side::Target,
                        limits,
                        |_, _| {},
                    )
                    .unwrap(),
                )
            };
            let log = open();
            let mut count = 0;
            while log.begin(&s, count, "work", b"a").await.is_ok() {
                count += 1;
            }
            assert!(count > 0 && count <= 2);
            for cid in 0..count {
                log.admit(&s, cid).await.unwrap();
            }
            assert!(log.admit(&s, count + 20).await.is_err());
            assert!(log
                .begin(&s, count, "work", b"new")
                .await
                .unwrap_err()
                .contains("budget"));
            assert!(log
                .retire(unseen.clone())
                .await
                .unwrap_err()
                .contains("budget"));
            drop(log);
            let log = open();
            log.retire(s.clone()).await.unwrap();
            drop(log);
            let report = archive(dir.path(), "target", None, limits, || Ok(())).unwrap();
            assert_eq!(
                (
                    report.archived_slots,
                    report.active_facts,
                    report.released_facts
                ),
                (1, 0, count * 2 + 1)
            );
            let log = open();
            assert!(log.retired(&s));
            log.begin(&unseen, count, "work", b"new").await.unwrap();
            eprintln!(
                "TARGET_COMPLETION count_limited={count_limited} settled={} fresh=1",
                report.released_facts
            );
        }
    }

    #[tokio::test]
    async fn dispatch_requires_exact_retired_scope_and_all_matching_admissions() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path();
        let s = scope();
        let source = Arc::new(TargetJournal::open_dispatch("source", p, true).unwrap());
        let target = Arc::new(TargetJournal::open("target", p, true).unwrap());
        let cases = [
            "ok",
            "other-generation",
            "digest",
            "key",
            "target-intent",
            "missing",
            "open",
        ];
        let mut scopes = Vec::new();
        for (i, kind) in cases.iter().enumerate() {
            let mut key = s.clone();
            key.slot.sequence += i as u64;
            let mut proof = key.clone();
            if *kind == "other-generation" {
                proof.target.address.generation[0] ^= 1;
            }
            source.begin(&key, 7, "work", b"a").await.unwrap();
            target
                .begin(
                    &proof,
                    7,
                    if *kind == "key" { "other" } else { "work" },
                    if *kind == "digest" { b"b" } else { b"a" },
                )
                .await
                .unwrap();
            if *kind != "target-intent" {
                target.admit(&proof, 7).await.unwrap();
            }
            if *kind == "missing" {
                source.begin(&key, 8, "work", b"b").await.unwrap();
            }
            if *kind != "open" {
                target.retire(proof).await.unwrap();
            }
            scopes.push(key);
        }
        drop(source);
        assert!(archive_dispatch(p, "source", p, "target")
            .unwrap_err()
            .contains("lock"));
        drop(target);
        let limits = WalLimits::default();
        assert_eq!(
            archive(p, "source", Some((p, "target")), limits, || Err(
                "interrupted".into()
            ))
            .unwrap_err(),
            "interrupted"
        );
        assert!(!p
            .join(Side::Source.format().0)
            .join(super::super::super::receipt_archive::POINTER)
            .exists());
        let report = archive_dispatch(p, "source", p, "target").unwrap();
        assert_eq!(
            (
                report.archived_slots,
                report.released_facts,
                report.active_facts
            ),
            (1, 1, 7)
        );
        assert_eq!(archive_target(p, "target").unwrap().archived_slots, 6);
        assert_eq!(
            archive_dispatch(p, "source", p, "target")
                .unwrap()
                .archived_slots,
            0
        );
        let source = Arc::new(TargetJournal::open_dispatch("source", p, false).unwrap());
        assert!(source.begin(&s, 42, "work", b"late").await.is_err());
        drop(source);
        let open = scopes.last().unwrap();
        let target = Arc::new(TargetJournal::open("target", p, false).unwrap());
        assert!(target.retired(&s));
        assert!(!target.retired(&scopes[1]));
        target.retire(open.clone()).await.unwrap();
        drop(target);
        assert_eq!(archive_target(p, "target").unwrap().archived_slots, 1);
        assert_eq!(
            archive_dispatch(p, "source", p, "target")
                .unwrap()
                .archived_slots,
            1
        );
        assert_eq!(
            archive_dispatch(p, "source", p, "target")
                .unwrap()
                .active_facts,
            6
        );
        for key in scopes {
            assert!(inspect_dispatch(p, key.slot, key.target)
                .unwrap()
                .contains_key(&7));
        }
        for side in [Side::Target, Side::Source] {
            let root = p.join(side.format().0);
            assert!(Wal::open(&root)
                .err()
                .unwrap()
                .contains("invalid segment name"));
            let current = head(&root).unwrap().unwrap();
            let snapshot: Snapshot =
                serde_json::from_slice(&checked_bytes(&root, &current).unwrap()).unwrap();
            std::fs::write(
                snapshot
                    .previous
                    .unwrap()
                    .directory(&root)
                    .join("settled.json"),
                b"{}",
            )
            .unwrap();
            assert!(TargetJournal::open_for(side.owner(&s), p, false, side)
                .err()
                .unwrap()
                .contains("digest mismatch"));
        }
    }

    #[tokio::test]
    #[ignore = "requires the production archive CLI and a measurement directory"]
    async fn default_capacity_both_slot_journals_can_resume_after_proved_archival() {
        let tmp = tempfile::tempdir_in(std::env::var_os("PARROT_TEST_RECEIPT_BENCH_DIR").unwrap())
            .unwrap();
        let p = tmp.path();
        let done = scope();
        let mut pending = done.clone();
        pending.slot.sequence += 1;
        for side in [Side::Target, Side::Source] {
            let (dir, key, path) = side.format();
            let node = side.owner(&done);
            let wal = super::super::super::receipts::open_child(p, dir, true).unwrap();
            let mut seq = 0;
            let mut append = |s: &Scope, change: Change| {
                seq += 1;
                wal.append(WalRecord {
                    endpoint: node.into(),
                    sender: node.into(),
                    seq,
                    path: path.into(),
                    type_key: key.into(),
                    payload: serde_json::to_vec(&(s, change)).unwrap().into(),
                })
                .unwrap();
            };
            let begin = |cid: u64| Change::Begin {
                correlation: cid,
                type_key: "work".into(),
                payload_sha256: hex::encode(Sha256::digest(cid.to_le_bytes())),
            };
            for cid in 1..=49_999 {
                append(&done, begin(cid));
                if side == Side::Target {
                    append(&done, Change::Admit { correlation: cid });
                }
            }
            if side == Side::Target {
                append(&pending, begin(0));
                append(&pending, begin(1));
            } else {
                for cid in 0..50_001 {
                    append(&pending, begin(cid));
                }
            }
            assert_eq!(seq, 100_000);
            wal.sync().unwrap();
            drop(wal);
            let log = Arc::new(TargetJournal::open_for(node, p, false, side).unwrap());
            assert!(log
                .begin(&pending, 100_001, "work", b"new")
                .await
                .unwrap_err()
                .contains("budget"));
            if side == Side::Target {
                log.admit(&pending, 0).await.unwrap();
                log.retire(done.clone()).await.unwrap();
                assert!(log
                    .begin(&pending, 100_001, "work", b"still full")
                    .await
                    .unwrap_err()
                    .contains("budget"));
            }
        }
        let old_target = inspect_target(p, "target", done.slot, done.target.clone()).unwrap();
        let old_source =
            serde_json::to_value(inspect_dispatch(p, done.slot, done.target.clone()).unwrap())
                .unwrap();
        for side in [Side::Target, Side::Source] {
            let node = side.owner(&done);
            let mut cmd = std::process::Command::new(
                std::env::var_os("PARROT_TEST_RECEIPT_ARCHIVE_CLI").unwrap(),
            );
            cmd.arg(if side == Side::Target {
                "archive-mirror-target"
            } else {
                "archive-mirror-dispatch"
            })
            .arg("--directory")
            .arg(p)
            .args(["--node", node]);
            if side == Side::Source {
                cmd.arg("--target-directory")
                    .arg(p)
                    .args(["--target-node", "target"]);
            }
            let out = cmd.output().unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
            let (retained, released) = if side == Side::Target {
                (3, 99_999)
            } else {
                (50_001, 49_999)
            };
            assert_eq!(
                report,
                serde_json::json!({"archived_slots":1,"released_facts":released,"active_facts":retained})
            );
            let log = Arc::new(TargetJournal::open_for(node, p, false, side).unwrap());
            assert!(log.begin(&done, 100_001, "work", b"retired").await.is_err());
            assert!(log.begin(&pending, 0, "work", b"duplicate").await.is_err());
            log.begin(&pending, 100_001, "work", b"new").await.unwrap();
            drop(log);
            assert!(inspect_scope(p, side, pending.clone())
                .unwrap()
                .deliveries
                .contains_key(&100_001));
            eprintln!("SLOT_CAPACITY {node} {report} retired_rejected=1 pending_duplicate_rejected=1 appended=1");
        }
        assert!(inspect_target(p, "target", done.slot, done.target.clone()).unwrap() == old_target);
        let active = inspect_target(p, "target", pending.slot, pending.target).unwrap();
        assert!(active.deliveries[&0].admitted);
        assert!(!active.deliveries[&1].admitted);
        assert_eq!(
            serde_json::to_value(inspect_dispatch(p, done.slot, done.target).unwrap()).unwrap(),
            old_source
        );
    }
}
