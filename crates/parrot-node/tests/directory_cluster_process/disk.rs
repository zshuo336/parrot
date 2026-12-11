// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_remote::roles::directory::directory_command_digest;
use std::{io::Write, path::PathBuf};

#[cfg(all(target_env = "gnu", not(target_feature = "crt-static")))]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fsync_eio_fences_leader_and_recovers_original_disk() {
    exercise_failover(LeaderFailure::Sync).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires dedicated 2 MiB tmpfs mounts at /parrot-disk-{0,1,2}"]
async fn enospc_fences_leader_and_recovers_original_disk() {
    exercise_failover(LeaderFailure::Full).await;
}

pub(super) fn small_mount(index: usize) -> PathBuf {
    let path = format!("/parrot-disk-{index}");
    let mounts = std::fs::read_to_string("/proc/self/mountinfo").unwrap();
    assert!(
        mounts.lines().any(|line| {
            let Some((mount, fs)) = line.split_once(" - ") else {
                return false;
            };
            mount.split_whitespace().nth(4) == Some(path.as_str())
                && fs.split_whitespace().next() == Some("tmpfs")
                && fs
                    .split_whitespace()
                    .nth(2)
                    .is_some_and(|flags| flags.split(',').any(|flag| flag == "size=2048k"))
        }),
        "expected a dedicated 2 MiB tmpfs at {path}"
    );
    path.into()
}

pub(super) fn fill(dir: &Path) {
    let mut file = std::fs::File::create_new(dir.join("filler")).unwrap();
    for _ in 0..=512 {
        if let Err(error) = file.write_all(&[0; 4096]) {
            assert_eq!(error.raw_os_error(), Some(libc::ENOSPC));
            return;
        }
    }
    panic!("filler exceeded the dedicated mount quota");
}

#[cfg(all(target_env = "gnu", not(target_feature = "crt-static")))]
pub(super) fn build_sync_fault(root: &Path) -> PathBuf {
    let library = root.join("sync-fault.so");
    let status = std::process::Command::new("cc")
        .args(["-shared", "-fPIC", "-D_GNU_SOURCE", "-Wall", "-Werror"])
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../parrot-remote/tests/fixtures/raft-journal-fault.c"
        ))
        .args(["-ldl", "-o"])
        .arg(&library)
        .status()
        .unwrap();
    assert!(status.success());
    library
}

pub(super) async fn retry(
    client: &DirectoryClient,
    routes: &[NodeAddr],
    command: &DirCmd,
    timeout: Duration,
) {
    let query = DirQuery::Resolve {
        prefix_or_node: "disk-retry".into(),
    };
    let (leader, before) = tokio::time::timeout(timeout, async {
        'found: loop {
            for route in routes {
                if let Ok(read) = client
                    .query_linearizable(route, &query, Duration::from_millis(600))
                    .await
                {
                    break 'found (route, read);
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("recovered cluster needs a leader");
    assert!(
        before.entry.is_none(),
        "the failed local write escaped before a majority commit"
    );
    let proof = client
        .submit_and_wait(leader, "uncertain", command, timeout)
        .await
        .unwrap();
    assert!(
        matches!(proof, DirectoryRequestStatus::Applied { revision: 1, .. }),
        "{proof:?}"
    );
    let digest = directory_command_digest(command).unwrap();
    for route in routes {
        tokio::time::timeout(timeout, async {
            while client
                .status(route, "uncertain", digest, Duration::from_secs(1))
                .await
                .unwrap()
                != proof
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("original disk must apply the exact retry receipt");
    }
    let next = DirCmd::Upsert {
        node: "disk-retry".into(),
        endpoints: vec!["after-recovery".into()],
    };
    let next_proof = client
        .submit_and_wait(leader, "next", &next, timeout)
        .await
        .unwrap();
    assert!(
        matches!(
            next_proof,
            DirectoryRequestStatus::Applied { revision: 2, .. }
        ),
        "{next_proof:?}"
    );
    assert_eq!(
        client
            .submit(leader, "uncertain", command, timeout)
            .await
            .unwrap(),
        proof
    );
    let read = client
        .query_linearizable(leader, &query, timeout)
        .await
        .unwrap();
    assert!(
        matches!(next_proof, DirectoryRequestStatus::Applied { index, .. } if read.applied_index >= read.barrier_index && read.barrier_index >= index)
    );
    let entry = read.entry.unwrap();
    assert_eq!(entry.version, 2);
    assert_eq!(entry.endpoints, ["after-recovery"]);
    eprintln!(
        "retry={proof:?} next={next_proof:?} read_term={} barrier={} applied={}",
        read.term, read.barrier_index, read.applied_index
    );
}
