// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use crate::raft::{LogEntry, ManualClock, RaftSnapshot};

fn replicate_checkpoint_and_suffix(snapshot: &RaftSnapshot, suffix: &[LogEntry], client: &str) {
    let path = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new());
    let open = || {
        DurableDirectory::open_with_automatic_snapshots(
            path.path(),
            "m",
            "b",
            vec!["a".into()],
            clock.clone(),
            false,
        )
        .unwrap()
    };
    let mut follower = open();
    let mut hash = Sha256::new();
    hash.update(b"parrot:raft:snapshot#v1");
    hash.update(snapshot.index.to_le_bytes());
    hash.update(snapshot.term.to_le_bytes());
    hash.update(&snapshot.data);
    let digest = hash.finalize().into();
    let term = suffix[0].term;
    for (i, chunk) in snapshot.data.chunks(65536).enumerate() {
        follower
            .step(
                "a".into(),
                RaftRpc::InstallSnapshot {
                    term,
                    leader: "a".into(),
                    index: snapshot.index,
                    snapshot_term: snapshot.term,
                    digest,
                    offset: (i * 65536) as u64,
                    total: snapshot.data.len() as u64,
                    data: chunk.to_vec(),
                },
            )
            .unwrap();
    }
    assert_eq!(follower.applied_index(), snapshot.index);
    let append = |prev_log_index, prev_log_term, entries, leader_commit| RaftRpc::AppendEntries {
        term,
        leader: "a".into(),
        prev_log_index,
        prev_log_term,
        entries,
        leader_commit,
    };
    follower
        .step(
            "a".into(),
            append(
                snapshot.index,
                snapshot.term,
                suffix.to_vec(),
                snapshot.index,
            ),
        )
        .unwrap();
    drop(follower);
    let mut follower = open();
    let cmd = DirCmd::Remove {
        node: "absent".into(),
    };
    let digest = super::super::directory_command_digest(&cmd).unwrap();
    assert!(matches!(
        follower.request_status(client, "0002", digest).unwrap(),
        DirectoryRequestStatus::Applied { .. }
    ));
    let last = suffix.last().unwrap();
    let ordinary = DirCmd::Upsert {
        node: "overflow".into(),
        endpoints: vec!["v".repeat(1024)],
    };
    let entry = LogEntry {
        index: last.index + 1,
        term,
        cmd: ordinary.encode().unwrap(),
    };
    assert!(matches!(
        follower.step(
            "a".into(),
            append(last.index, last.term, vec![entry], last.index)
        ),
        Err(DurableDirectoryError::Storage(RaftStorageError::Capacity))
    ));
    assert!(!follower.is_closed());
    follower
        .step(
            "a".into(),
            append(last.index, last.term, vec![], last.index),
        )
        .unwrap();
    assert_eq!(
        follower.request_status(client, "0002", digest).unwrap(),
        DirectoryRequestStatus::Retired
    );
    assert_eq!(follower.compact().unwrap(), last.index);
    drop(follower);
    assert_eq!(
        open().request_status(client, "0002", digest).unwrap(),
        DirectoryRequestStatus::Retired
    );
}

#[test]
fn full_legacy_checkpoint_retires_through_restart_without_losing_business_or_other_receipts() {
    let data = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new());
    let open = || {
        DurableDirectory::open_with_automatic_snapshots(
            data.path(),
            "m",
            "a",
            vec![],
            clock.clone(),
            false,
        )
        .unwrap()
    };
    let mut host = open();
    clock.advance(1400);
    host.tick().unwrap();
    let client = "c".repeat(1024);
    let remove = DirCmd::Remove {
        node: "absent".into(),
    };
    let preserved = host.submit_request("other", "kept", &remove).unwrap();
    for id in 0..512 {
        host.submit_request(&client, &format!("{id:04}"), &remove)
            .unwrap();
    }
    for i in 0..16 {
        host.propose(&DirCmd::Upsert {
            node: format!("node-{i}"),
            endpoints: vec!["x".repeat(4096); 240],
        })
        .unwrap();
    }
    let mut tail = DirCmd::Upsert {
        node: "tail".into(),
        endpoints: vec![],
    };
    let index = host.applied + 1;
    let term = host.current_term();
    let image = |sm: &DirectorySm, host: &DurableDirectory| {
        checkpoint::encode(
            index,
            term,
            sm,
            &host.requests,
            &host.ownership,
            &host.floors,
        )
        .unwrap()
    };
    let mut sizing = host.state_local().unwrap().clone();
    sizing.apply_validated(tail.clone());
    let room = checkpoint::MAX_BYTES - 128 - image(&sizing, &host).len();
    let DirCmd::Upsert { endpoints, .. } = &mut tail else {
        unreachable!()
    };
    *endpoints = vec!["p".repeat(4096); room / 4099];
    if room % 4099 > 3 {
        endpoints.push("p".repeat(room % 4099 - 3));
    }
    host.propose(&tail).unwrap();
    let original = host.state_local().unwrap().clone();
    let bytes = image(&original, &host);
    assert!(bytes.len().abs_diff(checkpoint::MAX_BYTES - 128) < 8);
    // The pre-reserve Directory used the public Raft checkpoint writer here.
    // Every row and receipt above came through the real state machine.
    host.raft.compact(index, bytes).unwrap();
    drop(host);
    let mut host = open();
    assert_eq!(host.applied_index(), host.snapshot_index());
    assert_eq!(host.state_local().unwrap(), &original);
    clock.advance(1400);
    host.tick().unwrap();
    assert!(matches!(
        host.propose(&remove),
        Err(DurableDirectoryError::Storage(RaftStorageError::Capacity))
    ));
    let query = DirQuery::Resolve {
        prefix_or_node: "tail".into(),
    };
    let mut read = host.begin_linear_read(&query).unwrap();
    assert_eq!(
        host.poll_linear_read(&mut read).unwrap().unwrap().entry,
        original.nodes.get("tail").cloned()
    );
    let through = "9".repeat(128);
    assert_eq!(
        host.retire_requests_through(&client, "0001").unwrap(),
        DirectoryRequestStatus::Retired
    );
    let partial = host
        .compact()
        .expect("publish a shrinking checkpoint before 4 KiB is free");
    assert!(partial > index);
    assert!(matches!(
        host.propose(&remove),
        Err(DurableDirectoryError::Storage(RaftStorageError::Capacity))
    ));
    assert_eq!(
        host.retire_requests_through(&client, &through).unwrap(),
        DirectoryRequestStatus::Retired
    );
    assert_eq!(host.snapshot_index(), partial);
    // A large retired-client name charges real bytes. Repeated retirements
    // cannot grow an unbounded maintenance journal.
    let mut extra = 0;
    for letter in ['d', 'e', 'f', 'g', 'h'] {
        match host.retire_requests_through(&letter.to_string().repeat(1024), &through) {
            Ok(DirectoryRequestStatus::Retired) => extra += 1,
            Err(DurableDirectoryError::Storage(RaftStorageError::Capacity)) => break,
            result => panic!("unexpected retirement: {result:?}"),
        }
    }
    assert!(
        (1..=3).contains(&extra),
        "additional committed retirements: {extra}"
    );
    replicate_checkpoint_and_suffix(host.raft.snapshot().unwrap(), host.raft.log(), &client);
    drop(host);
    let before = std::fs::read(data.path().join("raft.state")).unwrap();
    assert!(matches!(
        DurableRaft::open(data.path(), "directory-v1:m", "a", vec![], clock.clone()),
        Err(RaftStorageError::Capacity)
    ));
    assert_eq!(
        std::fs::read(data.path().join("raft.state")).unwrap(),
        before
    );
    let mut host = open();
    assert_eq!(host.state_local().unwrap(), &original);
    assert_eq!(
        host.submit_request(&client, "0000", &remove).unwrap(),
        DirectoryRequestStatus::Retired
    );
    assert_eq!(
        host.submit_request("other", "kept", &remove).unwrap(),
        preserved
    );
    let recovered = host.applied_index();
    assert_eq!(host.compact().unwrap(), recovered);
    drop(host);
    let mut host = open();
    clock.advance(1400);
    host.tick().unwrap();
    let update = DirCmd::Upsert {
        node: "after".into(),
        endpoints: vec!["new".into()],
    };
    assert!(matches!(
        host.submit_request(&client, "A", &update).unwrap(),
        DirectoryRequestStatus::Applied { .. }
    ));
    assert_eq!(
        host.state_local().unwrap().nodes["after"].endpoints,
        ["new"]
    );
    eprintln!("LEGACY_FULL snapshot={index} recovered={recovered} prior_receipts=513 extra_retirements={extra} resumed=true");
}
