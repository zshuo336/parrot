// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_remote::roles::directory::ownership::OwnershipRejection;

#[test]
fn shard_control_cas_and_lost_release_survive_election_checkpoint_and_reopen() {
    let mut group = Group::new();
    let claim = OwnershipCommand::Claim {
        resource: "entity".into(),
        expected: None,
    };
    let submit = |node: &mut DurableDirectory, nonce: &str, cmd: &OwnershipCommand| {
        node.submit_shard_control("worker", nonce, cmd).unwrap()
    };
    let pending = submit(&mut group.nodes[0], "nonce", &claim);
    assert!(matches!(pending, OwnershipStatus::Pending { .. }));
    assert_eq!(submit(&mut group.nodes[0], "nonce", &claim), pending);
    assert_eq!(
        submit(&mut group.nodes[0], "other-process", &claim),
        OwnershipStatus::Conflict
    );
    group.pump();
    let claimed = submit(&mut group.nodes[0], "nonce", &claim);
    let (generation, outcome) = applied(&claimed);
    assert!(matches!(outcome,OwnershipOutcome::Changed(r) if r.holder.as_deref()==Some("worker")));
    let write = OwnershipCommand::WriteValue {
        resource: "entity".into(),
        generation,
        expected_revision: None,
        value: b"preserved".to_vec(),
    };
    group.nodes[0]
        .submit_ownership("worker", "legacy-write", &write)
        .unwrap();
    group.pump();
    let written = group.nodes[0]
        .submit_ownership("worker", "legacy-write", &write)
        .unwrap();
    assert!(matches!(
        applied(&written).1,
        OwnershipOutcome::ValueChanged { .. }
    ));
    let release = OwnershipCommand::Release {
        resource: "entity".into(),
        expected: generation,
    };
    assert!(group.nodes[0]
        .submit_shard_control("stranger", "wrong-holder", &release)
        .is_err());
    assert!(group.nodes[0]
        .submit_shard_control(
            "worker",
            "future",
            &OwnershipCommand::Release {
                resource: "entity".into(),
                expected: generation + 100
            }
        )
        .is_err());
    submit(&mut group.nodes[0], "release", &release);
    group.pump();
    let released = submit(&mut group.nodes[0], "release", &release);
    let (released_generation, outcome) = applied(&released);
    assert!(matches!(outcome,OwnershipOutcome::Changed(r) if r.holder.is_none()));
    assert_eq!(
        submit(&mut group.nodes[0], "nonce", &claim),
        OwnershipStatus::Retired
    );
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
    assert_eq!(submit(&mut group.nodes[2], "release", &release), released);
    assert_eq!(
        submit(&mut group.nodes[2], "different", &release),
        OwnershipStatus::Conflict
    );
    let next = OwnershipCommand::Claim {
        resource: "entity".into(),
        expected: Some(released_generation),
    };
    group.nodes[2]
        .submit_shard_control("successor", "take", &next)
        .unwrap();
    group.pump();
    assert_eq!(
        submit(&mut group.nodes[2], "release", &release),
        OwnershipStatus::Retired
    );
    group.nodes[2]
        .submit_ownership("worker", "stale", &write)
        .unwrap();
    let read = OwnershipCommand::ReadValue {
        resource: "entity".into(),
    };
    group.nodes[2]
        .submit_ownership("observer", "view", &read)
        .unwrap();
    group.pump();
    let successor = group.nodes[2]
        .submit_shard_control("successor", "take", &next)
        .unwrap();
    assert!(
        matches!(applied(&successor).1,OwnershipOutcome::Changed(r) if r.holder.as_deref()==Some("successor"))
    );
    let stale = group.nodes[2]
        .submit_ownership("worker", "stale", &write)
        .unwrap();
    assert!(matches!(
        applied(&stale).1,
        OwnershipOutcome::Rejected {
            reason: OwnershipRejection::GenerationConflict,
            ..
        }
    ));
    let view = group.nodes[2]
        .submit_ownership("observer", "view", &read)
        .unwrap();
    assert!(
        matches!(applied(&view).1,OwnershipOutcome::ValueObserved{value:Some(v),..} if v.value.as_ref()==b"preserved")
    );
    assert_eq!(
        group.nodes[2]
            .submit_ownership("worker", "legacy-write", &write)
            .unwrap(),
        written
    );
    group.nodes[2].compact().unwrap();
    group.reopen(2);
    assert_eq!(
        submit(&mut group.nodes[2], "nonce", &claim),
        OwnershipStatus::Retired
    );
    assert_eq!(
        group.nodes[2]
            .submit_ownership("observer", "view", &read)
            .unwrap(),
        view
    );
}
