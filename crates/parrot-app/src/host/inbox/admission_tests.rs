// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use crate::assemble::ApplicationAdmission;
use crate::durable::inbox::{InboxConfig, COUNTER};
use crate::host::{ApplicationLookup, HostLookup};
use parrot_remote::durable::{DurableOutbox, OutboxConfig};
use parrot_remote::{LocalLookup, NodeAddr, RemoteActorSystem, RemoteConfig};
use std::time::Duration;

#[path = "../../../../parrot-remote/tests/ordered_sessions/pki.rs"]
#[allow(dead_code)]
mod pki;

#[tokio::test]
async fn sealed_host_rejects_retained_and_authenticated_inbox_writes_before_backend_retirement() {
    let disk = tempfile::tempdir().unwrap();
    let engine = ThreadActorSystem::shared(Default::default());
    let admission = ApplicationAdmission::open();
    let routes = Arc::new(GatewayRoutes::for_run(admission.clone()));
    let lookup = Arc::new(ApplicationLookup {
        ts: engine.clone(),
        routes: routes.clone(),
    });
    let node = "receiver.test";
    let path = "/user/orders";
    let directory = disk.path().join("inbox");
    let actor = spawn(
        &engine,
        node,
        &routes,
        path,
        BackendConfig::File(InboxConfig {
            directory: directory.clone(),
            handler: COUNTER.name.into(),
            retire_streams: vec![],
        }),
        None,
    )
    .await
    .unwrap();
    let pki = pki::Pki::new();
    let receiver = RemoteActorSystem::new(
        RemoteConfig::tcp(node, Some("127.0.0.1:0".parse().unwrap())).with_mtls(pki.node(node), []),
        lookup.clone(),
    )
    .unwrap();
    receiver.start().await.unwrap();
    let writer = "writer.test";
    let sender = RemoteActorSystem::new(
        RemoteConfig::tcp(writer, None).with_mtls(pki.node(writer), []),
        Arc::new(HostLookup { ts: engine.clone() }),
    )
    .unwrap();
    sender.start().await.unwrap();
    let mut outbox = DurableOutbox::open(
        &disk.path().join("outbox"),
        &sender,
        NodeAddr::tcp(node, receiver.local_addr().unwrap()),
        path,
        "orders",
        OutboxConfig {
            transactional: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let handle = outbox.handle();
    let key = "bin:deploy::NInc#v1";
    let delta = parrot_api::message::serde_remote_serialize(&37u64).unwrap();
    let first = handle.enqueue(key, &delta).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), handle.wait_acked(first))
        .await
        .unwrap()
        .unwrap();
    let retained = lookup.durable_receiver(path).unwrap();
    let deferred = retained.receive(DurableEnvelope {
        source: writer.into(),
        session: "orders".into(),
        receiver: node.into(),
        path: path.into(),
        sequence: 2,
        type_key: key.into(),
        payload: delta.clone().into(),
    });
    let public = lookup.lookup(path).await.unwrap();
    let pending = public.send(Box::new(ParrotAppHook(hook_phase::START)));
    admission.close();
    assert!(matches!(deferred.await, Err(InboxError::Closed)));
    assert!(matches!(pending.await, Err(ActorError::Stopped)));
    assert!(lookup.durable_receiver(path).is_none());
    assert!(lookup.lookup(path).await.is_none());
    assert!(actor.is_alive().await);
    assert_eq!(handle.enqueue(key, &delta).await.unwrap(), 2);
    let status = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let status = handle.status();
            assert_eq!(status.last_acked, 1);
            if status
                .last_error
                .as_deref()
                .is_some_and(|error| error.contains("no transactional receiver at this path"))
            {
                break status;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(status.pending, 1);
    outbox.close().await.unwrap();
    actor
        .send(Box::new(ParrotAppHook(hook_phase::DRAIN)))
        .await
        .unwrap();
    actor.stop().await.unwrap();
    let mut reopened = COUNTER.open(&directory, node, path).await.unwrap();
    assert_eq!(
        reopened.handle().snapshot().state.as_ref(),
        &37u64.to_le_bytes()
    );
    reopened.close().await.unwrap();
    sender.shutdown().await.unwrap();
    receiver.shutdown().await.unwrap();
    engine.shutdown_internal().await.unwrap();
}
