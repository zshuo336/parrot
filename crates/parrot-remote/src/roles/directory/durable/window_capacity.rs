// SPDX-License-Identifier: AGPL-3.0-only
use super::super::{
    history::MAX_WINDOW_SCOPES,
    ownership::{window, OwnershipCommand, OwnershipStatus},
};
use super::*;
use crate::raft::ManualClock;

#[test]
fn pending_write_and_empty_retirement_compete_for_last_window_slot() {
    for close_first in [true, false] {
        let root = tempfile::tempdir().unwrap();
        let clock = Arc::new(ManualClock::new());
        let mut node =
            DurableDirectory::open(root.path(), "group", "a", vec!["b".into()], clock.clone())
                .unwrap();
        clock.advance(1400);
        node.tick().unwrap();
        node.step(
            "b".into(),
            RaftRpc::RequestVoteResp {
                term: node.current_term(),
                vote_granted: true,
            },
        )
        .unwrap();
        assert_eq!(node.role(), Role::Leader);
        for i in 1..MAX_WINDOW_SCOPES {
            node.floors
                .reserve_window(window::scope(&i.to_string()), "writer")
                .unwrap();
        }
        let write = OwnershipCommand::WriteValue {
            resource: "last".into(),
            generation: 1,
            expected_revision: None,
            value: vec![],
        };
        if close_first {
            node.retire_write_windows("writer", "last", 1).unwrap();
        } else {
            node.write_in_window("writer", 2, "id", &write).unwrap();
        }
        assert!(matches!(
            node.retire_write_windows("writer", "excess", 1),
            Err(DurableDirectoryError::Command(
                DirectoryApplyError::Capacity
            ))
        ));
        assert!(matches!(
            node.write_in_window("another", 2, "id", &write),
            Err(DurableDirectoryError::Command(
                DirectoryApplyError::Capacity
            ))
        ));
        assert!(matches!(
            node.retire_write_windows("writer", "last", 2).unwrap(),
            OwnershipStatus::Pending { .. }
        ));
        assert!(matches!(
            node.write_in_window("writer", 3, "next", &write).unwrap(),
            OwnershipStatus::Pending { .. }
        ));
    }
}
