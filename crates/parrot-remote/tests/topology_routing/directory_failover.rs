// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_remote::{
    raft::Role,
    roles::directory::{network::NetworkDirectory, DirCmd, DurableDirectoryStatus},
};

async fn leader(hosts: &[Option<NetworkDirectory>]) -> usize {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if let Some(index) = hosts.iter().position(|h| {
                h.as_ref()
                    .is_some_and(|h| h.handle().observation().role == Role::Leader)
            }) {
                return index;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap()
}

async fn commit(host: &NetworkDirectory, cmd: DirCmd) {
    let handle = host.handle();
    let receipt = handle.propose(&cmd).await.unwrap();
    tokio::time::timeout(Duration::from_secs(6), async {
        while handle.proposal_status(&receipt).await.unwrap() != DurableDirectoryStatus::Applied {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ordinary_reference_follows_elected_replica_and_ignores_unrelated_directory() {
    failover(&["a.test", "b.test", "c.test"]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn five_replicas_keep_business_reference_after_losing_two_nodes() {
    failover(&["a.test", "b.test", "c.test", "d.test", "e.test"]).await;
}

async fn failover(names: &[&str]) {
    let ca = pki::Pki::new();
    let config = |id: &str, role, addr| {
        let grant = (role == TopologyRole::Directory).then_some("parrot-role:directory");
        let mut config = RemoteConfig::tcp(id, Some(addr))
            .with_mtls(ca.node_with_grant(id, grant), [])
            .with_role(role);
        config.topology.mode = TopologyMode::Mesh;
        config
    };
    let storage = tempfile::tempdir().unwrap();
    for id in names.iter().copied().chain(["foreign"]) {
        std::fs::create_dir(storage.path().join(id)).unwrap();
    }
    let reservations: Vec<_> = names
        .iter()
        .map(|_| std::net::TcpListener::bind("127.0.0.1:0").unwrap())
        .collect();
    let routes: Vec<_> = names
        .iter()
        .zip(&reservations)
        .map(|(n, s)| NodeAddr::tcp(*n, s.local_addr().unwrap()))
        .collect();
    let mut hosts = Vec::new();
    for (i, socket) in reservations.into_iter().enumerate() {
        drop(socket);
        hosts.push(Some(
            NetworkDirectory::start_with_timing(
                storage.path().join(names[i]),
                "production",
                config(names[i], TopologyRole::Directory, routes[i].addr),
                routes
                    .iter()
                    .filter(|r| r.node_id != names[i])
                    .cloned()
                    .collect(),
                Arc::new(Echo::default()),
                parrot_config::directory::DirectoryTiming {
                    election_ms: 500,
                    heartbeat_ms: 60,
                    rpc_timeout_ms: 500,
                },
            )
            .await
            .unwrap(),
        ));
    }
    let first = leader(&hosts).await;
    let bind = "127.0.0.1:0".parse().unwrap();
    let mut unrelated = NetworkDirectory::start(
        storage.path().join("foreign"),
        "production",
        config("foreign.test", TopologyRole::Directory, bind),
        vec![],
        Arc::new(Echo::default()),
    )
    .await
    .unwrap();
    let old_calls = Arc::new(Echo::default());
    let new_calls = Arc::new(Echo::default());
    let poison_calls = Arc::new(Echo::default());
    let worker = |calls| {
        RemoteActorSystem::new(config("worker.test", TopologyRole::Normal, bind), calls).unwrap()
    };
    let old = worker(old_calls.clone());
    let new = worker(new_calls.clone());
    let foreign = worker(poison_calls.clone());
    let (capture, mut stream) = FrameCapture::channel(CaptureLimits::default()).unwrap();
    let recording = std::thread::spawn(move || {
        let mut requests = Vec::new();
        while let Some(event) = stream.blocking_recv() {
            if event.direction == CaptureDirection::Tx
                && event.frame.header.frame_type == frame_type::RESOLVE_Q
            {
                requests.push(event.wire.peer_node.unwrap());
            }
        }
        requests
    });
    let client = RemoteActorSystem::new(
        config("client.test", TopologyRole::Normal, bind).with_capture(capture.clone()),
        Arc::new(Echo::default()),
    )
    .unwrap();
    for sys in [&old, &new, &foreign, &client] {
        sys.start().await.unwrap();
    }
    let upsert = |w: &RemoteActorSystem| DirCmd::Upsert {
        node: "worker.test".into(),
        endpoints: vec![format!("tcp://{}", w.local_addr().unwrap())],
    };
    commit(hosts[first].as_ref().unwrap(), upsert(&old)).await;
    tokio::time::timeout(Duration::from_secs(8), async {
        while unrelated.handle().observation().role != Role::Leader {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    commit(&unrelated, upsert(&foreign)).await;
    multi_hub::connect(&client, hosts[first].as_ref().unwrap().remote()).await;
    let actor = client.remote_ref("parrot://worker.test/echo").unwrap();
    multi_hub::exchange(&actor, &old_calls, 10).await;
    for (i, host) in hosts.iter().enumerate() {
        if i != first {
            multi_hub::connect(&client, host.as_ref().unwrap().remote()).await;
        }
    }
    multi_hub::connect(&client, unrelated.remote()).await;
    let prior = client
        .links_snapshot()
        .await
        .into_iter()
        .find(|(id, _, _)| id == names[first])
        .unwrap()
        .1;
    let mut old_host = hosts[first].take().unwrap();
    let started = std::time::Instant::now();
    if names.len() == 5 {
        let mut other = hosts[(first + 1) % 5].take().unwrap();
        let (a, b) = tokio::join!(old_host.close(), other.close());
        a.unwrap();
        b.unwrap();
    } else {
        old_host.close().await.unwrap();
    }
    tokio::time::timeout(Duration::from_secs(2), prior.closed())
        .await
        .unwrap();
    let second = leader(&hosts).await;
    let election_ms = started.elapsed().as_millis();
    assert!(
        election_ms < 3000,
        "election took {election_ms}ms with 500ms election base"
    );
    assert_ne!(second, first);
    commit(hosts[second].as_ref().unwrap(), upsert(&new)).await;
    multi_hub::exchange(&actor, &new_calls, 20).await;
    let issuer = client
        .links_snapshot()
        .await
        .into_iter()
        .find(|(id, _, _)| id == names[second])
        .unwrap()
        .1;
    commit(
        hosts[second].as_ref().unwrap(),
        DirCmd::Remove {
            node: "worker.test".into(),
        },
    )
    .await;
    tokio::time::timeout(Duration::from_secs(2), async {
        while client
            .ingress
            .cached_resolve(&issuer, "worker.test", std::time::Instant::now())
            .is_some()
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(actor
        .send_with_timeout(Box::new(Ping(30)), Some(Duration::from_secs(3)))
        .await
        .is_err());
    for sys in [&client, &new, &old, &foreign] {
        sys.shutdown().await.unwrap();
    }
    for host in hosts.iter_mut().flatten() {
        host.close().await.unwrap();
    }
    unrelated.close().await.unwrap();
    capture.close();
    let requests = recording.join().unwrap();
    assert_eq!(capture.stats().lost, 0);
    assert_eq!(requests.first().unwrap(), names[first]);
    assert!(requests.contains(&names[second].to_owned()));
    assert!(!requests.iter().any(|id| id == "foreign.test"));
    for (calls, expected) in [
        (old_calls, vec![10, 11, 12]),
        (new_calls, vec![20, 21, 22]),
        (poison_calls, vec![]),
    ] {
        let mut delivered = calls.1.lock().unwrap().clone();
        delivered.sort_unstable();
        assert_eq!(delivered, expected);
    }
    eprintln!("replicas={} old={} elected={} election_ms={election_ms} queries={requests:?} old_rx=[10,11,12] new_rx=[20,21,22] foreign_rx=[] lost=0",names.len(), names[first],names[second]);
}
