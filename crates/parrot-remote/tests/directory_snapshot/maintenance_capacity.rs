// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_remote::raft::RaftStorageError;
use parrot_remote::roles::directory::DurableDirectoryError;

fn capacity(result: Result<(), DurableDirectoryError>) -> bool {
    match result {
        Ok(()) => false,
        Err(DurableDirectoryError::Storage(RaftStorageError::Capacity)) => true,
        Err(error) => panic!("unexpected proposal failure: {error}"),
    }
}

fn fill_journal(mut submit: impl FnMut(&DirCmd) -> Result<(), DurableDirectoryError>) {
    for (count, width) in [(240, 4096), (16, 4096), (1, 4096), (1, 256), (1, 16)] {
        let padding = DirCmd::Upsert {
            node: "pad".into(),
            endpoints: vec!["x".repeat(width); count],
        };
        while !capacity(submit(&padding)) {}
    }
    let smallest = DirCmd::Remove { node: "a".into() };
    while !capacity(submit(&smallest)) {}
}

#[test]
fn full_manual_journal_has_room_to_retire_and_reopen_without_file_removal() {
    let data = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new());
    let mut node = DurableDirectory::open_with_automatic_snapshots(
        data.path(),
        "reserve",
        "a",
        vec![],
        clock.clone(),
        false,
    )
    .unwrap();
    clock.advance(1400);
    node.tick().unwrap();
    let client = "a".repeat(1024);
    let through = "9".repeat(128);
    let initial = put("kept", "one");
    let first = node.submit_request(&client, "1", &initial).unwrap();
    assert!(matches!(first, DirectoryRequestStatus::Applied { .. }));
    fill_journal(|command| node.propose(command).map(drop));
    let full = node.applied_index();
    assert_eq!(node.snapshot_index(), 0);
    assert_eq!(
        node.request_status(&client, "1", directory_command_digest(&initial).unwrap())
            .unwrap(),
        first
    );
    assert_eq!(
        node.retire_requests_through(&client, &through).unwrap(),
        DirectoryRequestStatus::Retired
    );
    assert_eq!(
        node.snapshot_index(),
        0,
        "manual policy persists until explicit compaction"
    );
    assert_eq!(node.compact().unwrap(), full + 1);
    drop(node);
    let mut node =
        DurableDirectory::open(data.path(), "reserve", "a", vec![], clock.clone()).unwrap();
    clock.advance(1400);
    node.tick().unwrap();
    assert_eq!(
        node.submit_request(&client, "1", &initial).unwrap(),
        DirectoryRequestStatus::Retired
    );
    assert!(matches!(
        node.submit_request(&client, "A", &put("kept", "two"))
            .unwrap(),
        DirectoryRequestStatus::Applied { .. }
    ));
    assert_eq!(
        node.query_local(&query("kept")).unwrap().unwrap().endpoints,
        ["two"]
    );
    eprintln!(
        "MANUAL_RESERVE full={full} retired={} reopened_write=true",
        full + 1
    );
}

#[test]
fn recoverable_legacy_journal_at_the_hard_limit_upgrades_in_place() {
    let data = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new());
    let mut legacy = parrot_remote::raft::DurableRaft::open(
        data.path(),
        "directory-v1:reserve",
        "a",
        vec![],
        clock.clone(),
    )
    .unwrap();
    clock.advance(1400);
    legacy.tick().unwrap();
    legacy
        .propose(put("kept", "original").encode().unwrap())
        .unwrap();
    let mut last = 1;
    fill_journal(|cmd| {
        last = legacy.propose(cmd.encode()?)?;
        legacy.committed()?;
        Ok(())
    });
    assert_eq!(legacy.snapshot_index(), 0);
    drop(legacy);
    let mut node =
        DurableDirectory::open(data.path(), "reserve", "a", vec![], clock.clone()).unwrap();
    assert_eq!(node.applied_index(), last);
    assert_eq!(node.snapshot_index(), last);
    assert_eq!(
        node.query_local(&query("kept")).unwrap().unwrap().endpoints,
        ["original"]
    );
    clock.advance(1400);
    node.tick().unwrap();
    assert_eq!(
        node.retire_requests_through("writer", "9").unwrap(),
        DirectoryRequestStatus::Retired
    );
    assert!(
        matches!(node.submit_request("writer","A",&put("kept","new")).unwrap(),DirectoryRequestStatus::Applied{revision,..} if revision==last+1)
    );
    assert_eq!(
        node.query_local(&query("kept")).unwrap().unwrap().endpoints,
        ["new"]
    );
    eprintln!("LEGACY_RESERVE full={last} compacted_in_place=true continued=true");
}

#[test]
fn automatic_retirement_reclaims_live_capacity_for_the_rejected_write() {
    let data = tempfile::tempdir().unwrap();
    let (clock, mut node) = single(data.path());
    let resource = "storage";
    let claim = OwnershipCommand::Claim {
        resource: resource.into(),
        expected: None,
    };
    let original = node.submit_ownership("owner", "0000", &claim).unwrap();
    let (generation, _) = applied(&original);
    let mut expected_revision = None;
    for i in 1u32..=384 {
        let write = OwnershipCommand::WriteValue {
            resource: resource.into(),
            generation,
            expected_revision,
            value: i.to_le_bytes().repeat(1024),
        };
        let result = node
            .submit_ownership("owner", &format!("{i:04}"), &write)
            .unwrap();
        let (_, OwnershipOutcome::ValueChanged { value, .. }) = applied(&result) else {
            panic!("{result:?}");
        };
        expected_revision = Some(value.revision);
    }
    let large = |i| DirCmd::Upsert {
        node: format!("node-{i}"),
        endpoints: vec!["x".repeat(4096); 240],
    };
    let mut i = 0;
    let rejected = loop {
        assert!(i < 20, "live data must exhaust the hard budget");
        let command = large(i);
        if capacity(
            node.submit_request("registrar", &format!("id-{i}"), &command)
                .map(drop),
        ) {
            break command;
        }
        i += 1;
    };
    let id = format!("id-{i}");
    assert_eq!(
        node.request_status(
            "registrar",
            &id,
            directory_command_digest(&rejected).unwrap()
        )
        .unwrap(),
        DirectoryRequestStatus::Unknown
    );
    let before = node.snapshot_index();
    assert_eq!(
        node.retire_ownership_through("owner", "0384").unwrap(),
        OwnershipStatus::Retired
    );
    let after = node.snapshot_index();
    assert!(after > before);
    assert_eq!(after, node.applied_index());
    let written = node.submit_request("registrar", &id, &rejected).unwrap();
    assert!(matches!(written, DirectoryRequestStatus::Applied { .. }));
    drop(node);
    let mut node = open(data.path(), &clock);
    clock.advance(1400);
    node.tick().unwrap();
    assert_eq!(
        node.submit_request("registrar", &id, &rejected).unwrap(),
        written
    );
    assert_eq!(
        node.submit_ownership("owner", "0000", &claim).unwrap(),
        OwnershipStatus::Retired
    );
    let read = OwnershipCommand::ReadValue {
        resource: resource.into(),
    };
    let observed = node.submit_ownership("reader", "check", &read).unwrap();
    assert!(
        matches!(observed,OwnershipStatus::Applied{outcome:OwnershipOutcome::ValueObserved{ownership:Some(record),value:Some(value)},..}
        if record.generation==generation && Some(value.revision)==expected_revision && value.value.as_ref()==384u32.to_le_bytes().repeat(1024))
    );
    eprintln!("AUTO_RESERVE accepted={i} before={before} after={after} recovered_retry=true");
}

#[test]
fn full_entry_budget_leaves_a_new_leader_room_for_read_barrier_and_retirement() {
    use parrot_remote::raft::LogEntry;
    let data = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new());
    let mut node = DurableDirectory::open_with_automatic_snapshots(
        data.path(),
        "reserve",
        "a",
        vec!["b".into()],
        clock.clone(),
        false,
    )
    .unwrap();
    let small = DirCmd::Remove { node: "a".into() };
    let bytes = small.encode().unwrap();
    let full = 65_534;
    node.step(
        "b".into(),
        RaftRpc::AppendEntries {
            leader: "b".into(),
            term: 1,
            prev_log_index: 0,
            prev_log_term: 0,
            entries: (1..=full)
                .map(|index| LogEntry {
                    index,
                    term: 1,
                    cmd: bytes.clone(),
                })
                .collect(),
            leader_commit: full,
        },
    )
    .unwrap();
    assert_eq!(node.applied_index(), full);
    clock.advance(1400);
    node.tick().unwrap();
    let term = node.current_term();
    node.step(
        "b".into(),
        RaftRpc::RequestVoteResp {
            term,
            vote_granted: true,
        },
    )
    .unwrap();
    assert_eq!(node.role(), Role::Leader);
    assert!(capacity(node.propose(&small).map(drop)));
    let _read = node.begin_linear_read(&query("a")).unwrap();
    let pending = node.retire_requests_through("client", "through").unwrap();
    assert_eq!(
        pending,
        DirectoryRequestStatus::Pending {
            index: 65_536,
            term
        }
    );
    let sent = node.outbox().unwrap();
    assert!(sent.iter().any(|(_,rpc)| matches!(rpc,RaftRpc::AppendEntries{entries,..} if entries.last().is_some_and(|e|e.index==65_536))));
    node.step(
        "b".into(),
        RaftRpc::AppendEntriesResp {
            term,
            success: true,
            match_index: 65_536,
        },
    )
    .unwrap();
    assert_eq!(node.applied_index(), 65_536);
    assert_eq!(
        node.retire_requests_through("client", "through").unwrap(),
        DirectoryRequestStatus::Retired
    );
    node.compact().unwrap();
    assert_eq!(node.state_local().unwrap().version, full);
    eprintln!("ENTRY_RESERVE ordinary={full} barrier=65535 retirement=65536");
}
