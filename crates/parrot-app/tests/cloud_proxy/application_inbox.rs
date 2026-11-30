// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_app::durable::inbox::InboxHandler;
use parrot_app::host::{ApplicationLookup, GatewayRoutes};
#[path = "../../../parrot-remote/tests/ordered_sessions/pki.rs"]
#[allow(dead_code)]
mod pki;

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
