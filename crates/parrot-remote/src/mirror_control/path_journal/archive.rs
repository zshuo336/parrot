// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use crate::durable::WalLimits;
use std::{
    fs,
    io::{Read, Write},
    path::PathBuf,
};

// Older WAL readers reject a noncanonical name starting with "seg-".
const POINTER: &str = "seg-path-archive.current";
const REQUIRED: &str = "seg-path-archive.required";
const SNAPSHOT: &str = "settled.json";
const MAX_SNAPSHOT: usize = 256 * 1024 * 1024;

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Head {
    generation: Uuid,
    height: u64,
    sha256: [u8; 32],
}
impl Head {
    fn directory(&self, root: &Path) -> PathBuf {
        root.join(format!("generation-{}", self.generation))
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    node: String,
    previous: Option<Head>,
    retained_facts: usize,
    groups: Histories,
}
fn error(e: impl std::fmt::Display) -> String {
    e.to_string()
}
fn read(path: &Path, max: usize) -> Result<Vec<u8>, String> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path).map_err(error)?;
    let meta = file.metadata().map_err(error)?;
    if !meta.is_file() || meta.len() > max as u64 {
        return Err("invalid mirror archive file or size".into());
    }
    let mut bytes = Vec::new();
    file.take(max as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(error)?;
    if bytes.len() > max {
        return Err("mirror archive file exceeds limit".into());
    }
    Ok(bytes)
}
fn head(root: &Path) -> Result<Option<Head>, String> {
    let path = root.join(POINTER);
    match fs::symlink_metadata(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            match fs::symlink_metadata(root.join(REQUIRED)) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                _ => Err("missing active mirror archive pointer".into()),
            }
        }
        Ok(_) => serde_json::from_slice(&read(&path, 512)?)
            .map(Some)
            .map_err(error),
        Err(e) => Err(error(e)),
    }
}
fn directory(root: &Path, h: &Head) -> Result<PathBuf, String> {
    let dir = h.directory(root);
    if !fs::symlink_metadata(&dir).map_err(error)?.is_dir() {
        return Err("invalid mirror archive directory".into());
    }
    Ok(dir)
}
pub(super) fn active(root: &Path) -> Result<PathBuf, String> {
    let Some(h) = head(root)? else {
        return Ok(root.into());
    };
    let dir = directory(root, &h)?;
    if !fs::symlink_metadata(dir.join("seg-00000001.log"))
        .map_err(error)?
        .is_file()
    {
        return Err("missing active mirror segment".into());
    }
    Ok(dir)
}
fn snapshot(root: &Path, node: &str, h: &Head) -> Result<Snapshot, String> {
    let bytes = read(&directory(root, h)?.join(SNAPSHOT), MAX_SNAPSHOT)?;
    if <[u8; 32]>::from(Sha256::digest(&bytes)) != h.sha256 {
        return Err("mirror archive digest mismatch".into());
    }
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
    let mut next = head(&root)?;
    let mut required = None;
    while let Some(h) = next {
        let s = snapshot(&root, node, &h)?;
        required.get_or_insert(s.retained_facts);
        next = s.previous;
        apply(s.groups)?;
    }
    Ok(required.unwrap_or(0))
}
fn sync(dir: &Path) -> Result<(), String> {
    fs::File::open(dir)
        .and_then(|f| f.sync_all())
        .map_err(error)
}
fn publish(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path.parent().ok_or("missing mirror archive parent")?;
    let mut file = tempfile::NamedTempFile::new_in(parent).map_err(error)?;
    file.write_all(bytes)
        .and_then(|_| file.as_file().sync_all())
        .map_err(error)?;
    file.persist(path).map_err(error)?;
    sync(parent)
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
    let wal = Wal::open_selected(&root, segment_max, limits, active)?;
    let (all, usage) = PathJournal::checked(parent, node, &wal, |_| Ok(()))?;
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
    let generation = Uuid::new_v4();
    let staged = tempfile::Builder::new()
        .prefix(".mirror-archive-")
        .tempdir_in(&root)
        .map_err(error)?;
    let next = Wal::open_with_limits(staged.path(), segment_max, limits)?;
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
    let next = Wal::open_with_limits(staged.path(), segment_max, limits)?;
    let (restored, active_usage) = PathJournal::replay(node, &next)?;
    if restored != pending || active_usage.facts as u64 != sequence {
        return Err("active mirror copy differs".into());
    }
    drop(next);
    let height = previous
        .as_ref()
        .map_or(0, |p| p.height)
        .checked_add(1)
        .ok_or("mirror archive height exhausted")?;
    let s = Snapshot {
        node: node.into(),
        previous,
        retained_facts: active_usage.facts,
        groups: settled,
    };
    let bytes = serde_json::to_vec(&s).map_err(error)?;
    if bytes.len() > MAX_SNAPSHOT {
        return Err("mirror archive snapshot exceeds limit".into());
    }
    publish(&staged.path().join(SNAPSHOT), &bytes)?;
    let h = Head {
        generation,
        height,
        sha256: Sha256::digest(&bytes).into(),
    };
    let dest = h.directory(&root);
    // Publish the complete generation before atomically selecting it. If the
    // switch is interrupted an orphan generation cannot become authoritative.
    fs::rename(staged.path(), &dest).map_err(error)?;
    sync(&root)?;
    if snapshot(&root, node, &h)?.groups != s.groups {
        return Err("settled mirror copy differs".into());
    }
    before_switch()?;
    publish(&root.join(POINTER), &serde_json::to_vec(&h).map_err(error)?)?;
    publish(&root.join(REQUIRED), b"mirror-path-archive-v1")?;
    Ok(ArchiveReport {
        archived_groups,
        released_facts: usage.facts - active_usage.facts,
        active_facts: active_usage.facts,
    })
}

#[cfg(test)]
mod tests {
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
            if batch.len() == PAGE_FACTS || seq == 100_000 {
                for packed in pack_segment(std::mem::take(&mut batch)).unwrap() {
                    wal.append(packed).unwrap();
                }
            }
        };
        for cid in 1..=49_999 {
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
        assert!(stream
            .dispatch(1, "work", b"new")
            .await
            .unwrap_err()
            .contains("logical count budget"));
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
        assert_eq!(report["released_facts"], 99_999);
        assert_eq!(report["active_facts"], 1);
        let stream = open();
        stream.dispatch(1, "work", b"new").await.unwrap();
        let new = stream.id;
        drop(stream);
        let mut after = inspect_path(parent, &scope()).unwrap();
        assert_eq!(after.remove(&new).unwrap().deliveries.len(), 1);
        assert!(after == before);
        assert_eq!(after[&settled].deliveries.len(), 49_999);
        assert!(!after[&pending].deliveries[&7].admitted);
        eprintln!(
            "DEFAULT_CAPACITY {report} settled_deliveries=49999 pending_deliveries=1 appended=1"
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
        let (_, usage) = PathJournal::checked(parent, "source", &wal, |_| Ok(())).unwrap();
        let target = Arc::new(
            super::super::super::path_target::Journal::open("source", parent, true).unwrap(),
        );
        let journal = Arc::new(PathJournal {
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
