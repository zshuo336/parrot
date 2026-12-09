// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_remote::raft::LogEntry;
use std::net::Ipv4Addr;

const BORDERS: u64 = 50;
const PER_BORDER: u64 = 20_000;
const END: u64 = BORDERS + BORDERS * PER_BORDER;

fn command(index: u64) -> DirCmd {
    if index <= BORDERS {
        let cluster = index - 1;
        return DirCmd::BorderDeclare {
            prefix: format!("parrot://fed/c{cluster}/"),
            node: format!("fed/c{cluster}/n0"),
        };
    }
    let i = index - BORDERS - 1;
    let host = i + 1;
    put(
        &format!("fed/c{}/n{}", i / PER_BORDER, i % PER_BORDER),
        &format!(
            "tcp://10.{}.{}.{}:7",
            host >> 16,
            host >> 8 & 255,
            host & 255
        ),
    )
}

fn verify(node: &DurableDirectory) {
    for i in (0..BORDERS * PER_BORDER).rev() {
        let cluster = i / PER_BORDER;
        let key = format!("fed/c{cluster}/n{}", i % PER_BORDER);
        let record = node.query_local(&query(&key)).unwrap().unwrap();
        let addr = Ipv4Addr::from(0x0a000001 + i as u32);
        assert_eq!(record.endpoints, [format!("tcp://{addr}:7")], "{key}");
        assert_eq!((record.version, record.ttl_s), (BORDERS + 1 + i, 3600));
        let border = node
            .query_local(&DirQuery::BorderFor {
                prefix: format!("parrot://{key}"),
            })
            .unwrap()
            .unwrap();
        assert_eq!(border.endpoints, [format!("parrot://fed/c{cluster}/n0")]);
    }
}

#[test]
#[ignore = "million persistent records and three on-disk Raft members"]
fn million_disk_records_reopen_install_and_apply_tail() {
    let mut group = Group::new();
    let node = &mut group.nodes[0];
    node.set_compressed_snapshots(true);
    // Seed the restored voter with valid committed batches from a prior leader.
    // Subsequent election, snapshot transfer and tail replication use peer outboxes.
    let mut prev = 0;
    while prev < END {
        let end = (prev + 8192).min(END);
        let entries = (prev + 1..=end)
            .map(|index| LogEntry {
                index,
                term: 7,
                cmd: command(index).encode().unwrap(),
            })
            .collect();
        node.step(
            "b".into(),
            RaftRpc::AppendEntries {
                term: 7,
                leader: "b".into(),
                prev_log_index: prev,
                prev_log_term: if prev == 0 { 0 } else { 7 },
                entries,
                leader_commit: end,
            },
        )
        .unwrap();
        assert_eq!(node.applied_index(), end);
        node.outbox().unwrap();
        prev = end;
    }
    let automatic = node.snapshot_index();
    assert!(automatic > 0);
    assert_eq!(node.compact().unwrap(), END);
    let disk = std::fs::metadata(group.dirs[0].path().join("raft.state"))
        .unwrap()
        .len();
    group.reopen(0);
    assert_eq!(group.nodes[0].snapshot_index(), END);
    verify(&group.nodes[0]);
    group.clock.advance(2000);
    group.nodes[0].tick().unwrap();
    group.pump();
    assert_eq!(group.nodes[0].role(), Role::Leader);
    assert_eq!(group.nodes[2].applied_index(), 0);
    let prior_chunks = group.snapshot_chunks;
    group.offline = false;
    group.clock.advance(200);
    group.nodes[0].tick().unwrap();
    group.pump();
    assert_eq!(group.nodes[2].snapshot_index(), END);
    let chunks = group.snapshot_chunks - prior_chunks;
    assert!(chunks > 1);
    let tail = group.nodes[0]
        .propose(&put("tail", "after-snapshot"))
        .unwrap();
    group.pump();
    group.reopen(2);
    let recovered = &group.nodes[2];
    assert_eq!(recovered.snapshot_index(), END);
    assert_eq!(recovered.applied_index(), tail.index());
    assert_eq!(
        recovered
            .query_local(&query("tail"))
            .unwrap()
            .unwrap()
            .endpoints,
        ["after-snapshot"]
    );
    verify(recovered);
    println!("automatic_index={automatic} snapshot_index={END} raft_state_bytes={disk} chunks={chunks} tail_index={} source_verified=1000000 follower_verified=1000000", tail.index());
    if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
        for line in status
            .lines()
            .filter(|line| line.starts_with("VmHWM:") || line.starts_with("VmRSS:"))
        {
            println!("{line}");
        }
    }
}
