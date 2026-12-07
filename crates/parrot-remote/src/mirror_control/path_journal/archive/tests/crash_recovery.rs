// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use std::{
    os::unix::process::ExitStatusExt,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

const CHILD_ROOT: &str = "PARROT_TEST_MIRROR_ARCHIVE_CRASH_ROOT";
const CHILD_PHASE: &str = "PARROT_TEST_MIRROR_ARCHIVE_CRASH_PHASE";

fn park(parent: &Path) -> ! {
    fs::write(parent.join("ready"), b"1").unwrap();
    std::thread::sleep(Duration::from_secs(30));
    panic!("parent did not terminate archive writer");
}

fn kill_writer(parent: &Path, phase: &str) {
    let case = concat!(module_path!(), "::interrupt_archive_publication_and_reopen");
    let case = case.split_once("::").unwrap().1;
    let ready = parent.join("ready");
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", case, "--nocapture"])
        .env(CHILD_ROOT, parent)
        .env(CHILD_PHASE, phase)
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(12);
    while !ready.exists() {
        assert!(child.try_wait().unwrap().is_none(), "child exited early");
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("archive writer missed phase {phase}");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    if phase == "before" {
        // Another opener must not clean a writer's live staging or pending pointer.
        let err = inspect_path(parent, &scope()).err().unwrap();
        assert!(err.contains("wal writer lock"), "{err}");
    }
    child.kill().unwrap();
    assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGKILL));
    fs::remove_file(ready).unwrap();
}

fn add_settled(parent: &Path) {
    let wal = PathJournal::open_wal(parent, true).unwrap();
    let id = Uuid::new_v4();
    for r in [
        row(id, 1, dispatch()),
        row(id, 2, admission()),
        row(id, 3, Fact::Drained),
    ] {
        wal.append(r).unwrap();
    }
    wal.sync().unwrap();
}

fn generation_count(root: &Path) -> usize {
    fs::read_dir(root)
        .unwrap()
        .map(Result::unwrap)
        .filter(|e| e.file_name().to_string_lossy().starts_with("generation-"))
        .count()
}

#[test]
fn interrupt_archive_publication_and_reopen() {
    if let Some(parent) = std::env::var_os(CHILD_ROOT) {
        let parent = Path::new(&parent);
        let root = parent.join("mirror-path-v1");
        if std::env::var(CHILD_PHASE).unwrap() == "before" {
            archive(
                parent,
                "source",
                64 * 1024 * 1024,
                Default::default(),
                || park(parent),
            )
            .unwrap();
        } else {
            // Stop after the pointer commit but before a required marker is available.
            let result = archive(
                parent,
                "source",
                64 * 1024 * 1024,
                Default::default(),
                || fs::create_dir(root.join(REQUIRED)).map_err(error),
            );
            assert!(result.is_err());
            assert!(head(&root).unwrap().is_some());
            fs::remove_dir(root.join(REQUIRED)).unwrap();
            park(parent);
        }
        unreachable!();
    }
    let tmp = tempfile::tempdir().unwrap();
    let parent = tmp.path();
    let root = parent.join("mirror-path-v1");
    let inspect = || serde_json::to_value(inspect_path(parent, &scope()).unwrap()).unwrap();
    add_settled(parent);
    let one = inspect();
    for _ in 0..2 {
        kill_writer(parent, "before");
        assert_eq!(generation_count(&root), 1);
        assert_eq!(inspect(), one);
        assert_eq!(
            generation_count(&root),
            0,
            "unpublished generation survived reopen"
        );
    }
    kill_writer(parent, "after");
    assert_eq!(inspect(), one);
    assert_eq!(
        fs::read(root.join(REQUIRED)).unwrap(),
        b"mirror-path-archive-v1"
    );
    let first = head(&root).unwrap().unwrap();

    add_settled(parent);
    let two = inspect();
    assert_ne!(two, one);
    kill_writer(parent, "before");
    assert_eq!(inspect(), two);
    assert_eq!(generation_count(&root), 1);
    assert!(first.directory(&root).is_dir());
    assert_eq!(
        archive_settled(parent, "source").unwrap().archived_groups,
        1
    );
    assert_eq!(inspect(), two);
    assert_eq!(generation_count(&root), 2);
}

#[test]
fn recovery_preserves_committed_ancestors_and_requires_valid_history() {
    let tmp = tempfile::tempdir().unwrap();
    let parent = tmp.path();
    let root = parent.join("mirror-path-v1");
    add_settled(parent);
    archive_settled(parent, "source").unwrap();
    let ancestor = head(&root).unwrap().unwrap();
    add_settled(parent);
    archive_settled(parent, "source").unwrap();
    let current = head(&root).unwrap().unwrap();
    let active_snapshot = current.directory(&root).join(SNAPSHOT);
    let saved = fs::read(&active_snapshot).unwrap();
    let expected = serde_json::to_value(inspect_path(parent, &scope()).unwrap()).unwrap();

    // Reconstruct the previous writer's anonymous pending pointer and an
    // unpublished directory alongside two committed generations.
    let mut orphan = current.clone();
    orphan.generation = Uuid::new_v4();
    let orphan_dir = orphan.directory(&root);
    fs::create_dir(&orphan_dir).unwrap();
    fs::write(orphan_dir.join(SNAPSHOT), &saved).unwrap();
    let legacy_pointer = root.join(".tmpA8bc10");
    fs::write(&legacy_pointer, serde_json::to_vec(&orphan).unwrap()).unwrap();
    let stale = root.join(".mirror-archive-next-ab12CD");
    fs::write(&stale, serde_json::to_vec(&ancestor).unwrap()).unwrap();
    let unrelated = root.join(".tmpABC987");
    fs::write(&unrelated, b"unrelated").unwrap();
    let foreign_dir = root.join(format!("generation-{}", Uuid::new_v4()));
    fs::create_dir(&foreign_dir).unwrap();

    fs::write(&active_snapshot, b"broken").unwrap();
    assert!(inspect_path(parent, &scope()).is_err());
    assert!(legacy_pointer.exists() && stale.exists() && orphan_dir.exists());
    fs::write(active_snapshot, saved).unwrap();
    let interrupted = root.join(format!(".mirror-archive-discard-{}", Uuid::new_v4()));
    fs::create_dir(&interrupted).unwrap();
    fs::write(interrupted.join("partial"), b"left").unwrap();
    let stage = root.join(".mirror-archive-AbCd09");
    fs::create_dir(&stage).unwrap();
    for _ in 0..2 {
        assert_eq!(
            serde_json::to_value(inspect_path(parent, &scope()).unwrap()).unwrap(),
            expected
        );
        assert!(!legacy_pointer.exists() && !stale.exists() && !orphan_dir.exists());
        assert!(!stage.exists() && !interrupted.exists());
        assert!(ancestor.directory(&root).is_dir() && current.directory(&root).is_dir());
        assert!(foreign_dir.is_dir());
        assert_eq!(fs::read(&unrelated).unwrap(), b"unrelated");
    }
}
