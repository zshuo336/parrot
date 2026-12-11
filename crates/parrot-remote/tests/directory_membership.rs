// SPDX-License-Identifier: AGPL-3.0-only
use parrot_remote::{
    raft::{ManualClock, Role},
    roles::directory::{
        DirCmd, DirQuery, DirectoryRequestStatus, DurableDirectory, DurableDirectoryStatus,
    },
};
use std::{collections::BTreeMap, path::Path, sync::Arc};

fn ids(names: &[&str]) -> Vec<String> {
    names.iter().map(|s| s.to_string()).collect()
}
type Nodes = BTreeMap<String, DurableDirectory>;
fn open(path: &Path, clock: &Arc<ManualClock>) -> Nodes {
    ["a", "b", "c"]
        .iter()
        .map(|&id| {
            let dir = path.join(id);
            std::fs::create_dir_all(&dir).unwrap();
            let node = DurableDirectory::open_reconfigurable(
                dir,
                "directory-membership",
                id,
                ids(&["a", "b"]),
                ids(&["a", "b", "c"]),
                clock.clone(),
            )
            .unwrap();
            (id.to_owned(), node)
        })
        .collect()
}
fn pump(nodes: &mut Nodes) {
    for _ in 0..50 {
        let mut msgs = Vec::new();
        for (id, n) in nodes.iter_mut() {
            for (to, rpc) in n.outbox().unwrap() {
                msgs.push((id.clone(), to, rpc));
            }
        }
        if msgs.is_empty() {
            return;
        }
        for (from, to, rpc) in msgs {
            nodes.get_mut(&to).unwrap().step(from, rpc).unwrap();
        }
    }
    panic!("directory messages did not settle");
}

#[test]
fn directory_receipts_and_quorum_reads_survive_joint_checkpoint_and_leader_removal() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new());
    let mut nodes = open(dir.path(), &clock);
    clock.advance(2000);
    nodes.get_mut("a").unwrap().tick().unwrap();
    pump(&mut nodes);
    let write = DirCmd::Upsert {
        node: "worker".into(),
        endpoints: vec!["mem://ready".into()],
    };
    let query = DirQuery::Resolve {
        prefix_or_node: "worker".into(),
    };
    let a = nodes.get_mut("a").unwrap();
    let receipt = a.propose(&write).unwrap();
    assert_eq!(
        a.proposal_status(&receipt).unwrap(),
        DurableDirectoryStatus::Pending
    );
    assert!(matches!(
        a.submit_request("client", "write-1", &write).unwrap(),
        DirectoryRequestStatus::Pending { index: 2, .. }
    ));
    pump(&mut nodes);
    let a = nodes.get_mut("a").unwrap();
    assert_eq!(
        a.proposal_status(&receipt).unwrap(),
        DurableDirectoryStatus::Applied
    );
    let original = a.submit_request("client", "write-1", &write).unwrap();
    assert!(matches!(
        original,
        DirectoryRequestStatus::Applied {
            index: 2,
            revision: 2,
            ..
        }
    ));
    assert_eq!(a.begin_membership_change(ids(&["b", "c"])).unwrap(), 3);
    pump(&mut nodes);
    let a = nodes.get_mut("a").unwrap();
    assert_eq!(a.applied_index(), 3);
    assert_eq!(a.state_local().unwrap().version, 2);
    let mut ticket = a.begin_linear_read(&query).unwrap();
    pump(&mut nodes);
    let a = nodes.get_mut("a").unwrap();
    let read = a.poll_linear_read(&mut ticket).unwrap().unwrap();
    assert_eq!(read.barrier_index, 3);
    assert_eq!(read.entry.unwrap().version, 2);
    for node in nodes.values_mut() {
        assert_eq!(node.compact().unwrap(), 3);
    }
    let a = nodes.get_mut("a").unwrap();
    assert_eq!(a.finish_membership_change().unwrap(), 4);
    assert!(a.propose(&write).is_err());
    pump(&mut nodes);
    assert_eq!(nodes["a"].role(), Role::Follower);
    drop(nodes);
    let mut nodes = open(dir.path(), &clock);
    for node in nodes.values_mut() {
        assert_eq!(node.applied_index(), 4);
        assert_eq!(node.snapshot_index(), 3);
        assert_eq!(
            node.voter_configuration().unwrap().unwrap().voters(),
            ids(&["b", "c"])
        );
        assert_eq!(
            node.submit_request("client", "write-1", &write).unwrap(),
            original
        );
    }
    clock.advance(2000);
    nodes.get_mut("a").unwrap().tick().unwrap();
    assert_eq!(nodes["a"].role(), Role::Follower);
    nodes.get_mut("c").unwrap().tick().unwrap();
    pump(&mut nodes);
    assert_eq!(nodes["c"].role(), Role::Leader);
    let mut read = nodes
        .get_mut("c")
        .unwrap()
        .begin_linear_read(&query)
        .unwrap();
    pump(&mut nodes);
    assert_eq!(
        nodes["c"]
            .poll_linear_read(&mut read)
            .unwrap()
            .unwrap()
            .entry
            .unwrap()
            .version,
        2
    );
}

#[test]
fn migrate_existing_electorate_preserves_checkpoint_and_uncommitted_tail() {
    let root = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new());
    let voters = ids(&["a", "b"]);
    let roster = ids(&["a", "b", "c"]);
    let mut nodes = Nodes::new();
    for (id, peer) in [("a", "b"), ("b", "a")] {
        let dir = root.path().join(id);
        std::fs::create_dir(&dir).unwrap();
        nodes.insert(
            id.into(),
            DurableDirectory::open(dir, "directory-membership", id, ids(&[peer]), clock.clone())
                .unwrap(),
        );
    }
    clock.advance(2000);
    nodes.get_mut("a").unwrap().tick().unwrap();
    pump(&mut nodes);
    let write = DirCmd::Upsert {
        node: "worker".into(),
        endpoints: vec!["mem://one".into()],
    };
    nodes
        .get_mut("a")
        .unwrap()
        .submit_request("client", "first", &write)
        .unwrap();
    pump(&mut nodes);
    let original = nodes
        .get_mut("a")
        .unwrap()
        .submit_request("client", "first", &write)
        .unwrap();
    for node in nodes.values_mut() {
        assert_eq!(node.compact().unwrap(), 1);
    }
    let pending = nodes
        .get_mut("a")
        .unwrap()
        .submit_request("client", "pending", &write)
        .unwrap();
    assert!(matches!(
        pending,
        DirectoryRequestStatus::Pending { index: 2, .. }
    ));
    drop(nodes);
    let convert = |id: &str, old: Vec<String>| {
        DurableDirectory::migrate_fixed(
            &root.path().join(id),
            "directory-membership",
            id.into(),
            old,
            roster.clone(),
        )
    };
    let path = root.path().join("a/raft.state");
    let original_bytes = std::fs::read(&path).unwrap();
    assert!(convert("a", ids(&["a"])).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), original_bytes);
    for id in ["a", "b"] {
        assert!(convert(id, voters.clone()).unwrap());
    }
    let mut nodes = open(root.path(), &clock);
    for id in ["a", "b"] {
        let node = nodes.get_mut(id).unwrap();
        assert_eq!(node.snapshot_index(), 1);
        assert_eq!(node.current_term(), 1);
        assert_eq!(
            node.submit_request("client", "first", &write).unwrap(),
            original
        );
    }
    let digest = parrot_remote::roles::directory::directory_command_digest(&write).unwrap();
    assert_eq!(
        nodes["a"]
            .request_status("client", "pending", digest)
            .unwrap(),
        pending
    );
    clock.advance(2000);
    nodes.get_mut("a").unwrap().tick().unwrap();
    pump(&mut nodes);
    nodes
        .get_mut("a")
        .unwrap()
        .submit_request("client", "pending", &write)
        .unwrap();
    pump(&mut nodes);
    for node in nodes.values() {
        assert!(matches!(
            node.request_status("client", "pending", digest).unwrap(),
            DirectoryRequestStatus::Applied {
                index: 2,
                revision: 2,
                ..
            }
        ));
    }
}
