// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use crate::{
    raft::ManualClock,
    roles::directory::ownership::{OwnershipCommand, OwnershipOutcome, OwnershipStatus},
};

#[test]
fn held_generation_replacement_preserves_control_receipt_through_replay_and_snapshot() {
    let data = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new());
    let open = || {
        DurableDirectory::open(
            data.path(),
            "shard-takeover",
            "directory",
            vec![],
            clock.clone(),
        )
        .unwrap()
    };
    let mut d = open();
    clock.advance(1400);
    d.tick().unwrap();
    let claim = |expected| OwnershipCommand::Claim {
        resource: "entity".into(),
        expected,
    };
    let first = d.submit_shard_control("a", "claim", &claim(None)).unwrap();
    let OwnershipStatus::Applied { index, .. } = first else {
        panic!("{first:?}")
    };
    let replace = claim(Some(index));
    assert!(d.submit_shard_control("b", "claim", &replace).is_err());
    assert!(d
        .submit_shard_transition("b", "replace", &claim(None), true)
        .is_err());
    let proof = d
        .submit_shard_transition("b", "replace", &replace, true)
        .unwrap();
    assert!(
        matches!(&proof,OwnershipStatus::Applied{outcome:OwnershipOutcome::Changed(r),..} if r.generation>index && r.holder.as_deref()==Some("b"))
    );
    for checkpoint in [false, true] {
        if checkpoint {
            d.compact().unwrap();
        }
        drop(d);
        d = open();
        clock.advance(1400);
        d.tick().unwrap();
        assert_eq!(
            d.submit_shard_transition("b", "replace", &replace, true)
                .unwrap(),
            proof
        );
        assert_eq!(
            d.submit_shard_transition("b", "other", &replace, true)
                .unwrap(),
            OwnershipStatus::Conflict
        );
        assert_eq!(
            d.submit_shard_control("a", "claim", &claim(None)).unwrap(),
            OwnershipStatus::Retired
        );
    }
}
