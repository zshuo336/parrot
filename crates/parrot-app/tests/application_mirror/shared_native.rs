// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_api::context::{ActorContext, ActorSpawnerExt};
use parrot_remote::LocalLookup;

struct TreeActor;
impl Actor for TreeActor {
    type Config = EmptyConfig;
    type Context = ThreadContext<Self>;
    fn receive_message<'a>(
        &'a mut self,
        msg: BoxedMessage,
        ctx: &'a mut Self::Context,
    ) -> BoxedFuture<'a, ActorResult<BoxedMessage>> {
        Box::pin(async move {
            if msg.is::<()>() {
                let child = ctx.spawner().spawn_factory(|| TreeActor).await?;
                return Ok(Box::new(child.path()) as BoxedMessage);
            }
            let value = msg.downcast::<Work>().unwrap().0;
            Ok(Box::new(Work(value + 1)) as BoxedMessage)
        })
    }
    fn state(&self) -> ActorState {
        ActorState::Running
    }
}
fn tree(
    engine: Arc<ThreadActorSystem>,
    path: String,
    _: Option<toml::Table>,
) -> BoxedFuture<'static, ActorResult<BoxedActorRef>> {
    Box::pin(async move {
        let actor = engine
            .spawn_at(TreeActor, &path, None, Default::default())
            .await?;
        Ok(Box::new(actor) as BoxedActorRef)
    })
}
parrot_api::message::inventory::submit! { ThreadPropsFactory { name: "app.shared-tree", spawn: tree } }

async fn ask(peer: &Host, path: &str, n: u64) -> ActorResult<u64> {
    let actor = peer
        .remote
        .remote_ref(&format!("parrot://shared.test{path}"))
        .unwrap();
    Ok(actor
        .send_with_timeout(Box::new(Work(n)), Some(Duration::from_secs(3)))
        .await?
        .downcast::<Work>()
        .unwrap()
        .0)
}

#[tokio::test]
async fn only_owned_children_activate_a_manifest_source_prefix() {
    let mut app = manifest();
    app.components[0].artifact = parrot_app::ArtifactRef::Props {
        factory: "app.shared-tree".into(),
    };
    let mut host = Host::new();
    host.remote.start().await.unwrap();
    host.assemble(&app).await.unwrap();
    let child = host
        .engine
        .get_actor_ref("/user/primary")
        .unwrap()
        .send(Box::new(()))
        .await
        .unwrap()
        .downcast::<String>()
        .unwrap();
    let other = "/user/primary/independent";
    let independent = tree(host.engine.clone(), other.into(), None).await.unwrap();
    let peer = Host::new();
    peer.remote.start().await.unwrap();
    let node = &host.remote.config.node_id;
    peer.remote
        .connect(&NodeAddr::tcp(node, host.remote.local_addr().unwrap()))
        .await
        .unwrap();
    for (path, value) in [(child.as_str(), 31), (other, 37)] {
        let actor = peer
            .remote
            .remote_ref(&format!("parrot://{node}{path}"))
            .unwrap();
        let reply = actor.send(Box::new(Work(value))).await.unwrap();
        assert_eq!(reply.downcast::<Work>().unwrap().0, value + 1);
    }
    assert_eq!(
        host.context.mirror_stats("/user/primary").unwrap().enqueued,
        1
    );
    assert_eq!(host.expect_count("/user/shadow", 1).await[0].value, 31);
    independent.stop().await.unwrap();
    peer.close().await;
    host.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn draining_one_shared_tree_closes_only_its_owned_ingress() {
    let ts = ThreadActorSystem::shared(Default::default());
    let lookup = Arc::new(ApplicationLookup {
        ts: ts.clone(),
        routes: Arc::new(GatewayRoutes::default()),
    });
    let remote = RemoteActorSystem::new(
        RemoteConfig::tcp("shared.test", Some("127.0.0.1:0".parse().unwrap())),
        lookup.clone(),
    )
    .unwrap();
    remote.start().await.unwrap();
    let endpoint = NodeAddr::tcp("shared.test", remote.local_addr().unwrap());
    let spawner = ThreadPropsSpawner::with_remote(ts.clone(), remote.clone());
    let deployer = LocalDeployer {
        topology: &LocalTopology,
        gateway_factory: &NoGateway,
        parrot_spawner: &spawner,
    };
    let mut apps = Vec::new();
    for name in ["orders", "returns"] {
        let manifest = AppManifest::from_toml(&format!("name = '{name}'\nversion = '1.0.0'\n[[components]]\nname = '{name}'\nengine = 'parrot'\nartifact = {{ Props = {{ factory = 'app.shared-tree' }} }}")).unwrap();
        let mut app = AssemblingContext::new();
        app.assemble(
            &plan(&manifest, &LocalTopology).unwrap(),
            &deployer,
            &manifest,
            &Default::default(),
        )
        .await
        .unwrap();
        apps.push(app);
    }
    let root = "/user/orders";
    let sibling = "/user/returns";
    let independent = "/user/orders/independent";
    let _independent = tree(ts.clone(), independent.into(), None).await.unwrap();
    let child = *apps[0]
        .component_ref("orders")
        .unwrap()
        .send(Box::new(()))
        .await
        .unwrap()
        .downcast::<String>()
        .unwrap();
    let grandchild = *ts
        .get_actor_ref(&child)
        .unwrap()
        .send(Box::new(()))
        .await
        .unwrap()
        .downcast::<String>()
        .unwrap();
    let tree_paths = [root, child.as_str(), grandchild.as_str()];
    let first = Host::new();
    first.remote.start().await.unwrap();
    first.remote.connect(&endpoint).await.unwrap();
    let mut retained = Vec::new();
    for path in tree_paths {
        assert_eq!(ask(&first, path, 36).await.unwrap(), 37);
        retained.push(lookup.lookup(path).await.unwrap());
    }
    let pending = retained[2].send(Box::new(Work(40)));
    apps[0].drain(&deployer).await.unwrap();
    // Both assemblies and all workers still exist while ingress is closed.
    assert!(ts.get_actor_ref(&grandchild).unwrap().is_alive().await);
    let second = Host::new();
    second.remote.start().await.unwrap();
    second.remote.connect(&endpoint).await.unwrap();
    for peer in [&first, &second] {
        for path in tree_paths {
            let outcome = ask(peer, path, 40).await;
            assert!(
                matches!(
                    outcome,
                    Err(parrot_api::errors::ActorError::ActorNotFound(_))
                ),
                "drained tree still answered over TCP at {path}: {outcome:?}"
            );
        }
        for path in [sibling, independent] {
            assert_eq!(ask(peer, path, 40).await.unwrap(), 41);
        }
    }
    assert!(pending.await.is_err());
    for actor in &retained {
        assert!(actor.deliver(Box::new(Work(43))).await.is_err());
    }
    apps[0].teardown(&deployer).await.unwrap();
    let _replacement = tree(ts.clone(), root.into(), None).await.unwrap();
    assert_eq!(ask(&first, root, 43).await.unwrap(), 44);
    assert!(retained[0].send(Box::new(Work(44))).await.is_err());
    apps[1].teardown(&deployer).await.unwrap();
    first.close().await;
    second.close().await;
    remote.shutdown().await.unwrap();
    ts.shutdown_internal().await.unwrap();
}

fn paused_tree(
    engine: Arc<ThreadActorSystem>,
    path: String,
    config: Option<toml::Table>,
) -> BoxedFuture<'static, ActorResult<BoxedActorRef>> {
    Box::pin(async move {
        let config = config.unwrap();
        let directory = std::path::PathBuf::from(config["directory"].as_str().unwrap());
        let actor = if config.get("spawn_task").and_then(toml::Value::as_bool) == Some(true) {
            tokio::spawn(tree(engine, path, None)).await.unwrap()?
        } else {
            tree(engine, path, None).await?
        };
        std::fs::write(directory.join("published"), []).unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while !directory.join("release").exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        Ok(actor)
    })
}
parrot_api::message::inventory::submit! { ThreadPropsFactory { name: "app.paused-tree", spawn: paused_tree } }

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_cross_task_factory_keeps_its_root_binding_until_retirement() {
    let disk = tempfile::tempdir().unwrap();
    let ts = ThreadActorSystem::shared(Default::default());
    let spawner = ThreadPropsSpawner::new(ts.clone());
    let deployer = LocalDeployer {
        topology: &LocalTopology,
        gateway_factory: &NoGateway,
        parrot_spawner: &spawner,
    };
    let mut manifest = AppManifest::from_toml("name='startup'\nversion='1.0.0'\n[[components]]\nname='orders'\nengine='parrot'\nartifact={Props={factory='app.paused-tree'}}").unwrap();
    manifest.components[0].config = Some(toml::Table::from_iter([
        ("directory".into(), disk.path().to_str().unwrap().into()),
        ("spawn_task".into(), true.into()),
    ]));
    let plan = plan(&manifest, &LocalTopology).unwrap();
    let config = Default::default();
    let mut app = AssemblingContext::new();
    let mut startup = Box::pin(app.assemble(&plan, &deployer, &manifest, &config));
    tokio::select! {
        result = &mut startup => panic!("factory returned before release: {result:?}"),
        result = tokio::time::timeout(Duration::from_secs(5), async {
            while !disk.path().join("published").exists() { tokio::time::sleep(Duration::from_millis(5)).await; }
        }) => result.unwrap(),
    }
    let path = "/user/orders";
    let (_, gate) = ts.inbound_actor(path).unwrap();
    assert!(gate.is_open());
    drop(startup);
    app.teardown(&deployer).await.unwrap();
    assert!(!gate.is_open());
    std::fs::write(disk.path().join("release"), []).unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while ts.get_actor_ref(path).is_some() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert!(!gate.is_open());
    ts.shutdown_internal().await.unwrap();
}

#[tokio::test]
async fn release_only_unbinds_unconfirmed_factory_identities() {
    use std::sync::atomic::AtomicBool;
    let ts = ThreadActorSystem::shared(Default::default());
    let paths = vec!["/user/first".to_owned(), "/user/second".to_owned()];
    let flag = Arc::new(AtomicBool::new(false));
    let reservation = ts.reserve_inbound_roots(&paths, flag.clone()).unwrap();
    assert!(ts.reserve_inbound_roots(&paths, flag).is_err());
    let first = tree(ts.clone(), paths[0].clone(), None).await.unwrap();
    let (_, original) = ts.inbound_actor(&paths[0]).unwrap();
    let _other = tree(ts.clone(), paths[1].clone(), None).await.unwrap();
    let (_, other) = ts.inbound_actor(&paths[1]).unwrap();
    assert!(!original.is_open() && !other.is_open());
    reservation.confirm(0, &*first).unwrap();
    first.stop().await.unwrap();
    let _replacement = tree(ts.clone(), paths[0].clone(), None).await.unwrap();
    let (_, replacement) = ts.inbound_actor(&paths[0]).unwrap();
    assert!(replacement.is_open());
    let next_flag = Arc::new(AtomicBool::new(false));
    let successor = ts
        .reserve_inbound_roots(&paths[..1], next_flag.clone())
        .unwrap();
    assert!(reservation.confirm(0, &*first).is_err());
    drop(reservation);
    assert!(ts.reserve_inbound_roots(&paths[..1], next_flag).is_err());
    successor.confirm(0, &*first).unwrap();
    assert!(!original.is_open());
    assert!(replacement.is_open() && other.is_open());
    ts.shutdown_internal().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancelled_start_closes_a_tree_which_the_factory_has_not_returned() {
    let disk = tempfile::tempdir().unwrap();
    let ts = ThreadActorSystem::shared(Default::default());
    let lookup = Arc::new(ApplicationLookup {
        ts: ts.clone(),
        routes: Arc::new(GatewayRoutes::default()),
    });
    let remote = RemoteActorSystem::new(
        RemoteConfig::tcp("shared.test", Some("127.0.0.1:0".parse().unwrap())),
        lookup.clone(),
    )
    .unwrap();
    remote.start().await.unwrap();
    let first = Host::new();
    first.remote.start().await.unwrap();
    first
        .remote
        .connect(&NodeAddr::tcp("shared.test", remote.local_addr().unwrap()))
        .await
        .unwrap();
    let spawner = ThreadPropsSpawner::with_remote(ts.clone(), remote.clone());
    let deployer = LocalDeployer {
        topology: &LocalTopology,
        gateway_factory: &NoGateway,
        parrot_spawner: &spawner,
    };
    let mut app = AssemblingContext::new();
    let mut manifest = AppManifest::from_toml("name='startup'\nversion='1.0.0'\n[[components]]\nname='orders'\nengine='parrot'\nartifact={Props={factory='app.paused-tree'}}").unwrap();
    manifest.components[0].config = Some(toml::Table::from_iter([(
        "directory".into(),
        disk.path().to_str().unwrap().into(),
    )]));
    let plan = plan(&manifest, &LocalTopology).unwrap();
    let config = Default::default();
    let mut startup = Box::pin(app.assemble(&plan, &deployer, &manifest, &config));
    tokio::select! {
        result = &mut startup => panic!("factory returned before release: {result:?}"),
        result = tokio::time::timeout(Duration::from_secs(5), async {
            while !disk.path().join("published").exists() { tokio::time::sleep(Duration::from_millis(5)).await; }
        }) => result.unwrap(),
    }
    let root = "/user/orders";
    let child = *ts
        .get_actor_ref(root)
        .unwrap()
        .send(Box::new(()))
        .await
        .unwrap()
        .downcast::<String>()
        .unwrap();
    let retained = lookup.lookup(&child).await.unwrap();
    assert_eq!(ask(&first, root, 36).await.unwrap(), 37);
    drop(startup);
    app.teardown(&deployer).await.unwrap();
    let wire = ask(&first, &child, 40).await;
    let old = retained.deliver(Box::new(Work(40))).await;
    std::fs::write(disk.path().join("release"), []).unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while ts.get_actor_ref(root).is_some() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert!(
        matches!(wire, Err(parrot_api::errors::ActorError::ActorNotFound(_))) && old.is_err(),
        "unclaimed factory tree answered after teardown: wire={wire:?}, retained={old:?}"
    );
    first.close().await;
    remote.shutdown().await.unwrap();
    ts.shutdown_internal().await.unwrap();
}
