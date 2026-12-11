// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_remote::{
    raft::{LogEntry, ManualClock, RaftRpc},
    roles::directory::{directory_command_digest, DurableDirectory},
};
use std::{net::Ipv4Addr, path::PathBuf, time::Instant};

const NAMES: [&str; 3] = ["million-a.test", "million-b.test", "million-c.test"];
const WRITER: &str = "million-writer.test";
const GROUP: &str = "million-directory";
const BORDERS: u64 = 50;
const NODES: u64 = 1_000_000;
const PER_BORDER: u64 = NODES / BORDERS;
const END: u64 = NODES + BORDERS;
const RPC: Duration = Duration::from_secs(5);

fn disk(root: &Path, id: &str) -> DurableDirectory {
    let peers = NAMES
        .iter()
        .copied()
        .filter(|name| *name != id)
        .map(String::from)
        .collect();
    DurableDirectory::open_with_automatic_snapshots(
        root.join(id),
        GROUP,
        id,
        peers,
        Arc::new(ManualClock::new()),
        false,
    )
    .unwrap()
}

// Only A gets a seed. B and C can obtain the compacted prefix only by Raft replication.
fn seed(root: &Path) {
    let mut node = disk(root, NAMES[0]);
    node.set_compressed_snapshots(true);
    let mut previous = 0;
    while previous < END {
        let end = (previous + 8192).min(END);
        let entries = (previous + 1..=end)
            .map(|index| {
                let cmd = if index <= BORDERS {
                    let cluster = index - 1;
                    DirCmd::BorderDeclare {
                        prefix: format!("parrot://fed/c{cluster}/"),
                        node: format!("fed/c{cluster}/n0"),
                    }
                } else {
                    let i = index - BORDERS - 1;
                    let host = i + 1;
                    DirCmd::Upsert {
                        node: format!("fed/c{}/n{}", i / PER_BORDER, i % PER_BORDER),
                        endpoints: vec![format!(
                            "tcp://10.{}.{}.{}:7",
                            host >> 16,
                            host >> 8 & 255,
                            host & 255
                        )],
                    }
                };
                LogEntry {
                    index,
                    term: 7,
                    cmd: cmd.encode().unwrap(),
                }
            })
            .collect();
        node.step(
            NAMES[1].into(),
            RaftRpc::AppendEntries {
                term: 7,
                leader: NAMES[1].into(),
                prev_log_index: previous,
                prev_log_term: if previous == 0 { 0 } else { 7 },
                entries,
                leader_commit: end,
            },
        )
        .unwrap();
        assert_eq!(node.applied_index(), end);
        node.outbox().unwrap();
        // With automatic snapshots disabled, keep the seed journal within its capacity.
        if end - node.snapshot_index() >= 32_768 || end == END {
            assert_eq!(node.compact().unwrap(), end);
        }
        previous = end;
    }
}

fn configure(root: &Path, addresses: &[std::net::SocketAddr]) -> Vec<PathBuf> {
    let mut configs = Vec::new();
    for (i, id) in NAMES.iter().enumerate() {
        let dir = root.join(id);
        std::fs::create_dir(&dir).unwrap();
        let peers: Vec<_> = NAMES
            .iter()
            .copied()
            .zip(addresses)
            .filter(|(other, _)| other != id)
            .map(|(other, addr)| format!("tcp://{other}@{addr}"))
            .collect();
        let path = root.join(format!("{id}.toml"));
        let bind = addresses[i].to_string();
        let cert = root.join(format!("{id}.pem"));
        let key = root.join(format!("{id}.key"));
        let ca = root.join("ca.pem");
        let election_ms = if i == 0 { 1000 } else { 8000 };
        let config = format!(
            r#"[remote.node]
node_id={id:?}
bind={bind:?}
topology_role="directory"
[remote.security]
mode="mtls"
admin_nodes=[{WRITER:?}]
cert_path={cert:?}
key_path={key:?}
ca_path={ca:?}
[remote.directory]
group={GROUP:?}
storage_dir={dir:?}
peers={peers:?}
compressed_snapshots=true
election_ms={election_ms}
heartbeat_ms=100
rpc_timeout_ms=4000
"#
        );
        std::fs::write(&path, config).unwrap();
        configs.push(path);
    }
    configs
}

async fn wait_receipt(
    client: &DirectoryClient,
    route: &NodeAddr,
    id: &str,
    cmd: &DirCmd,
    expected: &DirectoryRequestStatus,
) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(75);
    let digest = directory_command_digest(cmd).unwrap();
    loop {
        let result = client.status(route, id, digest, RPC).await;
        if result.as_ref().ok() == Some(expected) {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "{route:?} did not apply {id}: {result:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[cfg(target_os = "linux")]
fn report_memory(label: &str, child: &Child) {
    let pid = child.id().unwrap();
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
    for field in ["VmRSS:", "VmHWM:"] {
        let line = status.lines().find(|line| line.starts_with(field)).unwrap();
        println!("DIRECTORY_PROCESS_MEMORY node={label} pid={pid} {line}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "three mTLS node processes and one million durable records"]
async fn million_entries_cross_process_snapshot_and_restart() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    certificates(root, &NAMES, WRITER);
    let mut reserved = cluster_ports();
    let addrs: Vec<_> = reserved
        .iter()
        .map(|r| r.as_ref().unwrap().local_addr().unwrap())
        .collect();
    let configs = configure(root, &addrs);
    seed(root);
    assert!(std::fs::read_dir(root.join(NAMES[2]))
        .unwrap()
        .next()
        .is_none());
    let transport = RemoteActorSystem::new(
        RemoteConfig::tcp(WRITER, None).with_mtls(
            TlsConfig {
                cert_pem: std::fs::read(root.join(format!("{WRITER}.pem"))).unwrap(),
                key_pem: std::fs::read(root.join(format!("{WRITER}.key"))).unwrap(),
                ca_pem: std::fs::read(root.join("ca.pem")).unwrap(),
            },
            [],
        ),
        Arc::new(Empty),
    )
    .unwrap();
    transport.start().await.unwrap();
    let client = DirectoryClient::new(transport.clone(), GROUP).unwrap();
    let route = |i: usize| NodeAddr::tcp(NAMES[i], addrs[i]);
    let mut children = Vec::new();
    for i in 0..2 {
        drop(reserved[i].take());
        children.push(start(&configs[i]));
    }
    for child in &mut children {
        ready(child).await;
    }
    automatic::wait_for_leader(
        &client,
        &route(0),
        &DirQuery::Resolve {
            prefix_or_node: "fed/c0/n0".into(),
        },
    )
    .await;
    let marker = |s: &str| DirCmd::Upsert {
        node: "checkpoint-tail".into(),
        endpoints: vec![s.into()],
    };
    let before = marker("before-join");
    let after = marker("after-join");
    let first = client
        .submit_and_wait(&route(0), "before", &before, RPC)
        .await
        .unwrap();
    assert!(matches!(first,DirectoryRequestStatus::Applied{revision,..} if revision==END+1));
    wait_receipt(&client, &route(1), "before", &before, &first).await;
    let join = Instant::now();
    drop(reserved[2].take());
    let mut follower = start(&configs[2]);
    ready(&mut follower).await;
    wait_receipt(&client, &route(2), "before", &before, &first).await;
    let join_ms = join.elapsed().as_millis();
    let last = client
        .submit_and_wait(&route(0), "after", &after, RPC)
        .await
        .unwrap();
    let DirectoryRequestStatus::Applied {
        index: tail,
        revision,
        ..
    } = last
    else {
        panic!("tail: {last:?}")
    };
    assert_eq!(revision, END + 2);
    wait_receipt(&client, &route(2), "after", &after, &last).await;
    #[cfg(target_os = "linux")]
    {
        report_memory("leader", &children[0]);
        report_memory("quorum-peer", &children[1]);
        report_memory("late-peer", &follower);
    }
    follower.kill().await.unwrap();
    // With both peers stopped, the restarted follower must read the original local receipts.
    for child in &mut children {
        child.kill().await.unwrap();
    }
    let data = root.join(NAMES[2]);
    let installed = root.join("installed-disk");
    std::fs::rename(&data, &installed).unwrap();
    std::fs::create_dir(&data).unwrap();
    let mut empty = start(&configs[2]);
    ready(&mut empty).await;
    for (id, command) in [("before", &before), ("after", &after)] {
        wait_receipt(
            &client,
            &route(2),
            id,
            command,
            &DirectoryRequestStatus::Unknown,
        )
        .await;
    }
    empty.kill().await.unwrap();
    std::fs::rename(&data, root.join("control-disk")).unwrap();
    std::fs::rename(installed, data).unwrap();
    let mut restarted = start(&configs[2]);
    ready(&mut restarted).await;
    wait_receipt(&client, &route(2), "before", &before, &first).await;
    wait_receipt(&client, &route(2), "after", &after, &last).await;
    #[cfg(target_os = "linux")]
    report_memory("isolated-restart", &restarted);
    restarted.kill().await.unwrap();
    transport.shutdown().await.unwrap();

    let recovered = disk(root, NAMES[2]);
    assert_eq!(recovered.snapshot_index(), END);
    assert_eq!(recovered.applied_index(), tail);
    let resolve = |key: String| {
        recovered
            .query_local(&DirQuery::Resolve {
                prefix_or_node: key,
            })
            .unwrap()
            .unwrap()
    };
    assert_eq!(resolve("checkpoint-tail".into()).endpoints, ["after-join"]);
    for i in (0..NODES).rev() {
        let c = i / PER_BORDER;
        let key = format!("fed/c{c}/n{}", i % PER_BORDER);
        let record = resolve(key.clone());
        let ip = Ipv4Addr::from(0x0a000001 + i as u32);
        assert_eq!(record.endpoints, [format!("tcp://{ip}:7")], "{key}");
        assert_eq!(
            (record.version, record.ttl_s),
            (BORDERS + i + 1, 3600),
            "{key}"
        );
        let border = recovered
            .query_local(&DirQuery::BorderFor {
                prefix: format!("parrot://{key}"),
            })
            .unwrap()
            .unwrap();
        assert_eq!(border.endpoints, [format!("parrot://fed/c{c}/n0")]);
    }
    println!("DIRECTORY_MILLION_MTLS nodes={NODES} borders={BORDERS} checked={NODES} snapshot={END} tail={tail} empty_unknown=2 offline_receipts=2 join_ms={join_ms}");
}
