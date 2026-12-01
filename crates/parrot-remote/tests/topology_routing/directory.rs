// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_remote::capture::{CaptureDirection, CaptureLimits, FrameCapture};
use parrot_remote::roles::directory::DirEntry;

#[tokio::test]
async fn committed_directory_changes_refresh_each_subscribed_business_reference() {
    committed_changes(false).await;
}

#[tokio::test]
async fn reconnected_directory_refreshes_a_missed_move_and_subscribes_to_removal() {
    committed_changes(true).await;
}

async fn committed_changes(reconnect: bool) {
    use parrot_remote::roles::directory::{
        network::NetworkDirectory, DirCmd, DurableDirectoryStatus,
    };
    let ca = pki::Pki::new();
    let config = |id: &str, role| {
        let grant = (role == TopologyRole::Directory).then_some("parrot-role:directory");
        let mut cfg = RemoteConfig::tcp(id, Some("127.0.0.1:0".parse().unwrap()))
            .with_mtls(ca.node_with_grant(id, grant), [])
            .with_role(role);
        cfg.topology.mode = TopologyMode::Mesh;
        cfg
    };
    let storage = tempfile::tempdir().unwrap();
    let (capture, mut stream) = FrameCapture::channel(CaptureLimits::default()).unwrap();
    let recording = std::thread::spawn(move || {
        let mut notices = Vec::new();
        while let Some(event) = stream.blocking_recv() {
            if event.direction == CaptureDirection::Tx
                && event.frame.header.frame_type == frame_type::INVALIDATE
            {
                let notice =
                    parrot_remote::resolve::decode_invalidate(&event.frame.payload).unwrap();
                assert_eq!(notice.key, "worker.test");
                notices.push((event.wire.peer_node.unwrap(), notice.version));
            }
        }
        notices.sort();
        notices
    });
    let mut host = NetworkDirectory::start(
        storage.path(),
        "routing",
        config("directory.test", TopologyRole::Directory).with_capture(capture.clone()),
        vec![],
        Arc::new(Echo::default()),
    )
    .await
    .unwrap();
    let handle = host.handle();
    tokio::time::timeout(Duration::from_secs(6), async {
        while handle.observation().role != parrot_remote::raft::Role::Leader {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let node = |id, calls| RemoteActorSystem::new(config(id, TopologyRole::Normal), calls).unwrap();
    let old_calls = Arc::new(Echo::default());
    let new_calls = Arc::new(Echo::default());
    let old = node("worker.test", old_calls.clone());
    let new = node("worker.test", new_calls.clone());
    let a = node("first.test", Arc::new(Echo::default()));
    let b = node("second.test", Arc::new(Echo::default()));
    for n in [&old, &new, &a, &b] {
        n.start().await.unwrap();
    }
    let mut clients = Vec::new();
    for client in [&a, &b] {
        multi_hub::connect(client, host.remote()).await;
        clients.push((
            client,
            client.links_snapshot().await.pop().unwrap().1,
            client.remote_ref("parrot://worker.test/echo").unwrap(),
        ));
    }
    let upsert = |key: &str, worker: &RemoteActorSystem| DirCmd::Upsert {
        node: key.to_owned(),
        endpoints: vec![format!("tcp://{}", worker.local_addr().unwrap())],
    };
    for (step, change) in [
        upsert("worker.test", &old),
        upsert("unrelated.test", &old),
        upsert("worker.test", &new),
        DirCmd::Remove {
            node: "worker.test".into(),
        },
    ]
    .into_iter()
    .enumerate()
    {
        if reconnect && step == 2 {
            clients[0].1.close();
            wait_disconnected(&a, "directory.test").await;
            wait_disconnected(host.remote(), "first.test").await;
        }
        let receipt = handle.propose(&change).await.unwrap();
        assert_eq!(
            handle.proposal_status(&receipt).await.unwrap(),
            DurableDirectoryStatus::Applied
        );
        if reconnect && step == 2 {
            multi_hub::connect(&a, host.remote()).await;
            clients[0].1 = a
                .links_snapshot()
                .await
                .into_iter()
                .find(|(id, _, _)| id == "directory.test")
                .unwrap()
                .1;
        }
        for (index, (client, authority, actor)) in clients.iter().enumerate() {
            let cache = || {
                client
                    .ingress
                    .cached_resolve(authority, "worker.test", std::time::Instant::now())
            };
            if step == 1 {
                assert_eq!(cache().unwrap().1, parrot_remote::cache::CacheState::Fresh);
                continue;
            }
            if step >= 2 && !(reconnect && step == 2 && index == 0) {
                tokio::time::timeout(Duration::from_secs(2), async {
                    while cache().is_some() {
                        tokio::time::sleep(Duration::from_millis(2)).await;
                    }
                })
                .await
                .expect("committed change should invalidate the previous 3600-second route");
            }
            let n = (step * 10 + index) as u64;
            let reply = actor
                .send_with_timeout(Box::new(Ping(n)), Some(Duration::from_secs(2)))
                .await;
            if step == 3 {
                assert!(reply.is_err());
            } else {
                assert_eq!(reply.unwrap().downcast_ref::<Ping>().unwrap().0, n);
            }
        }
    }
    assert_eq!(*old_calls.1.lock().unwrap(), [0, 1]);
    assert_eq!(*new_calls.1.lock().unwrap(), [20, 21]);
    for n in [&a, &b, &new, &old] {
        n.shutdown().await.unwrap();
    }
    host.close().await.unwrap();
    capture.close();
    let notices = recording.join().unwrap();
    assert_eq!(capture.stats().lost, 0);
    let mut expected = vec![
        ("first.test".into(), 4),
        ("second.test".into(), 3),
        ("second.test".into(), 4),
    ];
    if !reconnect {
        expected.insert(0, ("first.test".into(), 3));
    }
    assert_eq!(notices, expected);
    eprintln!("committed invalidations={notices:?} old=[0, 1] new=[20, 21] capture_lost=0");
}

#[derive(Default)]
struct Directory {
    first: Mutex<Option<DirEntry>>,
    entry: Mutex<Option<DirEntry>>,
    queries: AtomicUsize,
}

async fn wait_disconnected(system: &RemoteActorSystem, id: &str) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while system
            .links_snapshot()
            .await
            .iter()
            .any(|(node, _, _)| node == id)
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

async fn directory_outage(mode: TopologyMode, configured: Option<u64>, redial: bool) {
    use std::time::Instant;
    let window = Duration::from_secs(configured.unwrap_or(300));
    let ca = pki::Pki::new().with_hub("relay.test");
    let node = |id: &str, role, local: Arc<dyn LocalLookup>| {
        let tls = if role == TopologyRole::Directory {
            ca.node_with_grant(id, Some("parrot-role:directory"))
        } else {
            ca.node(id)
        };
        let mut cfg = RemoteConfig::tcp(id, Some("127.0.0.1:0".parse().unwrap()))
            .with_mtls(tls, [])
            .with_role(role);
        cfg.heartbeat_enabled = false;
        RemoteActorSystem::new(cfg, local).unwrap()
    };
    let directory = Arc::new(Directory::default());
    let authority = node("directory.test", TopologyRole::Directory, directory.clone());
    let calls = Arc::new(Echo::default());
    let worker = node("worker.test", TopologyRole::Normal, calls.clone());
    let hub = node("relay.test", TopologyRole::Hub, Arc::new(Echo::default()));
    let (capture, mut stream) = FrameCapture::channel(CaptureLimits::default()).unwrap();
    let recorder = std::thread::spawn(move || {
        let mut peers = Vec::new();
        while let Some(event) = stream.blocking_recv() {
            if event.direction == CaptureDirection::Tx
                && event.frame.header.frame_type == frame_type::ASK
                && event.frame.path == "parrot://worker.test/echo"
                && event.frame.type_key == "bin:parrot.topology.routing.Ping#v1"
            {
                peers.push(event.wire.peer_node.unwrap());
            }
        }
        peers
    });
    let mut settings = ParrotConfig::builder()
        .remote_node_id("source.test")
        .topology_mode(mode);
    settings.remote.transport.resolve_cache_stale_window_s = configured;
    let mut cfg = RemoteConfig::from_resolved(&settings.build().unwrap())
        .unwrap()
        .with_mtls(ca.node("source.test"), [])
        .with_capture(capture.clone());
    cfg.heartbeat_enabled = false;
    let source = RemoteActorSystem::new(cfg, Arc::new(Echo::default())).unwrap();
    for sys in [&source, &worker, &hub, &authority] {
        sys.start().await.unwrap();
    }
    multi_hub::connect(&worker, &hub).await;
    multi_hub::connect(&source, &hub).await;
    multi_hub::connect(&source, &authority).await;
    *directory.entry.lock().unwrap() = Some(DirEntry {
        endpoints: vec![format!("tcp://{}", worker.local_addr().unwrap())],
        version: 1,
        ttl_s: 1,
    });
    let actor = source.remote_ref("parrot://worker.test/echo").unwrap();
    let send =
        |number| actor.send_with_timeout(Box::new(Ping(number)), Some(Duration::from_secs(3)));
    let start = Instant::now();
    assert_eq!(
        send(10).await.unwrap().downcast_ref::<Ping>().unwrap().0,
        10
    );
    let fetched_by = Instant::now();
    let direct = source
        .links_snapshot()
        .await
        .into_iter()
        .find(|(id, _, _)| id == "worker.test")
        .unwrap()
        .1;
    let issuer = source
        .links_snapshot()
        .await
        .into_iter()
        .find(|(id, _, _)| id == "directory.test")
        .unwrap()
        .1;
    authority.shutdown().await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), issuer.closed())
        .await
        .unwrap();
    if redial {
        direct.close();
        wait_disconnected(&source, "worker.test").await;
        wait_disconnected(&source, "directory.test").await;
    }
    let before = start + window - Duration::from_secs(2);
    tokio::time::sleep_until(before.into()).await;
    assert_eq!(
        source
            .ingress
            .cached_resolve(&issuer, "worker.test", Instant::now())
            .unwrap()
            .1,
        parrot_remote::cache::CacheState::Stale
    );
    assert_eq!(
        send(20).await.unwrap().downcast_ref::<Ping>().unwrap().0,
        20
    );
    let last_stale = start.elapsed();
    assert!(last_stale < window);
    tokio::time::sleep_until((fetched_by + window + Duration::from_millis(100)).into()).await;
    if redial {
        let replacement = source
            .links_snapshot()
            .await
            .into_iter()
            .find(|(id, _, _)| id == "worker.test")
            .expect("stale cache should re-establish the physical worker link")
            .1;
        assert!(!direct.same_connection(&replacement));
        replacement.close();
        wait_disconnected(&source, "worker.test").await;
    } else {
        assert!(!direct.is_closed());
    }
    assert!(source
        .ingress
        .cached_resolve(&issuer, "worker.test", Instant::now())
        .is_none());
    let result = send(30).await;
    let relayed = mode == TopologyMode::Hybrid;
    if relayed {
        assert_eq!(result.unwrap().downcast_ref::<Ping>().unwrap().0, 30);
    } else {
        assert!(result.is_err());
    }
    if redial {
        assert!(!source
            .links_snapshot()
            .await
            .iter()
            .any(|(id, _, _)| id == "worker.test"));
    }
    assert_eq!(actor.is_alive().await, relayed);
    assert_eq!(directory.queries.load(Ordering::SeqCst), 1);
    let after = start.elapsed();
    let restored = node("directory.test", TopologyRole::Directory, directory.clone());
    restored.start().await.unwrap();
    multi_hub::connect(&source, &restored).await;
    assert_eq!(
        send(40).await.unwrap().downcast_ref::<Ping>().unwrap().0,
        40
    );
    assert_eq!(directory.queries.load(Ordering::SeqCst), 2);
    for sys in [&source, &restored, &worker, &hub] {
        sys.shutdown().await.unwrap();
    }
    capture.close();
    let peers = recorder.join().unwrap();
    assert_eq!(capture.stats().lost, 0);
    let expected = if relayed {
        vec!["worker.test", "worker.test", "relay.test", "worker.test"]
    } else {
        vec!["worker.test"; 3]
    };
    assert_eq!(peers, expected);
    let received = calls.1.lock().unwrap().clone();
    assert_eq!(
        received,
        if relayed {
            vec![10, 20, 30, 40]
        } else {
            vec![10, 20, 40]
        }
    );
    eprintln!(
        "{mode:?} window_s={} stale_ms={} expired_ms={} peers={peers:?} received={received:?}",
        window.as_secs(),
        last_stale.as_millis(),
        after.as_millis()
    );
}

#[tokio::test]
async fn configured_directory_outage_window_controls_business_routes() {
    tokio::join!(
        directory_outage(TopologyMode::Mesh, Some(4), false),
        directory_outage(TopologyMode::Hybrid, Some(4), false)
    );
}

#[tokio::test]
async fn directory_and_worker_disconnect_redials_only_inside_the_cache_window() {
    tokio::join!(
        directory_outage(TopologyMode::Mesh, Some(4), true),
        directory_outage(TopologyMode::Hybrid, Some(4), true)
    );
}

#[tokio::test]
#[ignore = "real 300-second Directory outage; run explicitly in federation validation"]
async fn default_directory_outage_window_controls_business_routes() {
    tokio::join!(
        directory_outage(TopologyMode::Mesh, None, false),
        directory_outage(TopologyMode::Hybrid, None, false)
    );
}
#[async_trait::async_trait]
impl LocalLookup for Directory {
    async fn lookup(&self, _: &str) -> Option<BoxedActorRef> {
        None
    }
    async fn resolve_directory(&self, key: &str, _: u64) -> Result<Option<DirEntry>, String> {
        assert_eq!(key, "worker.test");
        self.queries.fetch_add(1, Ordering::SeqCst);
        Ok(self
            .first
            .lock()
            .unwrap()
            .take()
            .or_else(|| self.entry.lock().unwrap().clone()))
    }
}

#[tokio::test]
async fn ordinary_reference_tracks_directory_migration_and_removal() {
    let ca = pki::Pki::new();
    let node = |id: &str, role, local: Arc<dyn LocalLookup>| {
        let grant = (role == TopologyRole::Directory).then_some("parrot-role:directory");
        let mut cfg = RemoteConfig::tcp(id, Some("127.0.0.1:0".parse().unwrap()))
            .with_mtls(ca.node_with_grant(id, grant), [])
            .with_role(role);
        cfg.heartbeat_enabled = false;
        cfg.topology.mode = TopologyMode::Mesh;
        RemoteActorSystem::new(cfg, local).unwrap()
    };
    let directory = Arc::new(Directory::default());
    let authority = node("directory.test", TopologyRole::Directory, directory.clone());
    let old_calls = Arc::new(Echo::default());
    let new_calls = Arc::new(Echo::default());
    let old = node("worker.test", TopologyRole::Normal, old_calls.clone());
    let new = node("worker.test", TopologyRole::Normal, new_calls.clone());
    let source = node(
        "source.test",
        TopologyRole::Normal,
        Arc::new(Echo::default()),
    );
    for n in [&authority, &old, &new, &source] {
        n.start().await.unwrap();
    }
    multi_hub::connect(&source, &authority).await;
    let peer = authority.links_snapshot().await.pop().unwrap().1;
    let install = |node: &RemoteActorSystem, version, ttl_s| {
        *directory.entry.lock().unwrap() = Some(DirEntry {
            endpoints: vec![format!("tcp://{}", node.local_addr().unwrap())],
            version,
            ttl_s,
        });
    };
    install(&old, 1, 60);
    let gone = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    *directory.first.lock().unwrap() = Some(DirEntry {
        endpoints: vec![format!("tcp://{}", gone.local_addr().unwrap())],
        version: 1,
        ttl_s: 60,
    });
    let failed_dial = tokio::spawn(async move {
        drop(gone.accept().await.unwrap());
    });
    let actor = source
        .remote_ref("parrot://worker.test/echo")
        .expect("an authorized Directory can resolve an unknown business destination");
    multi_hub::exchange(&actor, &old_calls, 10).await;
    failed_dial.await.unwrap();
    assert_eq!(directory.queries.load(Ordering::SeqCst), 2);
    install(&new, 2, 1);
    authority
        .ingress
        .invalidate_remote(&peer, "worker.test", 2)
        .await
        .unwrap();
    let src_dir = source
        .links_snapshot()
        .await
        .into_iter()
        .find(|(id, _, _)| id == "directory.test")
        .unwrap()
        .1;
    tokio::time::timeout(Duration::from_secs(2), async {
        while source
            .ingress
            .cached_resolve(&src_dir, "worker.test", std::time::Instant::now())
            .is_some()
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    multi_hub::exchange(&actor, &new_calls, 20).await;
    assert_eq!(directory.queries.load(Ordering::SeqCst), 3);
    *directory.entry.lock().unwrap() = None;
    tokio::time::sleep(Duration::from_millis(1050)).await;
    assert!(actor
        .send_with_timeout(Box::new(Ping(30)), Some(Duration::from_secs(2)))
        .await
        .is_err());
    assert_eq!(directory.queries.load(Ordering::SeqCst), 4);
    assert!(!actor.is_alive().await);
    for n in [&source, &new, &old, &authority] {
        n.shutdown().await.unwrap();
    }
    for (calls, expected) in [(old_calls, [10, 11, 12]), (new_calls, [20, 21, 22])] {
        let mut delivered = calls.1.lock().unwrap().clone();
        delivered.sort_unstable();
        assert_eq!(delivered, expected);
    }
}
