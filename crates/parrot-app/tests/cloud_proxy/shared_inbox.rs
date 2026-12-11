// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_remote::durable::{InboxError, OutboxConfig};

const KEY: &str = "bin:deploy::NInc#v1";

pub(super) async fn open_box(
    dir: &std::path::Path,
    client: &Arc<RemoteActorSystem>,
    endpoint: &NodeAddr,
    path: &str,
) -> DurableOutbox {
    DurableOutbox::open(
        dir,
        client,
        endpoint.clone(),
        path,
        "stream",
        OutboxConfig {
            transactional: true,
            ..Default::default()
        },
    )
    .await
    .unwrap()
}

async fn submit(outbox: &DurableOutbox, n: u64) -> u64 {
    let bytes = parrot_api::message::serde_remote_serialize(&n).unwrap();
    outbox.handle().enqueue(KEY, &bytes).await.unwrap()
}

async fn accepted(outbox: &DurableOutbox, n: u64) {
    let sequence = submit(outbox, n).await;
    tokio::time::timeout(
        Duration::from_secs(10),
        outbox.handle().wait_acked(sequence),
    )
    .await
    .unwrap()
    .unwrap();
}

async fn rejected(outbox: &DurableOutbox, last_acked: u64) {
    assert_eq!(submit(outbox, 100).await, last_acked + 1);
    wait_rejected(outbox, last_acked).await;
}

pub(super) async fn wait_rejected(outbox: &DurableOutbox, last_acked: u64) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let state = outbox.handle().status();
            assert_eq!(
                state.last_acked, last_acked,
                "drained application acknowledged a new write"
            );
            if state
                .last_error
                .as_deref()
                .is_some_and(|e| e.contains("no transactional receiver at this path"))
            {
                assert_eq!(state.pending, 1);
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_assembly_drains_while_another_keeps_committing_on_the_shared_listener() {
    let disk = tempfile::tempdir().unwrap();
    let engine = ThreadActorSystem::shared(Default::default());
    let routes = Arc::new(GatewayRoutes::default());
    let lookup = Arc::new(ApplicationLookup {
        ts: engine.clone(),
        routes: routes.clone(),
    });
    let certs = pki::Pki::new();
    let node = "warehouse.test";
    let remote = RemoteActorSystem::new(
        RemoteConfig::tcp(node, Some("127.0.0.1:0".parse().unwrap()))
            .with_mtls(certs.node(node), []),
        lookup.clone(),
    )
    .unwrap();
    remote.start().await.unwrap();
    let endpoint = NodeAddr::tcp(node, remote.local_addr().unwrap());
    let spawner = ThreadPropsSpawner::with_remote(engine.clone(), remote.clone())
        .with_application_routes(routes);
    let deployer = LocalDeployer {
        topology: &LocalTopology,
        gateway_factory: &NoGateway,
        parrot_spawner: &spawner,
    };
    let mut apps = Vec::new();
    for name in ["orders", "returns"] {
        let mut m: AppManifest =
            toml::from_str(include_str!("../../examples/transactional-inbox.app.toml")).unwrap();
        m.config_overlay = None;
        m.name = name.into();
        let comp = &mut m.components[0];
        comp.name = name.into();
        // Leave the backend available through drain to isolate route admission.
        comp.hooks.on_drain = None;
        comp.config.as_mut().unwrap().insert(
            "directory".into(),
            disk.path().join(name).to_str().unwrap().into(),
        );
        let mut app = AssemblingContext::new();
        app.assemble(
            &plan(&m, &LocalTopology).unwrap(),
            &deployer,
            &m,
            &Default::default(),
        )
        .await
        .unwrap();
        apps.push(app);
    }
    let client = |name| {
        RemoteActorSystem::new(
            RemoteConfig::tcp(name, None).with_mtls(certs.node(name), []),
            Arc::new(Empty),
        )
        .unwrap()
    };
    let first = client("writer.test");
    first.start().await.unwrap();
    let mut orders = open_box(
        &disk.path().join("orders-out"),
        &first,
        &endpoint,
        "/user/orders",
    )
    .await;
    let mut returns = open_box(
        &disk.path().join("returns-out"),
        &first,
        &endpoint,
        "/user/returns",
    )
    .await;
    accepted(&orders, 37).await;
    accepted(&returns, 11).await;
    let retained = lookup.durable_receiver("/user/orders").unwrap();
    let pending = retained.receive(DurableEnvelope {
        source: "writer.test".into(),
        session: "stream".into(),
        receiver: node.into(),
        path: "/user/orders".into(),
        sequence: 2,
        type_key: KEY.into(),
        payload: parrot_api::message::serde_remote_serialize(&100u64)
            .unwrap()
            .into(),
    });
    apps[0].drain(&deployer).await.unwrap();
    assert!(
        matches!(pending.await, Err(InboxError::Closed)),
        "retained receiver committed after application drain"
    );
    rejected(&orders, 1).await;
    accepted(&returns, 13).await;
    let second = client("fresh.test");
    second.start().await.unwrap();
    let mut new_returns = open_box(
        &disk.path().join("new-returns"),
        &second,
        &endpoint,
        "/user/returns",
    )
    .await;
    let mut new_orders = open_box(
        &disk.path().join("new-orders"),
        &second,
        &endpoint,
        "/user/orders",
    )
    .await;
    accepted(&new_returns, 17).await;
    rejected(&new_orders, 0).await;
    for outbox in [&mut orders, &mut returns, &mut new_orders, &mut new_returns] {
        outbox.close().await.unwrap();
    }
    for app in &mut apps {
        app.teardown(&deployer).await.unwrap();
    }
    for (name, sum) in [("orders", 37u64), ("returns", 41)] {
        let mut reopened = parrot_app::durable::inbox::COUNTER
            .open(&disk.path().join(name), node, &format!("/user/{name}"))
            .await
            .unwrap();
        assert_eq!(
            reopened.handle().snapshot().state.as_ref(),
            sum.to_le_bytes()
        );
        reopened.close().await.unwrap();
    }
    first.shutdown().await.unwrap();
    second.shutdown().await.unwrap();
    remote.shutdown().await.unwrap();
    engine.shutdown_internal().await.unwrap();
}
