// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_remote::roles::directory::DirEntry;

#[derive(Default)]
struct Directory {
    first: Mutex<Option<DirEntry>>,
    entry: Mutex<Option<DirEntry>>,
    queries: AtomicUsize,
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
