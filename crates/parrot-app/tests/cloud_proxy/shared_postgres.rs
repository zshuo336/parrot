// SPDX-License-Identifier: AGPL-3.0-only
use super::super::shared_inbox::{open_box, wait_rejected};
use super::*;
use parrot_remote::durable::InboxError;

const NODE: &str = "shared-pg.test";
const KEY: &str = "example.credit.v1";

async fn credit(out: &DurableOutbox, amount: &[u8]) {
    let handle = out.handle();
    let seq = handle.enqueue(KEY, amount).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), handle.wait_acked(seq))
        .await
        .unwrap()
        .unwrap();
}

async fn balance(db: &PgPool, id: i64) -> (i64, i64) {
    sqlx::query_as("SELECT total::bigint, commits FROM parrot_business.balance WHERE mailbox=$1")
        .bind(id)
        .fetch_one(db)
        .await
        .unwrap()
}

async fn streams(db: &PgPool, id: i64) -> Vec<(String, String, i64)> {
    sqlx::query_as("SELECT source, session, through::bigint FROM parrot_inbox.stream WHERE mailbox=$1 ORDER BY source,session")
        .bind(id).fetch_all(db).await.unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires an empty PostgreSQL 17 database; see deploy/postgres-inbox/README.md"]
async fn one_application_drains_an_admitted_transaction_while_its_peer_commits() {
    let _fixture = DATABASE_TEST.lock().await;
    let db = database().await;
    let orders_id = register(&db, NODE, "/user/orders").await;
    let returns_id = register(&db, NODE, "/user/returns").await;
    let engine = ThreadActorSystem::shared(Default::default());
    let routes = Arc::new(GatewayRoutes::default());
    let lookup = Arc::new(ApplicationLookup {
        ts: engine.clone(),
        routes: routes.clone(),
    });
    let ca = pki::Pki::new();
    let remote = RemoteActorSystem::new(
        RemoteConfig::tcp(NODE, Some("127.0.0.1:0".parse().unwrap())).with_mtls(ca.node(NODE), []),
        lookup.clone(),
    )
    .unwrap();
    remote.start().await.unwrap();
    let endpoint = NodeAddr::tcp(NODE, remote.local_addr().unwrap());
    let spawner = ThreadPropsSpawner::with_remote(engine.clone(), remote.clone())
        .with_application_routes(routes);
    let deployer = LocalDeployer {
        topology: &LocalTopology,
        gateway_factory: &NoGateway,
        parrot_spawner: &spawner,
    };
    let mut apps = Vec::new();
    for (name, id) in [("orders", orders_id), ("returns", returns_id)] {
        let mut m: AppManifest =
            toml::from_str(include_str!("../../examples/postgres-inbox.app.toml")).unwrap();
        m.config_overlay = None;
        m.name = name.into();
        let comp = &mut m.components[0];
        comp.name = name.into();
        comp.config
            .as_mut()
            .unwrap()
            .insert("mailbox".into(), id.into());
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
            RemoteConfig::tcp(name, None).with_mtls(ca.node(name), []),
            Arc::new(Empty),
        )
        .unwrap()
    };
    let disk = tempfile::tempdir().unwrap();
    let first = client("writer.test");
    first.start().await.unwrap();
    let mut orders = open_box(
        &disk.path().join("orders"),
        &first,
        &endpoint,
        "/user/orders",
    )
    .await;
    let mut returns = open_box(
        &disk.path().join("returns"),
        &first,
        &endpoint,
        "/user/returns",
    )
    .await;
    credit(&orders, b"37").await;
    credit(&returns, b"11").await;
    let retained = lookup.durable_receiver("/user/orders").unwrap();

    // Wait for the real worker transaction to block on the observer's row lock.
    let mut blocker = db.begin().await.unwrap();
    let pid: i32 = sqlx::query_scalar(
        "SELECT pg_backend_pid() FROM parrot_business.balance WHERE mailbox=$1 FOR UPDATE",
    )
    .bind(orders_id)
    .fetch_one(&mut *blocker)
    .await
    .unwrap();
    let writer = orders.handle();
    assert_eq!(writer.enqueue(KEY, b"5").await.unwrap(), 2);
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let waiting: bool = sqlx::query_scalar("SELECT EXISTS(SELECT FROM pg_stat_activity WHERE usename='parrot_credit_worker' AND $1=ANY(pg_blocking_pids(pid)))")
                .bind(pid).fetch_one(&db).await.unwrap();
            if waiting { break; }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await.expect("credit transaction never reached the row lock");
    let mut drain = Box::pin(apps[0].drain(&deployer));
    assert!(futures::poll!(drain.as_mut()).is_pending());
    assert!(lookup.durable_receiver("/user/orders").is_none());
    let second = client("fresh.test");
    second.start().await.unwrap();
    let mut fresh_returns = open_box(
        &disk.path().join("fresh-returns"),
        &second,
        &endpoint,
        "/user/returns",
    )
    .await;
    tokio::select! {
        biased;
        early = &mut drain => panic!("drain finished before the admitted transaction: {early:?}"),
        () = credit(&fresh_returns, b"17") => {}
    }
    assert_eq!(balance(&db, returns_id).await, (28, 2));
    assert_eq!(balance(&db, orders_id).await, (37, 1));
    assert!(futures::poll!(drain.as_mut()).is_pending());
    blocker.rollback().await.unwrap();
    drain.await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), writer.wait_acked(2))
        .await
        .unwrap()
        .unwrap();

    let stale = retained
        .receive(DurableEnvelope {
            source: "writer.test".into(),
            session: "stream".into(),
            receiver: NODE.into(),
            path: "/user/orders".into(),
            sequence: 3,
            type_key: KEY.into(),
            payload: b"100".to_vec().into(),
        })
        .await;
    assert!(matches!(stale, Err(InboxError::Closed)));
    assert_eq!(writer.enqueue(KEY, b"100").await.unwrap(), 3);
    wait_rejected(&orders, 2).await;
    let mut fresh_orders = open_box(
        &disk.path().join("fresh-orders"),
        &second,
        &endpoint,
        "/user/orders",
    )
    .await;
    assert_eq!(fresh_orders.handle().enqueue(KEY, b"100").await.unwrap(), 1);
    wait_rejected(&fresh_orders, 0).await;
    credit(&returns, b"13").await;

    for out in [
        &mut orders,
        &mut returns,
        &mut fresh_orders,
        &mut fresh_returns,
    ] {
        out.close().await.unwrap();
    }
    for app in &mut apps {
        app.teardown(&deployer).await.unwrap();
    }
    assert_eq!(balance(&db, orders_id).await, (42, 2));
    assert_eq!(balance(&db, returns_id).await, (41, 3));
    assert_eq!(
        streams(&db, orders_id).await,
        [("writer.test".into(), "stream".into(), 2)]
    );
    assert_eq!(
        streams(&db, returns_id).await,
        [
            ("fresh.test".into(), "stream".into(), 1),
            ("writer.test".into(), "stream".into(), 2)
        ]
    );
    first.shutdown().await.unwrap();
    second.shutdown().await.unwrap();
    remote.shutdown().await.unwrap();
    engine.shutdown_internal().await.unwrap();
    db.close().await;
}
