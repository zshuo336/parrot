// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_remote::{raft::ManualClock, roles::directory::DurableDirectory};
use std::os::unix::process::ExitStatusExt;

fn update(revision: u64) -> DirCmd {
    DirCmd::Upsert {
        node: "worker".into(),
        endpoints: vec![format!("{revision:04}{}", "x".repeat(1020)); 64],
    }
}

pub(super) async fn wait_for_leader(client: &DirectoryClient, peer: &NodeAddr, query: &DirQuery) {
    tokio::time::timeout(Duration::from_secs(15), async {
        while client
            .query_linearizable(peer, query, Duration::from_secs(2))
            .await
            .is_err()
        {
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .expect("packaged directory did not become leader");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn packaged_node_persists_the_selected_automatic_snapshot_policy() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let voter = "auto.test";
    let writer = "auto-writer.test";
    certificates(root, &[voter], writer);
    let transport = RemoteActorSystem::new(
        RemoteConfig::tcp(writer, None).with_mtls(
            TlsConfig {
                cert_pem: std::fs::read(root.join("auto-writer.test.pem")).unwrap(),
                key_pem: std::fs::read(root.join("auto-writer.test.key")).unwrap(),
                ca_pem: std::fs::read(root.join("ca.pem")).unwrap(),
            },
            [],
        ),
        Arc::new(Empty),
    )
    .unwrap();
    transport.start().await.unwrap();
    let client = DirectoryClient::new(transport.clone(), "auto-directory").unwrap();
    let ownership = OwnershipClient::new(transport.clone(), "auto-directory").unwrap();
    let query = DirQuery::Resolve {
        prefix_or_node: "worker".into(),
    };
    for automatic in [true, false] {
        let data = root.join(automatic.to_string());
        std::fs::create_dir(&data).unwrap();
        let reserved = cluster_ports();
        let addr = reserved[0].as_ref().unwrap().local_addr().unwrap();
        let config = root.join("node.toml");
        let mut text = format!(
            "[remote.node]\nnode_id='{voter}'\nbind='{addr}'\ntopology_role='directory'\n\
             [remote.security]\nmode='mtls'\nadmin_nodes=['{writer}']\n\
             cert_path={:?}\nkey_path={:?}\nca_path={:?}\n\
             [remote.directory]\nstorage_dir={data:?}\ngroup='auto-directory'\n\
             peers=[]\nelection_ms=200\nheartbeat_ms=80\n",
            root.join("auto.test.pem"),
            root.join("auto.test.key"),
            root.join("ca.pem"),
        );
        if !automatic {
            text.push_str("automatic_snapshots=false\n");
        }
        std::fs::write(&config, text).unwrap();
        drop(reserved);
        let mut child = start(&config);
        ready(&mut child).await;
        let route = NodeAddr::tcp(voter, addr);
        let timeout = Duration::from_secs(5);
        wait_for_leader(&client, &route, &query).await;
        let first = client
            .submit_and_wait(&route, "req-1", &update(1), timeout)
            .await
            .unwrap();
        assert!(matches!(
            first,
            DirectoryRequestStatus::Applied { revision: 1, .. }
        ));
        for i in 2..=68 {
            let status = client
                .submit_and_wait(&route, &format!("req-{i}"), &update(i), timeout)
                .await
                .unwrap();
            assert!(matches!(status,DirectoryRequestStatus::Applied{revision,..} if revision==i));
        }
        let visible = client
            .query_linearizable(&route, &query, timeout)
            .await
            .unwrap()
            .entry
            .unwrap();
        assert_eq!(visible.version, 68);
        child.kill().await.unwrap();
        assert_eq!(child.wait().await.unwrap().signal(), Some(libc::SIGKILL));
        // Suppress maintenance on the observer: only the killed CLI could have
        // created this checkpoint, even when opening a full uncompressed journal.
        let disk = DurableDirectory::open_with_automatic_snapshots(
            &data,
            "auto-directory",
            voter,
            vec![],
            Arc::new(ManualClock::new()),
            false,
        )
        .unwrap();
        assert_eq!(disk.query_local(&query).unwrap(), Some(visible));
        let checkpoint = disk.snapshot_index();
        assert_eq!(checkpoint > 0, automatic);
        drop(disk);
        let mut restarted = start(&config);
        ready(&mut restarted).await;
        wait_for_leader(&client, &route, &query).await;
        assert_eq!(
            client
                .submit(&route, "req-1", &update(1), timeout)
                .await
                .unwrap(),
            first
        );
        assert_eq!(
            client
                .submit(&route, "req-1", &update(69), timeout)
                .await
                .unwrap(),
            DirectoryRequestStatus::Conflict
        );
        assert!(matches!(
            client
                .submit_and_wait(&route, "req-69", &update(69), timeout)
                .await
                .unwrap(),
            DirectoryRequestStatus::Applied { revision: 69, .. }
        ));
        let latest = client
            .query_linearizable(&route, &query, timeout)
            .await
            .unwrap()
            .entry
            .unwrap();
        assert_eq!(latest.version, 69);
        assert_eq!(
            latest.endpoints,
            vec![format!("0069{}", "x".repeat(1020)); 64]
        );
        let claim = OwnershipCommand::Claim {
            resource: "partition".into(),
            expected: None,
        };
        let original = ownership
            .submit_and_wait(&route, "req-1", &claim, timeout)
            .await
            .unwrap();
        assert!(matches!(
            original,
            OwnershipStatus::Applied {
                outcome: OwnershipOutcome::Changed(_),
                ..
            }
        ));
        assert_eq!(
            client
                .retire_through(&route, "req-1", timeout)
                .await
                .unwrap(),
            DirectoryRequestStatus::Retired
        );
        assert_eq!(
            ownership
                .submit_and_wait(&route, "req-1", &claim, timeout)
                .await
                .unwrap(),
            original
        );
        assert_eq!(
            ownership
                .retire_through(&route, "req-1", timeout)
                .await
                .unwrap(),
            OwnershipStatus::Retired
        );
        restarted.kill().await.unwrap();
        assert_eq!(
            restarted.wait().await.unwrap().signal(),
            Some(libc::SIGKILL)
        );
        let mut recovered = start(&config);
        ready(&mut recovered).await;
        wait_for_leader(&client, &route, &query).await;
        assert_eq!(
            client
                .submit_and_wait(&route, "req-1", &update(1), timeout)
                .await
                .unwrap(),
            DirectoryRequestStatus::Retired
        );
        assert_eq!(
            ownership
                .submit_and_wait(&route, "req-1", &claim, timeout)
                .await
                .unwrap(),
            OwnershipStatus::Retired
        );
        assert_eq!(
            client
                .query_linearizable(&route, &query, timeout)
                .await
                .unwrap()
                .entry
                .unwrap(),
            latest
        );
        let seen = ownership
            .submit_and_wait(
                &route,
                "req-2",
                &OwnershipCommand::Observe {
                    resource: "partition".into(),
                },
                timeout,
            )
            .await
            .unwrap();
        assert!(
            matches!((&original,&seen), (OwnershipStatus::Applied {outcome: OwnershipOutcome::Changed(old),..},
            OwnershipStatus::Applied {outcome: OwnershipOutcome::Observed(Some(current)),..}) if old == current)
        );
        let current = ownership
            .observe(&route, "partition", timeout)
            .await
            .unwrap();
        assert_eq!(
            current, seen,
            "the fresh read observes the same applied prefix"
        );
        let value = ownership
            .read_value(&route, "partition", timeout)
            .await
            .unwrap();
        assert!(
            matches!((&original, value), (OwnershipStatus::Applied {outcome: OwnershipOutcome::Changed(old),..},
            OwnershipStatus::Applied {outcome: OwnershipOutcome::ValueObserved{ownership: Some(current),value:None},..}) if old == &current)
        );
        recovered.kill().await.unwrap();
        assert_eq!(
            recovered.wait().await.unwrap().signal(),
            Some(libc::SIGKILL)
        );
        eprintln!(
            "DIRECTORY_AUTO_NODE enabled={automatic} checkpoint={checkpoint} recovered=68 retried=1 conflict=true continued=69"
        );
    }
    transport.shutdown().await.unwrap();
}
