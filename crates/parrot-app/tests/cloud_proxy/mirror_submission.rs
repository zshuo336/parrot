// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_remote::durable::{DeliveryOutcome, SubmissionReceipt};

async fn client(ca: &pki::Pki, address: std::net::SocketAddr) -> Arc<RemoteActorSystem> {
    let client = RemoteActorSystem::new(
        RemoteConfig::tcp("client.test", None).with_mtls(ca.node("client.test"), []),
        Arc::new(Empty),
    )
    .unwrap();
    client.start().await.unwrap();
    client
        .connect(&NodeAddr::tcp("sender.test", address))
        .await
        .unwrap();
    client
}
async fn send(actor: &dyn ActorRef, id: &str, amount: u64) -> u64 {
    actor
        .send(Box::new(CloudProxySubmitIdempotent {
            request_id: id.into(),
            type_key: "bin:deploy::NInc#v1".into(),
            payload: parrot_api::message::serde_remote_serialize(&amount)
                .unwrap()
                .into(),
        }))
        .await
        .unwrap()
        .downcast::<CloudProxyAccepted>()
        .unwrap()
        .sequence
}
async fn lookup(actor: &dyn ActorRef, id: &str) -> Option<SubmissionReceipt> {
    actor
        .send(Box::new(CloudProxyLookupSubmission {
            request_id: id.into(),
        }))
        .await
        .unwrap()
        .downcast::<CloudProxySubmissionReceipt>()
        .unwrap()
        .0
}
async fn two_receipts(
    primary: &dyn ActorRef,
    shadow: &dyn ActorRef,
    id: &str,
    expected: u64,
    acknowledged: bool,
) -> Vec<SubmissionReceipt> {
    let mut found = Vec::new();
    for (actor, stream, seq) in [
        (primary, "primary", expected),
        (shadow, "shadow", expected + 1),
    ] {
        let receipt = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(receipt) = lookup(actor, id).await {
                    if receipt.acknowledged == acknowledged {
                        break receipt;
                    }
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(receipt.sequence, seq);
        assert_eq!(receipt.session, stream);
        assert_eq!(receipt.source, "sender.test");
        assert_eq!(receipt.receiver, "warehouse.test");
        assert_eq!(receipt.path, "/user/orders");
        assert!(receipt.transactional);
        found.push(receipt);
    }
    assert_eq!(found[0].content_sha256, found[1].content_sha256);
    eprintln!(
        "{id}: primary={expected}, shadow={}, acknowledged={acknowledged}",
        expected + 1
    );
    found
}

#[tokio::test]
async fn mirrored_business_ids_recover_their_own_stream_sequences() {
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
    cfg.idempotent_submissions = true;
    cfg.path = "/user/orders".into();
    cfg.session = "primary".into();
    cfg.directory = sender_dir.0.join("primary");
    let mut sender = manifest(&cfg);
    cfg.session = "shadow".into();
    cfg.directory = sender_dir.0.join("shadow");
    let mut second = manifest(&cfg).components.remove(0);
    second.name = "shadow".into();
    sender.components.push(second);
    sender
        .mirrors
        .push(toml::from_str("source='proxy'\nshadow='shadow'\ndelivery_timeout_ms=3000").unwrap());
    provision(
        &sender_dir,
        &mut sender,
        "sender.test",
        ca.node("sender.test"),
    );
    let routes = |client: &Arc<RemoteActorSystem>| {
        (
            client
                .remote_ref("parrot://sender.test/user/proxy")
                .unwrap(),
            client
                .remote_ref("parrot://sender.test/user/shadow")
                .unwrap(),
        )
    };
    let (mut host, address) = launch_cli(&sender_dir, &sender).await;
    let observer = client(&ca, address).await;
    let (primary, shadow) = routes(&observer);
    assert_eq!(send(&shadow, "seed", 7).await, 1);
    acked(&shadow, 1).await;
    edge.kill().await.unwrap();
    assert!(!edge.wait().await.unwrap().success());
    assert_eq!(send(&primary, "order-a", 37).await, 1);
    assert_eq!(send(&primary, "order-b", 37).await, 2);
    assert_eq!(send(&primary, "order-a", 37).await, 1);
    let a = two_receipts(&primary, &shadow, "order-a", 1, false).await;
    let b = two_receipts(&primary, &shadow, "order-b", 2, false).await;
    assert_eq!(a[0].content_sha256, b[0].content_sha256);
    assert!(lookup(&shadow, "never-sent").await.is_none());
    assert_eq!(status(&shadow).await.last_enqueued, 3);
    host.kill().await.unwrap();
    assert!(!host.wait().await.unwrap().success());
    observer.shutdown().await.unwrap();

    let (mut host, address) = launch_cli(&sender_dir, &sender).await;
    let observer = client(&ca, address).await;
    let (primary, shadow) = routes(&observer);
    assert_eq!(
        two_receipts(&primary, &shadow, "order-a", 1, false).await,
        a
    );
    assert_eq!(
        two_receipts(&primary, &shadow, "order-b", 2, false).await,
        b
    );
    receiver.config_overlay.as_mut().unwrap()["remote"]["node"]
        .as_table_mut()
        .unwrap()
        .insert("bind".into(), addr.to_string().into());
    let (mut edge, reopened_addr) = launch_cli(&receiver_dir, &receiver).await;
    assert_eq!(reopened_addr, addr);
    let mut receipts = two_receipts(&primary, &shadow, "order-a", 1, true).await;
    receipts.extend(two_receipts(&primary, &shadow, "order-b", 2, true).await);
    stop(&mut host).await;
    stop(&mut edge).await;
    observer.shutdown().await.unwrap();
    let directory = receiver_dir.0.join("inbox");
    for r in receipts {
        let delivery = TransactionalInbox::inspect_delivery(
            &directory,
            &r.receiver,
            &r.path,
            &r.source,
            &r.session,
            r.sequence,
            InboxLimits::default(),
        )
        .unwrap();
        assert_eq!(delivery.outcome, DeliveryOutcome::Committed);
        assert_eq!(delivery.revision, 5);
    }
    let mut inbox = parrot_app::durable::inbox::COUNTER
        .open(&directory, "warehouse.test", "/user/orders")
        .await
        .unwrap();
    let view = inbox.handle().snapshot();
    assert_eq!((view.revision, view.streams), (5, 2));
    assert_eq!(view.state.as_ref(), 155u64.to_le_bytes());
    eprintln!(
        "reopened receiver: business total=155, revision={}, streams={}",
        view.revision, view.streams
    );
    inbox.close().await.unwrap();
}
