// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use crate::raft::{read::ReadError, ManualClock, RaftRpc, SnapshotError, TestNet};

const ROSTER: &[&str] = &["a", "b", "c", "d", "e"];
const OLD: &[&str] = &["a", "b", "c"];
const NEW: &[&str] = &["c", "d", "e"];

fn ids(names: &[&str]) -> Vec<NodeId> {
    names.iter().map(|s| s.to_string()).collect()
}

struct Group {
    net: TestNet,
    clock: Arc<ManualClock>,
}

impl Group {
    fn new(voters: &[&str]) -> Self {
        let clock = Arc::new(ManualClock::new());
        let nodes = ROSTER
            .iter()
            .map(|&id| {
                let node =
                    RaftNode::new_reconfigurable(id, ids(voters), ids(ROSTER), clock.clone())
                        .unwrap();
                (id.to_owned(), node)
            })
            .collect();
        let mut group = Self {
            net: TestNet {
                nodes,
                links: Default::default(),
            },
            clock,
        };
        group.connect(ROSTER);
        group
    }

    // Deliver only inside this partition. Queued traffic on other links is lost.
    fn connect(&mut self, partition: &[&str]) {
        self.net.links.clear();
        for &from in partition {
            for &to in partition {
                self.net.links.insert((from.into(), to.into()), true);
            }
        }
    }
    fn node(&mut self, id: &str) -> &mut RaftNode {
        self.net.nodes.get_mut(id).unwrap()
    }
    fn pump(&mut self) {
        for _ in 0..32 {
            self.net.flush();
            if self.net.nodes.values().all(|n| n.outbox.is_empty()) {
                return;
            }
        }
        panic!("RPCs did not settle");
    }
    fn tick(&mut self, id: &str) {
        self.clock.advance(2000);
        self.node(id).tick();
        self.pump();
    }
    fn ready(&mut self, id: &str) {
        self.tick(id);
        assert_eq!(self.node(id).role, Role::Leader);
        assert_eq!(
            self.node(id).begin_membership_change(ids(NEW)),
            Err(MembershipError::Uncommitted)
        );
        self.node(id).propose(vec![JOINT, 0xff]).unwrap();
        self.pump();
        assert_eq!(self.node(id).commit_index, 1);
    }
}

#[test]
fn each_one_sided_majority_blocks_joint_commit_and_fresh_reads() {
    for partition in [&["b", "c"][..], &["c", "d"][..]] {
        let mut group = Group::new(OLD);
        group.ready("c");
        let mut prior = group.node("c").begin_read().unwrap();
        group.pump(); // already gathered the old quorum, not yet consumed
        group.connect(partition);
        let node = group.node("c");
        assert_eq!(node.begin_membership_change(ids(NEW)), Ok(2));
        assert!(matches!(
            node.poll_read(&mut prior, 1),
            Err(ReadError::Invalid)
        ));
        let mut current = node.begin_read().unwrap();
        group.pump();
        let node = group.node("c");
        assert_eq!(node.commit_index, 1);
        assert_eq!(
            node.finish_membership_change(),
            Err(MembershipError::Uncommitted)
        );
        // A delayed response for the old read cannot fill either missing majority.
        for peer in ["a", "b", "d", "e"] {
            node.step(
                peer.into(),
                RaftRpc::ReadIndexResp {
                    term: node.current_term,
                    context: 1,
                },
            );
        }
        assert_eq!(node.poll_read(&mut current, 1).unwrap(), None);
        group.connect(ROSTER);
        group.tick("c");
        assert_eq!(group.node("c").commit_index, 2);
        assert_eq!(group.node("c").poll_read(&mut current, 2).unwrap(), Some(1));
        assert_eq!(group.node("c").finish_membership_change(), Ok(3));
        group.pump();
        assert_eq!(group.node("c").propose(vec![FINAL]), Ok(4));
        group.pump();
        for node in group.net.nodes.values_mut() {
            assert_eq!(node.voter_configuration().unwrap().voters(), ids(NEW));
            assert_eq!(node.last_applied, 4);
            let rows: Vec<_> = node
                .committed()
                .into_iter()
                .map(|e| (e.index, e.cmd))
                .collect();
            assert_eq!(rows, [(1, vec![JOINT, 0xff]), (4, vec![FINAL])]);
        }
    }
}

#[test]
fn joint_election_needs_both_majorities_with_a_shared_candidate() {
    for partition in [&["b", "c"][..], &["c", "d"][..]] {
        let mut group = Group::new(OLD);
        group.ready("a");
        group.node("a").begin_membership_change(ids(NEW)).unwrap();
        group.pump();
        assert_eq!(group.node("c").commit_index, 2);
        group.connect(partition);
        group.tick("c");
        assert_eq!(group.node("c").role, Role::Candidate);
        group.connect(&["b", "c", "d"]);
        group.tick("c");
        assert_eq!(group.node("c").role, Role::Leader);
    }
}

#[test]
fn removed_leader_replicates_until_final_commit_then_a_new_voter_leads() {
    let mut group = Group::new(OLD);
    group.tick("e");
    assert_eq!(group.node("e").current_term, 0);
    group.ready("a");
    assert_eq!(group.node("e").commit_index, 1);
    group.node("a").begin_membership_change(ids(NEW)).unwrap();
    group.pump();
    group.connect(&["a", "b", "e"]); // old majority, only one final voter
    let node = group.node("a");
    assert_eq!(node.finish_membership_change(), Ok(3));
    assert!(node.propose(vec![]).is_err());
    assert!(matches!(node.begin_read(), Err(ReadError::NotLeader)));
    group.pump();
    let node = group.node("a");
    assert_eq!((node.commit_index, node.role), (2, Role::Leader));
    group.connect(ROSTER);
    group.tick("a");
    assert_eq!(group.node("a").role, Role::Follower);
    assert_eq!(group.node("a").commit_index, 3);
    group.tick("a");
    assert_eq!(group.node("a").role, Role::Follower);
    group.tick("d");
    assert_eq!(group.node("d").propose(vec![]), Ok(4));
    group.pump();
    assert_eq!(
        group.node("a").committed().last().unwrap().cmd,
        Vec::<u8>::new()
    );
}

#[test]
fn conflicting_append_rolls_back_uncommitted_joint_and_invalid_suffix_is_atomic() {
    let mut group = Group::new(OLD);
    group.ready("a");
    group.connect(&["a", "e"]);
    group.node("a").begin_membership_change(ids(NEW)).unwrap();
    group.pump();
    let node = group.node("e");
    assert_eq!(node.commit_index, 1);
    let before = node.log.clone();
    let config = node.voter_configuration().unwrap().clone();
    // A matching heartbeat must preserve the uncommitted configuration.
    let mut append = vec![];
    for (term, valid) in [(1, true), (2, false)] {
        node.step(
            "a".into(),
            RaftRpc::AppendEntries {
                term,
                leader: "a".into(),
                prev_log_index: 1,
                prev_log_term: 1,
                entries: append,
                leader_commit: 1,
            },
        );
        assert!(
            matches!(node.outbox().pop().unwrap().1,RaftRpc::AppendEntriesResp{success,..} if success==valid)
        );
        assert_eq!(node.log, before);
        assert_eq!(node.voter_configuration(), Some(&config));
        append = vec![
            LogEntry {
                index: 2,
                term: 2,
                cmd: vec![DATA],
            },
            LogEntry {
                index: 3,
                term: 2,
                cmd: vec![FINAL],
            },
        ];
    }
    group.connect(&["b", "c"]);
    group.tick("b");
    assert_eq!(group.node("b").propose(vec![JOINT]), Ok(2));
    group.pump();
    group.connect(ROSTER);
    group.tick("b");
    for node in group.net.nodes.values_mut() {
        assert_eq!(node.voter_configuration().unwrap().incoming(), None);
        assert_eq!(node.voter_configuration().unwrap().voters(), ids(OLD));
        assert_eq!(node.committed().last().unwrap().cmd, vec![JOINT]);
    }
}

#[test]
fn single_voter_with_learners_can_commit_and_read_on_its_own() {
    let mut group = Group::new(&["a"]);
    group.connect(&["a"]);
    group.ready("a");
    let node = group.node("a");
    let mut ticket = node.begin_read().unwrap();
    assert_eq!(node.poll_read(&mut ticket, 1).unwrap(), Some(1));
    for invalid in [&[][..], &["b", "b"], &["unknown"], &["a"]] {
        assert_eq!(
            node.begin_membership_change(ids(invalid)),
            Err(MembershipError::Invalid)
        );
    }
    assert_eq!(node.last_log_index(), 1);
    node.committed();
    node.compact(1, vec![]).unwrap();
}

#[test]
fn lagging_learner_installs_joint_snapshot_then_replays_final_configuration() {
    let mut group = Group::new(OLD);
    group.connect(&["a", "b", "c", "d"]);
    group.ready("c");
    group.node("c").begin_membership_change(ids(NEW)).unwrap();
    group.pump();
    group.node("c").finish_membership_change().unwrap();
    group.pump();
    group.node("c").propose(vec![17]).unwrap();
    group.pump();
    let state = vec![42; 2 * super::super::snapshot::CHUNK_BYTES];
    let leader = group.node("c");
    leader.committed();
    leader.compact(2, state.clone()).unwrap(); // retained suffix includes FINAL at 3
    assert_eq!(leader.voter_configuration().unwrap().voters(), ids(NEW));
    group.connect(ROSTER);
    group.clock.advance(200);
    group.node("c").tick();
    for _ in 0..32 {
        group.net.flush();
        if group.node("e").pending_snapshot().is_some() {
            break;
        }
    }
    let lagging = group.node("e");
    assert_eq!(lagging.snapshot_index(), 2);
    assert_eq!(
        lagging.voter_configuration().unwrap().incoming(),
        Some(ids(NEW).as_slice())
    );
    assert_eq!(lagging.pending_snapshot().unwrap().data, state);
    group.pump();
    let lagging = group.node("e");
    assert_eq!(lagging.commit_index, 4);
    assert!(lagging.committed().is_empty());
    lagging.snapshot_applied(2, 1).unwrap();
    assert_eq!(lagging.voter_configuration().unwrap().voters(), ids(NEW));
    assert_eq!(
        lagging.committed(),
        [LogEntry {
            term: 1,
            index: 4,
            cmd: vec![17]
        }]
    );
    group.tick("e");
    assert_eq!(group.node("e").role, Role::Leader);
}

#[test]
fn snapshot_from_a_different_bootstrap_set_is_rejected_before_state_adoption() {
    let mut group = Group::new(&["a"]);
    group.connect(&["a"]);
    group.ready("a");
    let source = group.node("a");
    source.committed();
    source.compact(1, vec![10]).unwrap();
    source.send_snapshot("b".into());
    let (_, rpc) = source.outbox().pop().unwrap();
    let mut foreign = Group::new(OLD);
    let target = foreign.node("b");
    assert_eq!(
        target.step_snapshot("a".into(), rpc, |_, _| Ok(())),
        Err(SnapshotError::Membership)
    );
    assert_eq!(target.snapshot_index(), 0);
    assert_eq!(target.voter_configuration().unwrap().voters(), ids(OLD));
    assert!(matches!(
        target.outbox()[0].1,
        RaftRpc::InstallSnapshotResp {
            installed: false,
            ..
        }
    ));
}

#[test]
fn joint_election_recovers_with_lagging_voters_in_both_quorums() {
    let mut group = Group::new(OLD);
    group.ready("a");
    group.connect(&["a", "b", "d", "e"]);
    // Shared voter c misses the promotion of d and e.
    group.node("a").begin_membership_change(ids(NEW)).unwrap();
    group.pump();
    assert_eq!(group.node("a").commit_index, 2);
    // c has only the original log. e needs c's vote as a new candidate,
    // and b+c and c+e form the two majorities.
    group.connect(&["b", "c", "e"]);
    group.tick("e");
    assert_eq!(group.node("e").role, Role::Leader);
    group.node("e").propose(vec![42]).unwrap();
    group.pump();
    assert_eq!(group.node("e").commit_index, 3);
}

#[test]
fn promoted_replica_can_grant_a_newer_candidate_its_first_vote() {
    let mut group = Group::new(OLD);
    group.ready("a");
    group.connect(&["a", "b", "e"]);
    group
        .node("a")
        .begin_membership_change(ids(&["b", "d", "e"]))
        .unwrap();
    group.pump();
    assert_eq!(group.node("a").commit_index, 2);
    assert_eq!(
        group.node("d").voter_configuration().unwrap().voters(),
        ids(OLD)
    );
    // b and c cover the old majority. d must be able to vote for b before
    // b can become leader and send d the record that promotes it.
    group.connect(&["b", "c", "d"]);
    group.tick("b");
    assert_eq!(group.node("b").role, Role::Leader);
    group.node("b").propose(vec![8]).unwrap();
    group.pump();
    assert_eq!(group.node("b").commit_index, 3);
    assert_eq!(group.node("d").commit_index, 3);
}
