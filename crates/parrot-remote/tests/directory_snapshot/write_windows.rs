// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_remote::roles::directory::ownership::OwnershipRejection;

fn claim(resource: &str) -> OwnershipCommand {
    OwnershipCommand::Claim {
        resource: resource.into(),
        expected: None,
    }
}
fn write(
    resource: &str,
    generation: u64,
    expected_revision: Option<u64>,
    byte: u8,
) -> OwnershipCommand {
    OwnershipCommand::WriteValue {
        resource: resource.into(),
        generation,
        expected_revision,
        value: vec![byte; 4096],
    }
}

#[test]
fn committed_window_writes_and_close_are_ordered_across_snapshot_and_election() {
    let mut group = Group::new();
    let client = "writer";
    let claim = claim("entity");
    group.nodes[0]
        .submit_ownership(client, "claim", &claim)
        .unwrap();
    group.pump();
    let claimed = group.nodes[0]
        .submit_ownership(client, "claim", &claim)
        .unwrap();
    let generation = applied(&claimed).0;
    let id = uuid::Uuid::new_v4().to_string();
    let first = write("entity", generation, None, 1);
    assert!(matches!(
        group.nodes[0]
            .write_in_window(client, 1, &id, &first)
            .unwrap(),
        OwnershipStatus::Pending { .. }
    ));
    group.pump();
    let receipt = group.nodes[0]
        .write_in_window(client, 1, &id, &first)
        .unwrap();
    let (revision, outcome) = applied(&receipt);
    assert!(matches!(outcome, OwnershipOutcome::ValueChanged { .. }));
    let second = write("entity", generation, Some(revision), 2);
    assert_eq!(
        group.nodes[0]
            .write_in_window(client, 1, &id, &second)
            .unwrap(),
        OwnershipStatus::Conflict
    );
    let pending = group.nodes[0]
        .retire_write_windows(client, "entity", 2)
        .unwrap();
    assert!(matches!(pending, OwnershipStatus::Pending { .. }));
    assert_eq!(
        group.nodes[0]
            .retire_write_windows(client, "entity", 1)
            .unwrap(),
        pending
    );
    assert_eq!(
        group.nodes[0]
            .write_in_window(client, 1, &id, &first)
            .unwrap(),
        receipt
    );
    assert!(matches!(
        group.nodes[0]
            .write_in_window(client, 2, "late", &second)
            .unwrap(),
        OwnershipStatus::Pending { .. }
    ));
    group.pump();
    group.nodes[0].compact().unwrap();
    group.offline = false;
    group.clock.advance(200);
    group.nodes[0].tick().unwrap();
    group.pump();
    assert!(group.snapshot_chunks > 0);
    for i in 0..3 {
        group.reopen(i);
    }
    group.clock.advance(1400);
    group.nodes[2].tick().unwrap();
    group.pump();
    assert_eq!(group.nodes[2].role(), Role::Leader);
    for (window, id) in [(1, id.as_str()), (2, "late"), (1, "unseen")] {
        assert_eq!(
            group.nodes[2]
                .write_in_window(client, window, id, &second)
                .unwrap(),
            OwnershipStatus::Retired
        );
    }
    let other_resource = write("unallocated", generation, None, 3);
    group.nodes[2]
        .write_in_window(client, 3, &id, &second)
        .unwrap();
    group.nodes[2]
        .write_in_window("another", 1, &id, &first)
        .unwrap();
    group.nodes[2]
        .write_in_window(client, 1, &id, &other_resource)
        .unwrap();
    group.pump();
    let leader = &mut group.nodes[2];
    assert!(
        matches!(applied(&leader.write_in_window(client,3,&id,&second).unwrap()).1,
        OwnershipOutcome::ValueChanged{value,..} if value.value.as_ref()==[2;4096])
    );
    assert!(matches!(
        applied(&leader.write_in_window("another", 1, &id, &first).unwrap()).1,
        OwnershipOutcome::Rejected {
            reason: OwnershipRejection::NotHolder,
            ..
        }
    ));
    assert!(matches!(
        applied(
            &leader
                .write_in_window(client, 1, &id, &other_resource)
                .unwrap()
        )
        .1,
        OwnershipOutcome::Rejected {
            reason: OwnershipRejection::GenerationConflict,
            current: None
        }
    ));
    assert_eq!(
        leader.submit_ownership(client, "claim", &claim).unwrap(),
        claimed
    );
}

#[test]
fn retired_random_uuid_windows_bound_checkpoint_bytes_across_restarts() {
    let data = tempfile::tempdir().unwrap();
    let (clock, mut node) = single(data.path());
    let generation = applied(
        &node
            .submit_ownership("writer", "claim", &claim("entity"))
            .unwrap(),
    )
    .0;
    let mut revision = None;
    let mut largest = 0;
    for window in 1..=32 {
        let mut last_id = String::new();
        for byte in 0..64 {
            last_id = uuid::Uuid::new_v4().to_string();
            let command = write("entity", generation, revision, byte);
            let original = node
                .write_in_window("writer", window, &last_id, &command)
                .unwrap();
            let (index, outcome) = applied(&original);
            assert!(matches!(outcome, OwnershipOutcome::ValueChanged { .. }));
            revision = Some(index);
        }
        assert_eq!(
            node.retire_write_windows("writer", "entity", window)
                .unwrap(),
            OwnershipStatus::Retired
        );
        node.compact().unwrap();
        largest = largest.max(
            std::fs::metadata(data.path().join("raft.state"))
                .unwrap()
                .len(),
        );
        if window % 8 == 0 {
            drop(node);
            node = open(data.path(), &clock);
            clock.advance(1400);
            node.tick().unwrap();
            assert_eq!(
                node.write_in_window(
                    "writer",
                    window,
                    &last_id,
                    &write("entity", generation, revision, 7)
                )
                .unwrap(),
                OwnershipStatus::Retired
            );
        }
    }
    eprintln!(
        "SHARD_WRITE_WINDOWS windows=32 writes=2048 reopens=4 largest_checkpoint_bytes={largest}"
    );
    assert!(largest < 12 * 1024, "checkpoint grew to {largest} bytes");
}
