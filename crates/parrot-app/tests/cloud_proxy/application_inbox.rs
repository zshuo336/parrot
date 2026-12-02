// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_app::durable::inbox::InboxHandler;
use parrot_app::host::{ApplicationLookup, GatewayRoutes};
use parrot_remote::durable::DurableOutbox;
#[path = "inbox_cross_host.rs"]
mod cross_host;
#[path = "inbox_set.rs"]
mod inbox_set;
#[path = "mirror_submission.rs"]
mod mirror_submission;
#[path = "../../../parrot-remote/tests/ordered_sessions/pki.rs"]
#[allow(dead_code)]
mod pki;
#[cfg(feature = "postgres")]
#[path = "postgres_inbox.rs"]
mod postgres;
#[path = "inbox_rollback.rs"]
mod rollback;
#[path = "shared_inbox.rs"]
mod shared_inbox;

fn inbox_manifest(s: &Scratch, handler: &str) -> AppManifest {
    let mut m: AppManifest =
        toml::from_str(include_str!("../../examples/transactional-inbox.app.toml")).unwrap();
    let config = m.components[0].config.as_mut().unwrap();
    config.insert(
        "directory".into(),
        s.0.join("inbox").to_str().unwrap().into(),
    );
    config.insert("handler".into(), handler.into());
    m
}

parrot_api::message::inventory::submit! { InboxHandler {
    name: "test.journal.v1", initial: b"journal:",
    validate_state: |bytes| bytes.starts_with(b"journal:").then_some(()).ok_or("wrong schema".into()),
    apply: |state, message| {
        let mut next = state.to_vec();
        next.extend_from_slice(&message.payload);
        Ok(next.into())
    },
}}

parrot_api::message::inventory::submit! { InboxHandler {
    name: "test.journal.v2", initial: b"v2:",
    validate_state: |bytes| bytes.starts_with(b"v2:").then_some(()).ok_or("expected v2 journal".into()),
    apply: |state, message| {
        let mut next = state.to_vec();
        next.extend_from_slice(&message.payload);
        Ok(next.into())
    },
}}

parrot_api::message::inventory::submit! { parrot_app::durable::inbox::InboxHandlerMigration {
    handler: "test.journal.v2",
    convert: |bytes| {
        let entries = bytes.strip_prefix(b"journal:").ok_or("unknown journal format")?;
        Ok([b"v2:".as_slice(), entries].concat().into())
    },
}}

#[tokio::test]
async fn manifest_upgrade_preserves_business_state_and_sender_watermarks() {
    let s = Scratch::new();
    let id = unique();
    let engine = ThreadActorSystem::shared(Default::default());
    let routes = Arc::new(GatewayRoutes::default());
    let lookup = Arc::new(ApplicationLookup {
        ts: engine.clone(),
        routes: routes.clone(),
    });
    let remote = RemoteActorSystem::new(RemoteConfig::mem(&id), lookup.clone()).unwrap();
    remote.start().await.unwrap();
    let spawner = ThreadPropsSpawner::with_remote(engine.clone(), remote.clone())
        .with_application_routes(routes);
    let deployer = LocalDeployer {
        topology: &LocalTopology,
        gateway_factory: &NoGateway,
        parrot_spawner: &spawner,
    };
    let directory = s.0.join("inbox");
    let path = "/user/orders";
    let message = |session: &str, sequence, bytes: &'static [u8]| DurableEnvelope {
        source: "writer".into(),
        session: session.into(),
        receiver: id.clone(),
        path: path.into(),
        sequence,
        type_key: "append".into(),
        payload: Bytes::from_static(bytes),
    };
    let mut ctx = AssemblingContext::new();
    let mut v1 = inbox_manifest(&s, "test.journal.v1");
    v1.config_overlay = None;
    let p = plan(&v1, &LocalTopology).unwrap();
    ctx.assemble(&p, &deployer, &v1, &Default::default())
        .await
        .unwrap();
    let old = lookup.durable_receiver(path).unwrap();
    old.receive(message("archived", 1, b"A")).await.unwrap();
    old.receive(message("current", 1, b"B")).await.unwrap();
    let target = InboxHandler::named("test.journal.v2").unwrap();
    assert!(target.open(&directory, &id, path).await.is_err());
    ctx.teardown(&deployer).await.unwrap();

    let mut v2 = inbox_manifest(&s, target.name);
    v2.version = "2.0.0".into();
    v2.config_overlay = None;
    let retire: toml::Table =
        toml::from_str("retire_streams=[{source='writer',session='archived',through=1}]").unwrap();
    v1.components[0].config.as_mut().unwrap().extend(retire);
    let p = plan(&v1, &LocalTopology).unwrap();
    ctx.assemble(&p, &deployer, &v1, &Default::default())
        .await
        .unwrap();
    ctx.teardown(&deployer).await.unwrap();
    let p = plan(&v2, &LocalTopology).unwrap();
    ctx.assemble(&p, &deployer, &v2, &Default::default())
        .await
        .unwrap();
    let new = lookup.durable_receiver(path).unwrap();
    new.receive(message("archived", 1, b"A")).await.unwrap();
    new.receive(message("current", 1, b"B")).await.unwrap();
    assert!(new.receive(message("archived", 2, b"X")).await.is_err());
    new.receive(message("current", 2, b"C")).await.unwrap();
    ctx.teardown(&deployer).await.unwrap();
    let mut reopened = target.open(&directory, &id, path).await.unwrap();
    let view = reopened.handle().snapshot();
    assert_eq!(view.state.as_ref(), b"v2:ABC");
    assert_eq!(
        (view.revision, view.streams, view.retired_streams),
        (3, 1, 1)
    );
    reopened.close().await.unwrap();
    remote.shutdown().await.unwrap();
    engine.shutdown_internal().await.unwrap();
}

#[tokio::test]
async fn app_inbox_rolls_back_its_route_and_storage_owner_on_failed_assembly() {
    let s = Scratch::new();
    let id = unique();
    let ts = ThreadActorSystem::shared(Default::default());
    let routes = Arc::new(GatewayRoutes::default());
    let lookup = Arc::new(ApplicationLookup {
        ts: ts.clone(),
        routes: routes.clone(),
    });
    let remote = RemoteActorSystem::new(RemoteConfig::mem(&id), lookup.clone()).unwrap();
    remote.start().await.unwrap();
    let spawner =
        ThreadPropsSpawner::with_remote(ts.clone(), remote.clone()).with_application_routes(routes);
    let deployer = LocalDeployer {
        topology: &LocalTopology,
        gateway_factory: &NoGateway,
        parrot_spawner: &spawner,
    };
    let mut m = inbox_manifest(&s, "test.journal.v1");
    m.config_overlay = None;
    let good = m.clone();
    let mut missing = m.components[0].clone();
    missing.name = "failed".into();
    missing.deps = vec!["orders".into()];
    missing
        .config
        .as_mut()
        .unwrap()
        .insert("handler".into(), "unlinked".into());
    m.components.push(missing);
    let mut ctx = AssemblingContext::new();
    let p = plan(&m, &LocalTopology).unwrap();
    assert!(ctx
        .assemble(&p, &deployer, &m, &Default::default())
        .await
        .is_err());
    assert!(lookup.durable_receiver("/user/orders").is_none());
    assert!(ctx.started().is_empty());
    let p = plan(&good, &LocalTopology).unwrap();
    ctx.assemble(&p, &deployer, &good, &Default::default())
        .await
        .unwrap();
    let handle = lookup.durable_receiver("/user/orders").unwrap();
    let message = DurableEnvelope {
        source: "writer".into(),
        session: "orders".into(),
        receiver: id.clone(),
        path: "/user/orders".into(),
        sequence: 1,
        type_key: "append".into(),
        payload: Bytes::from_static(b"blue"),
    };
    handle.receive(message.clone()).await.unwrap();
    ctx.teardown(&deployer).await.unwrap();
    assert!(lookup.durable_receiver("/user/orders").is_none());
    assert!(handle.receive(message).await.is_err());
    let mut recovered = InboxHandler::named("test.journal.v1")
        .unwrap()
        .open(&s.0.join("inbox"), &id, "/user/orders")
        .await
        .unwrap();
    assert_eq!(
        recovered.handle().snapshot().state.as_ref(),
        b"journal:blue"
    );
    recovered.close().await.unwrap();
    remote.shutdown().await.unwrap();
    ts.shutdown_internal().await.unwrap();
}

fn provision(
    s: &Scratch,
    m: &mut AppManifest,
    id: &str,
    credentials: parrot_remote::tls::TlsConfig,
) {
    for (name, bytes) in [
        ("cert.pem", credentials.cert_pem),
        ("key.pem", credentials.key_pem),
        ("ca.pem", credentials.ca_pem),
    ] {
        std::fs::write(s.0.join(name), bytes).unwrap();
    }
    m.config_overlay = Some(toml::from_str(&format!("[remote.node]\nnode_id='{id}'\n[remote.security]\nmode='mtls'\ncert_path='cert.pem'\nkey_path='key.pem'\nca_path='ca.pem'")).unwrap());
}

async fn stop(child: &mut tokio::process::Child) {
    assert_eq!(
        unsafe { libc::kill(child.id().unwrap() as i32, libc::SIGTERM) },
        0
    );
    assert!(tokio::time::timeout(Duration::from_secs(15), child.wait())
        .await
        .unwrap()
        .unwrap()
        .success());
}

async fn enqueue(out: &DurableOutbox, n: u64) -> u64 {
    let bytes = parrot_api::message::serde_remote_serialize(&n).unwrap();
    out.handle()
        .enqueue("bin:deploy::NInc#v1", &bytes)
        .await
        .unwrap()
}

async fn wait_ack(out: &DurableOutbox, seq: u64) {
    tokio::time::timeout(Duration::from_secs(10), out.handle().wait_acked(seq))
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn retired_stream_replays_only_committed_wal_then_new_session_commits_after_restart() {
    use parrot_remote::durable::OutboxConfig;
    use std::path::Path;

    async fn outbox(
        dir: &Path,
        sender: &Arc<RemoteActorSystem>,
        addr: &NodeAddr,
        session: &str,
    ) -> DurableOutbox {
        DurableOutbox::open(
            dir,
            sender,
            addr.clone(),
            "/user/orders",
            session,
            OutboxConfig {
                transactional: true,
                retry_min: Duration::from_millis(10),
                retry_max: Duration::from_millis(100),
                ..Default::default()
            },
        )
        .await
        .unwrap()
    }
    let receiver_dir = Scratch::new();
    let wal_dir = Scratch::new();
    let ca = pki::Pki::new();
    let mut receiver = inbox_manifest(&receiver_dir, "parrot.counter.v1");
    provision(
        &receiver_dir,
        &mut receiver,
        "warehouse.test",
        ca.node("warehouse.test"),
    );
    let (mut edge, socket) = launch_cli(&receiver_dir, &receiver).await;
    stop(&mut edge).await;
    receiver.config_overlay.as_mut().unwrap()["remote"]["node"]
        .as_table_mut()
        .unwrap()
        .insert("bind".into(), socket.to_string().into());
    let addr = NodeAddr::tcp("warehouse.test", socket);
    let sender = RemoteActorSystem::new(
        RemoteConfig::tcp("sender.test", None).with_mtls(ca.node("sender.test"), []),
        Arc::new(Empty),
    )
    .unwrap();
    sender.start().await.unwrap();
    let original = wal_dir.0.join("original");
    let copy = wal_dir.0.join("copy");
    let mut old = outbox(&original, &sender, &addr, "old").await;
    assert_eq!(enqueue(&old, 7).await, 1);
    assert_eq!(enqueue(&old, 10).await, 2);
    assert_eq!(old.handle().status().last_acked, 0);
    old.close().await.unwrap();
    std::fs::create_dir(&copy).unwrap();
    for entry in std::fs::read_dir(&original).unwrap() {
        let entry = entry.unwrap();
        std::fs::copy(entry.path(), copy.join(entry.file_name())).unwrap();
    }
    let (mut edge, _) = launch_cli(&receiver_dir, &receiver).await;
    let mut old = outbox(&original, &sender, &addr, "old").await;
    wait_ack(&old, 2).await;
    old.close().await.unwrap();
    stop(&mut edge).await;

    let mut closing = receiver.clone();
    let retire: toml::Table =
        toml::from_str("retire_streams=[{source='sender.test', session='old', through=2}]")
            .unwrap();
    closing.components[0]
        .config
        .as_mut()
        .unwrap()
        .extend(retire);
    let (mut edge, _) = launch_cli(&receiver_dir, &closing).await;
    edge.kill().await.unwrap();
    use std::os::unix::process::ExitStatusExt;
    assert_eq!(edge.wait().await.unwrap().signal(), Some(libc::SIGKILL));
    // The operator can now remove the instruction; the fence lives on disk.
    let (mut edge, _) = launch_cli(&receiver_dir, &receiver).await;
    let mut late = outbox(&copy, &sender, &addr, "old").await;
    wait_ack(&late, 2).await;
    assert_eq!(enqueue(&late, 99).await, 3);
    tokio::time::timeout(Duration::from_secs(10), async {
        while !late
            .handle()
            .status()
            .last_error
            .is_some_and(|s| s.contains("stream retired at sequence 2"))
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("sender must receive the retirement refusal");
    let rejected = late.handle().status();
    assert_eq!((rejected.last_acked, rejected.pending), (2, 1));
    let mut fresh = outbox(&wal_dir.0.join("fresh"), &sender, &addr, "new").await;
    assert_eq!(enqueue(&fresh, 5).await, 1);
    wait_ack(&fresh, 1).await;
    fresh.close().await.unwrap();
    late.close().await.unwrap();
    sender.shutdown().await.unwrap();
    stop(&mut edge).await;
    let mut restored = parrot_app::durable::inbox::COUNTER
        .open(
            &receiver_dir.0.join("inbox"),
            "warehouse.test",
            "/user/orders",
        )
        .await
        .unwrap();
    let view = restored.handle().snapshot();
    assert_eq!(
        (view.revision, view.streams, view.retired_streams),
        (3, 1, 1)
    );
    assert_eq!(view.state.as_ref(), 22u64.to_le_bytes());
    restored.close().await.unwrap();
}

#[tokio::test]
async fn two_manifest_runners_deliver_over_mtls_and_recover_the_receiver_after_sigkill() {
    let receiver_dir = Scratch::new();
    let sender_dir = Scratch::new();
    let ca = pki::Pki::new();
    let mut receiver = inbox_manifest(&receiver_dir, "parrot.counter.v1");
    provision(
        &receiver_dir,
        &mut receiver,
        "warehouse.test",
        ca.node("warehouse.test"),
    );
    let (mut edge, addr) = launch_cli(&receiver_dir, &receiver).await;
    let mut cfg = config(&sender_dir, format!("tcp://warehouse.test@{addr}"));
    cfg.path = "/user/orders".into();
    let mut sender = manifest(&cfg);
    provision(
        &sender_dir,
        &mut sender,
        "sender.test",
        ca.node("sender.test"),
    );
    let (mut cloud, cloud_addr) = launch_cli(&sender_dir, &sender).await;
    let client = RemoteActorSystem::new(
        RemoteConfig::tcp("client.test", None).with_mtls(ca.node("client.test"), []),
        Arc::new(Empty),
    )
    .unwrap();
    client.start().await.unwrap();
    client
        .connect(&NodeAddr::tcp("sender.test", cloud_addr))
        .await
        .unwrap();
    let proxy = client
        .remote_ref("parrot://sender.test/user/proxy")
        .unwrap();
    let submit = |value: u64| {
        Box::new(CloudProxySubmit {
            type_key: "bin:deploy::NInc#v1".into(),
            payload: parrot_api::message::serde_remote_serialize(&value)
                .unwrap()
                .into(),
        }) as parrot_api::types::BoxedMessage
    };
    assert_eq!(
        proxy
            .send(submit(7))
            .await
            .unwrap()
            .downcast::<CloudProxyAccepted>()
            .unwrap()
            .sequence,
        1
    );
    acked(&proxy, 1).await;
    edge.kill().await.unwrap();
    use std::os::unix::process::ExitStatusExt;
    assert_eq!(edge.wait().await.unwrap().signal(), Some(libc::SIGKILL));
    assert_eq!(
        proxy
            .send(submit(10))
            .await
            .unwrap()
            .downcast::<CloudProxyAccepted>()
            .unwrap()
            .sequence,
        2
    );
    assert_eq!(status(&proxy).await.last_acked, 1);
    receiver.config_overlay.as_mut().unwrap()["remote"]["node"]
        .as_table_mut()
        .unwrap()
        .insert("bind".into(), addr.to_string().into());
    let (mut edge, reopened_addr) = launch_cli(&receiver_dir, &receiver).await;
    assert_eq!(addr, reopened_addr);
    acked(&proxy, 2).await;
    stop(&mut cloud).await;
    stop(&mut edge).await;
    client.shutdown().await.unwrap();
    let mut recovered = parrot_app::durable::inbox::COUNTER
        .open(
            &receiver_dir.0.join("inbox"),
            "warehouse.test",
            "/user/orders",
        )
        .await
        .unwrap();
    let view = recovered.handle().snapshot();
    assert_eq!((view.revision, view.streams), (2, 1));
    assert_eq!(view.state.as_ref(), 17u64.to_le_bytes());
    recovered.close().await.unwrap();
}
