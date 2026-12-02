// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_remote::roles::directory::{
    membership::{MembershipOperation, MembershipStatus},
    network::NetworkDirectoryError,
};
use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

const TIMEOUT: Duration = Duration::from_secs(4);
async fn until(
    client: &DirectoryClient,
    route: &NodeAddr,
    test: impl Fn(&MembershipStatus) -> bool,
) -> MembershipStatus {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Ok(status) = client
                .membership(route, MembershipOperation::Observe, TIMEOUT)
                .await
            {
                if test(&status) {
                    return status;
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("expected membership observation")
}
async fn cli(config: &Path, target: &str, args: &[&str]) -> MembershipStatus {
    let output = tokio::time::timeout(
        Duration::from_secs(30),
        Command::new(env!("CARGO_BIN_EXE_parrot-membership"))
            .arg(config)
            .args(["migration", target])
            .args(args)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mtls_client_changes_voters_across_outage_and_original_disk_restart() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let names = ["joint-a.test", "joint-b.test", "joint-c.test"];
    let writer = "joint-admin.test";
    // Two authorized identities allow the CLI and the independent application
    // client to hold separate authenticated connections throughout the test.
    let cli_id = "joint-cli.test";
    let outsider = "joint-observer.test";
    certificates_for_clients(root, &names, &[writer, cli_id, outsider]);
    let mut reserved = cluster_ports();
    let ports: Vec<_> = reserved
        .iter()
        .map(|s| s.as_ref().unwrap().local_addr().unwrap())
        .collect();
    let routes: Vec<_> = (0..3)
        .map(|i| format!("tcp://{}@{}", names[i], ports[i]))
        .collect();
    let security = |id: &str| {
        format!("[remote.security]\nmode='mtls'\ncert_path={:?}\nkey_path={:?}\nca_path={:?}\nadmin_nodes={:?}\n",root.join(format!("{id}.pem")),root.join(format!("{id}.key")),root.join("ca.pem"),[writer,cli_id])
    };
    let mut configs = Vec::new();
    for i in 0..3 {
        let data = root.join(names[i]);
        std::fs::create_dir(&data).unwrap();
        let peers: Vec<_> = routes
            .iter()
            .enumerate()
            .filter(|(j, _)| *j != i)
            .map(|(_, s)| s)
            .collect();
        let cfg = root.join(format!("{i}.toml"));
        std::fs::write(&cfg,format!("[remote.node]\nnode_id={:?}\nbind={:?}\ntopology_role='directory'\n{}[remote.directory]\ngroup='migration'\nstorage_dir={:?}\npeers={:?}\ninitial_voters={:?}\nelection_ms=650\nheartbeat_ms=80\nrpc_timeout_ms=1000\n",names[i],ports[i].to_string(),security(names[i]),data,peers,[names[0]])).unwrap();
        configs.push(cfg);
    }
    let admin = root.join(OsStr::from_bytes(b"admin-\xff.toml"));
    std::fs::write(
        &admin,
        format!("[remote.node]\nnode_id={cli_id:?}\n{}", security(cli_id)),
    )
    .unwrap();
    let fixed = root.join("old.toml");
    let old_config = std::fs::read_to_string(&configs[0]).unwrap();
    let mut old_config = old_config
        .lines()
        .filter(|s| !s.starts_with("initial_voters=") && !s.starts_with("peers="))
        .collect::<Vec<_>>()
        .join("\n");
    old_config.push_str("\npeers=[]\n");
    std::fs::write(&fixed, old_config).unwrap();
    drop(reserved[0].take());
    let mut old_process = start(&fixed);
    ready(&mut old_process).await;
    let transport = RemoteActorSystem::new(
        RemoteConfig::tcp(writer, None).with_mtls(
            TlsConfig {
                ca_pem: std::fs::read(root.join("ca.pem")).unwrap(),
                key_pem: std::fs::read(root.join(format!("{writer}.key"))).unwrap(),
                cert_pem: std::fs::read(root.join(format!("{writer}.pem"))).unwrap(),
            },
            [],
        ),
        Arc::new(Empty),
    )
    .unwrap();
    transport.start().await.unwrap();
    let client = DirectoryClient::new(transport.clone(), "migration").unwrap();
    let peers: Vec<_> = (0..3).map(|i| NodeAddr::tcp(names[i], ports[i])).collect();
    let fixed_view = until(&client, &peers[0], |v| v.is_leader).await;
    assert!(fixed_view.configuration.is_none());
    let command = DirCmd::Upsert {
        node: "worker".into(),
        endpoints: vec!["mem://original".into()],
    };
    let receipt = client
        .submit_and_wait(&peers[0], "before", &command, TIMEOUT)
        .await
        .unwrap();
    let migration = root.join(OsStr::from_bytes(b"migration-\xfe.toml"));
    std::fs::copy(&configs[0], &migration).unwrap();
    let locked = Command::new(env!("CARGO_BIN_EXE_parrot-membership"))
        .arg("migrate")
        .arg(&migration)
        .output()
        .await
        .unwrap();
    assert!(
        !locked.status.success() && String::from_utf8_lossy(&locked.stderr).contains("owner lock"),
        "{locked:?}"
    );
    old_process.kill().await.unwrap();
    for expected in [true, false] {
        let result = Command::new(env!("CARGO_BIN_EXE_parrot-membership"))
            .arg("migrate")
            .arg(&migration)
            .output()
            .await
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&result.stdout).unwrap()["converted"],
            expected
        );
    }
    let mut nodes = Vec::new();
    for cfg in &configs[..2] {
        if cfg == &configs[1] {
            drop(reserved[1].take());
        }
        let mut child = start(cfg);
        ready(&mut child).await;
        nodes.push(child);
    }
    let old = until(&client, &peers[0], |v| {
        v.is_leader && v.configuration.is_some()
    })
    .await;
    let unauthorized = root.join("observer.toml");
    std::fs::write(
        &unauthorized,
        format!(
            "[remote.node]\nnode_id={outsider:?}\n{}",
            security(outsider)
        ),
    )
    .unwrap();
    let denied = Command::new(env!("CARGO_BIN_EXE_parrot-membership"))
        .arg(&unauthorized)
        .args([
            "migration",
            &routes[0],
            "begin",
            &old.version.term.to_string(),
            &old.version.index.to_string(),
            names[1],
        ])
        .output()
        .await
        .unwrap();
    assert!(!denied.status.success());
    assert!(
        String::from_utf8_lossy(&denied.stderr).contains("Forbidden"),
        "{denied:?}"
    );
    assert_eq!(
        client
            .submit_and_wait(&peers[0], "before", &command, TIMEOUT)
            .await
            .unwrap(),
        receipt
    );
    let offered = cli(
        &admin,
        &routes[0],
        &[
            "begin",
            &old.version.term.to_string(),
            &old.version.index.to_string(),
            names[1],
            names[2],
        ],
    )
    .await;
    assert!(offered.applied_index < offered.version.index);
    let joint = until(&client, &peers[1], |v| {
        v.configuration
            .as_ref()
            .is_some_and(|c| c.incoming().is_some())
    })
    .await;
    assert!(joint.applied_index < joint.version.index);
    let query = DirQuery::Resolve {
        prefix_or_node: "worker".into(),
    };
    assert!(matches!(
        client
            .query_linearizable(&peers[0], &query, Duration::from_millis(400))
            .await,
        Err(NetworkDirectoryError::Timeout)
    ));
    drop(reserved[2].take());
    // A server with the correct certificate and address but another bootstrap
    // electorate must not count as the missing joint voter.
    let foreign_dir = root.join("foreign");
    std::fs::create_dir(&foreign_dir).unwrap();
    let alternate = root.join("foreign.toml");
    let text = std::fs::read_to_string(&configs[2])
        .unwrap()
        .replace(
            &format!("initial_voters={:?}", [names[0]]),
            &format!("initial_voters={:?}", [names[1]]),
        )
        .replace(
            &format!("storage_dir={:?}", root.join(names[2])),
            &format!("storage_dir={foreign_dir:?}"),
        );
    std::fs::write(&alternate, text).unwrap();
    let mut foreign = start(&alternate);
    ready(&mut foreign).await;
    until(&client, &peers[2], |v| {
        v.configuration
            .as_ref()
            .is_some_and(|c| c.voters() == [names[1]])
    })
    .await;
    assert!(matches!(
        client
            .query_linearizable(&peers[0], &query, Duration::from_millis(700))
            .await,
        Err(NetworkDirectoryError::Timeout)
    ));
    assert!(
        client
            .membership(&peers[0], MembershipOperation::Observe, TIMEOUT)
            .await
            .unwrap()
            .applied_index
            < offered.version.index
    );
    foreign.kill().await.unwrap();
    let mut third = start(&configs[2]);
    ready(&mut third).await;
    nodes.push(third);
    until(&client, &peers[0], |v| {
        v.applied_index >= offered.version.index
    })
    .await;
    assert!(matches!(
        client
            .membership(
                &peers[0],
                MembershipOperation::Finish {
                    expected: old.version
                },
                TIMEOUT
            )
            .await,
        Err(NetworkDirectoryError::Invalid(_))
    ));
    let final_config = cli(
        &admin,
        &routes[0],
        &[
            "finish",
            &offered.version.term.to_string(),
            &offered.version.index.to_string(),
        ],
    )
    .await;
    assert!(final_config.configuration.unwrap().incoming().is_none());
    until(&client, &peers[0], |v| {
        !v.is_leader && v.applied_index >= final_config.version.index
    })
    .await;
    for child in &mut nodes {
        child.kill().await.unwrap();
    }
    nodes.clear();
    for cfg in &configs {
        let mut child = start(cfg);
        ready(&mut child).await;
        nodes.push(child);
    }
    until(&client, &peers[0], |v| {
        !v.is_leader
            && v.applied_index >= final_config.version.index
            && v.configuration
                .as_ref()
                .is_some_and(|c| c.voters() == &names[1..])
    })
    .await;
    let leader = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            for (i, peer) in peers.iter().enumerate().skip(1) {
                if client
                    .membership(peer, MembershipOperation::Observe, TIMEOUT)
                    .await
                    .is_ok_and(|s| s.is_leader)
                {
                    return i;
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        client
            .query_linearizable(&peers[leader], &query, TIMEOUT)
            .await
            .unwrap()
            .entry
            .unwrap()
            .endpoints,
        ["mem://original"]
    );
    assert_eq!(
        client
            .submit_and_wait(&peers[leader], "before", &command, TIMEOUT)
            .await
            .unwrap(),
        receipt
    );
    assert!(matches!(
        client
            .submit_and_wait(&peers[0], "removed", &command, TIMEOUT)
            .await,
        Err(NetworkDirectoryError::NotLeader(_))
    ));
    for child in &mut nodes {
        child.kill().await.unwrap();
    }
    transport.shutdown().await.unwrap();
}
