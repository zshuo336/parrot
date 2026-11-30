// SPDX-License-Identifier: AGPL-3.0-only
use super::*;

#[test]
fn retirement_is_ordered_with_pending_writes_and_survives_leader_change() {
    let mut group = Group::new();
    let update = put("worker", "initial");
    let digest = directory_command_digest(&update).unwrap();
    let owner = OwnershipCommand::Claim {
        resource: "worker".into(),
        expected: None,
    };
    group.nodes[0]
        .submit_request("writer", "0001", &update)
        .unwrap();
    group.nodes[0]
        .submit_ownership("writer", "0001", &owner)
        .unwrap();
    group.pump();
    let ownership = group.nodes[0]
        .ownership_status("writer", "0001", owner.digest().unwrap())
        .unwrap();
    let pending = group.nodes[0]
        .retire_requests_through("writer", "0003")
        .unwrap();
    assert!(matches!(pending, DirectoryRequestStatus::Pending { .. }));
    assert_eq!(
        group.nodes[0]
            .retire_requests_through("writer", "0002")
            .unwrap(),
        pending
    );
    assert!(matches!(
        group.nodes[0]
            .submit_request("writer", "0002", &put("stale", "wrong"))
            .unwrap(),
        DirectoryRequestStatus::Pending { .. }
    ));
    group.nodes[0]
        .submit_request("writer", "0004", &update)
        .unwrap();
    group.nodes[0]
        .submit_request("other", "0001", &update)
        .unwrap();
    group.pump();
    assert_eq!(group.nodes[0].state_local().unwrap().version, 3);
    assert_eq!(
        group.nodes[0]
            .ownership_status("writer", "0001", owner.digest().unwrap())
            .unwrap(),
        ownership
    );
    let late = OwnershipCommand::Claim {
        resource: "stale".into(),
        expected: None,
    };
    assert!(matches!(
        group.nodes[0]
            .retire_ownership_through("writer", "0003")
            .unwrap(),
        OwnershipStatus::Pending { .. }
    ));
    group.nodes[0]
        .submit_ownership("writer", "0002", &late)
        .unwrap();
    group.pump();
    let index = group.nodes[0].compact().unwrap();
    group.offline = false;
    group.clock.advance(200);
    group.nodes[0].tick().unwrap();
    group.pump();
    assert!(group.snapshot_chunks > 0);
    assert_eq!(group.nodes[2].snapshot_index(), index);
    for i in 0..3 {
        group.reopen(i);
    }
    group.clock.advance(1400);
    group.nodes[2].tick().unwrap();
    group.pump();
    assert_eq!(group.nodes[2].role(), Role::Leader);
    for node in &mut group.nodes {
        for id in ["0000", "0001", "0002", "0003"] {
            assert_eq!(
                node.request_status("writer", id, digest).unwrap(),
                DirectoryRequestStatus::Retired
            );
            assert_eq!(
                node.submit_request("writer", id, &put("stale", "wrong"))
                    .unwrap(),
                DirectoryRequestStatus::Retired
            );
            assert_eq!(
                node.submit_ownership("writer", id, &late).unwrap(),
                OwnershipStatus::Retired
            );
        }
        assert!(matches!(
            node.request_status("other", "0001", digest).unwrap(),
            DirectoryRequestStatus::Applied { revision: 3, .. }
        ));
        assert!(matches!(
            node.request_status("writer", "0004", digest).unwrap(),
            DirectoryRequestStatus::Applied { revision: 2, .. }
        ));
        assert!(node.query_local(&query("stale")).unwrap().is_none());
    }
    group.nodes[2]
        .submit_ownership(
            "observer",
            "late-check",
            &OwnershipCommand::Observe {
                resource: "stale".into(),
            },
        )
        .unwrap();
    group.nodes[2]
        .submit_request("writer", "0005", &update)
        .unwrap();
    group.pump();
    let observed = group.nodes[2]
        .ownership_status(
            "observer",
            "late-check",
            OwnershipCommand::Observe {
                resource: "stale".into(),
            }
            .digest()
            .unwrap(),
        )
        .unwrap();
    assert!(matches!(
        observed,
        OwnershipStatus::Applied {
            outcome: OwnershipOutcome::Observed(None),
            ..
        }
    ));
    assert_eq!(group.nodes[2].state_local().unwrap().version, 4);
}

#[test]
fn retired_values_cross_capacity_cycles_and_preserve_other_clients_history() {
    let data = tempfile::tempdir().unwrap();
    let (clock, mut node) = single(data.path());
    let claim = OwnershipCommand::Claim {
        resource: "item".into(),
        expected: None,
    };
    let (generation, _) = applied(&node.submit_ownership("writer", "00000", &claim).unwrap());
    let read = OwnershipCommand::ReadValue {
        resource: "item".into(),
    };
    let mut saved = None;
    let mut previous_revision = None;
    for i in 1u32..=8192 {
        let id = format!("{i:05}");
        let command = OwnershipCommand::WriteValue {
            resource: "item".into(),
            generation,
            expected_revision: previous_revision,
            value: i.to_le_bytes().repeat(1024),
        };
        let status = node.submit_ownership("writer", &id, &command).unwrap();
        let (_, OwnershipOutcome::ValueChanged { value, .. }) = applied(&status) else {
            panic!("write {i} rejected: {status:?}");
        };
        previous_revision = Some(value.revision);
        if i == 1 {
            saved = Some(node.submit_ownership("observer", "keep", &read).unwrap());
        }
        if i % 128 == 0 {
            assert_eq!(
                node.retire_ownership_through("writer", &id).unwrap(),
                OwnershipStatus::Retired
            );
        }
        if i % 2048 == 0 {
            node.compact().unwrap();
            let bytes = std::fs::metadata(data.path().join("raft.state"))
                .unwrap()
                .len();
            assert!(bytes < 32 * 1024, "retained state {bytes} at write {i}");
            drop(node);
            node = open(data.path(), &clock);
            clock.advance(1400);
            node.tick().unwrap();
            assert_eq!(
                node.submit_ownership("writer", &id, &command).unwrap(),
                OwnershipStatus::Retired
            );
            assert_eq!(
                node.submit_ownership("observer", "keep", &read).unwrap(),
                saved.clone().unwrap()
            );
            let now = node.submit_ownership("monitor", &id, &read).unwrap();
            assert!(
                matches!(now, OwnershipStatus::Applied {outcome:OwnershipOutcome::ValueObserved{ownership: Some(record),value:Some(value)},..}
                if record.generation == generation && value.value.as_ref() == i.to_le_bytes().repeat(1024))
            );
            node.retire_ownership_through("monitor", &id).unwrap();
            eprintln!("WINDOW_CYCLE writes={i} checkpoint_bytes={bytes}");
        }
    }
}
