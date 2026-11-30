// SPDX-License-Identifier: AGPL-3.0-only
use parrot_remote::raft::{DurableRaft, ManualClock, Role};
use std::{collections::BTreeMap, path::Path, process::Command, sync::Arc};
use tempfile::tempdir;

const ROSTER: &[&str] = &["a", "b", "c", "d", "e"];
const OLD: &[&str] = &["a", "b", "c"];
const NEW: &[&str] = &["c", "d", "e"];
const BUSINESS: &[u8] = &[1, 0xff, 2];

fn ids(values: &[&str]) -> Vec<String> {
    values.iter().map(|s| s.to_string()).collect()
}
struct Cluster {
    nodes: BTreeMap<String, DurableRaft>,
    clock: Arc<ManualClock>,
}
impl Cluster {
    fn open(root: &Path) -> Self {
        let clock = Arc::new(ManualClock::new());
        let nodes = ROSTER
            .iter()
            .map(|&id| {
                let path = root.join(id);
                std::fs::create_dir_all(&path).unwrap();
                let raft = DurableRaft::open_reconfigurable(
                    path,
                    "group",
                    id,
                    ids(OLD),
                    ids(ROSTER),
                    clock.clone(),
                )
                .unwrap();
                (id.to_string(), raft)
            })
            .collect();
        Self { nodes, clock }
    }
    fn node(&mut self, id: &str) -> &mut DurableRaft {
        self.nodes.get_mut(id).unwrap()
    }
    fn pump(&mut self, reachable: &[&str]) {
        for _ in 0..100 {
            let mut messages = Vec::new();
            for (from, node) in &mut self.nodes {
                for (to, rpc) in node.outbox().unwrap() {
                    if reachable.contains(&from.as_str()) && reachable.contains(&to.as_str()) {
                        messages.push((from.clone(), to, rpc));
                    }
                }
            }
            if messages.is_empty() {
                return;
            }
            for (from, to, rpc) in messages {
                self.node(&to).step(from, rpc).unwrap();
            }
        }
        panic!("durable replicas failed to settle");
    }
    fn tick(&mut self, id: &str, reachable: &[&str]) {
        self.clock.advance(2000);
        self.node(id).tick().unwrap();
        self.pump(reachable);
    }
    fn start(&mut self, reachable: &[&str]) {
        self.tick("c", reachable);
        assert_eq!(self.node("c").propose(BUSINESS.to_vec()).unwrap(), 1);
        self.pump(reachable);
        assert_eq!(self.node("c").commit_index(), 1);
    }
}

// This function runs only in a subprocess with an isolated test directory.
#[test]
#[ignore = "invoked by the crash boundary parent"]
fn crash_writer() {
    let Some(root) = std::env::var_os("PARROT_TEST_MEMBERSHIP_CRASH_DIR") else {
        return;
    };
    let phase = std::env::var("PARROT_TEST_MEMBERSHIP_PHASE").unwrap();
    let mut cluster = Cluster::open(Path::new(&root));
    cluster.start(ROSTER);
    cluster.node("c").begin_membership_change(ids(NEW)).unwrap();
    if phase != "joint-local" {
        cluster.pump(ROSTER);
        assert_eq!(cluster.node("c").commit_index(), 2);
        if phase != "joint-committed" {
            cluster.node("c").finish_membership_change().unwrap();
            if phase == "final-committed" {
                cluster.pump(ROSTER);
            }
        }
    }
    std::process::exit(73);
}

#[test]
fn abrupt_exit_at_each_phase_restores_configuration_and_application_replay() {
    for (phase, committed, joint) in [
        ("joint-local", 1, true),
        ("joint-committed", 2, true),
        ("final-local", 2, false),
        ("final-committed", 3, false),
    ] {
        let dir = tempdir().unwrap();
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", "crash_writer"])
            .env("PARROT_TEST_MEMBERSHIP_CRASH_DIR", dir.path())
            .env("PARROT_TEST_MEMBERSHIP_PHASE", phase)
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(73));
        let mut recovered = Cluster::open(dir.path());
        let node = recovered.node("c");
        assert_eq!(node.commit_index(), committed, "{phase}");
        let config = node.voter_configuration().unwrap().unwrap();
        if joint {
            assert_eq!(config.voters(), ids(OLD));
            assert_eq!(config.incoming().unwrap(), ids(NEW));
        } else {
            assert_eq!(config.voters(), ids(NEW));
            assert_eq!(config.incoming(), None);
        }
        let applied = node.committed().unwrap();
        assert_eq!(applied.len(), 1);
        assert_eq!((applied[0].index, applied[0].cmd.as_slice()), (1, BUSINESS));
        // Only voters c+d of the new configuration are reachable initially.
        recovered.tick("c", &["c", "d"]);
        assert_eq!(
            recovered.node("c").role(),
            if joint { Role::Candidate } else { Role::Leader },
            "{phase}"
        );
        recovered.tick("c", ROSTER);
        let index = recovered.node("c").propose(vec![2]).unwrap();
        recovered.pump(ROSTER);
        assert_eq!(recovered.node("c").commit_index(), index);
        for node in recovered.nodes.values_mut() {
            assert_eq!(node.committed().unwrap().last().unwrap().cmd, [2]);
        }
    }
}

#[test]
fn snapshot_base_and_final_suffix_survive_install_checkpoint_rollover_and_reopen() {
    let root = tempdir().unwrap();
    let mut cluster = Cluster::open(root.path());
    let reachable = &["a", "b", "c", "d"];
    cluster.start(reachable);
    cluster.node("c").begin_membership_change(ids(NEW)).unwrap();
    cluster.pump(reachable);
    cluster.node("c").finish_membership_change().unwrap();
    cluster.pump(reachable);
    let state = vec![0xa5; 150_000];
    cluster.node("c").committed().unwrap();
    cluster.node("c").compact(2, state.clone()).unwrap();
    drop(cluster);
    let mut cluster = Cluster::open(root.path());
    let node = cluster.node("c");
    assert_eq!(node.pending_snapshot().unwrap().unwrap().data, state);
    node.snapshot_applied(2, 1).unwrap();
    cluster.tick("c", ROSTER);
    assert_eq!(cluster.node("e").snapshot_index(), 2);
    assert_eq!(
        cluster.node("e").pending_snapshot().unwrap().unwrap().data,
        state
    );
    // Force journal rotation while its checkpoint remains the joint snapshot.
    let data = vec![2; 400_000];
    cluster.node("c").propose(data.clone()).unwrap();
    cluster.pump(ROSTER);
    drop(cluster);
    let mut cluster = Cluster::open(root.path());
    for id in ["c", "e"] {
        let node = cluster.node(id);
        assert_eq!(
            node.voter_configuration().unwrap().unwrap().voters(),
            ids(NEW)
        );
        assert_eq!(node.pending_snapshot().unwrap().unwrap().data, state);
        assert!(node.committed().unwrap().is_empty());
        node.snapshot_applied(2, 1).unwrap();
        let replay = node.committed().unwrap();
        assert_eq!(replay.len(), 1);
        assert_eq!(replay[0].index, 4);
        assert_eq!(replay[0].cmd, data);
    }
    cluster.tick("e", NEW);
    assert_eq!(cluster.node("e").role(), Role::Leader);
}

#[test]
fn fixed_mode_or_altered_bootstrap_cannot_reinterpret_the_same_directory() {
    let root = tempdir().unwrap();
    let clock = Arc::new(ManualClock::new());
    drop(Cluster::open(root.path()));
    let path = root.path().join("c");
    let state = path.join("raft.state");
    let before = std::fs::read(&state).unwrap();
    assert!(DurableRaft::open(&path, "group", "c", ids(ROSTER), clock.clone()).is_err());
    for (voters, roster) in [(NEW, ROSTER), (OLD, &["a", "b", "c", "d"][..])] {
        assert!(DurableRaft::open_reconfigurable(
            &path,
            "group",
            "c",
            ids(voters),
            ids(roster),
            clock.clone()
        )
        .is_err());
    }
    assert_eq!(std::fs::read(state).unwrap(), before);
    let fixed = tempdir().unwrap();
    drop(DurableRaft::open(fixed.path(), "group", "c", ids(ROSTER), clock.clone()).unwrap());
    assert!(DurableRaft::open_reconfigurable(
        fixed.path(),
        "group",
        "c",
        ids(OLD),
        ids(ROSTER),
        clock
    )
    .is_err());
}

#[test]
fn overwritten_uncommitted_joint_does_not_return_after_second_reopen() {
    let dir = tempdir().unwrap();
    let mut cluster = Cluster::open(dir.path());
    cluster.start(ROSTER);
    cluster.node("c").begin_membership_change(ids(NEW)).unwrap();
    cluster.pump(&["c", "e"]);
    drop(cluster);
    let mut cluster = Cluster::open(dir.path());
    for id in ["c", "e"] {
        let node = cluster.node(id);
        assert_eq!(node.commit_index(), 1);
        assert!(node
            .voter_configuration()
            .unwrap()
            .unwrap()
            .incoming()
            .is_some());
    }
    cluster.tick("b", &["a", "b"]);
    assert_eq!(cluster.node("b").propose(vec![71]).unwrap(), 2);
    cluster.pump(&["a", "b"]);
    cluster.tick("b", ROSTER);
    drop(cluster);
    let mut recovered = Cluster::open(dir.path());
    for node in recovered.nodes.values_mut() {
        assert_eq!(node.commit_index(), 2);
        assert!(node
            .voter_configuration()
            .unwrap()
            .unwrap()
            .incoming()
            .is_none());
        assert_eq!(
            node.voter_configuration().unwrap().unwrap().voters(),
            ids(OLD)
        );
        assert_eq!(node.committed().unwrap().last().unwrap().cmd, [71]);
    }
}
