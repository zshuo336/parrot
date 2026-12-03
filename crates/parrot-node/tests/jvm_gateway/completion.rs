// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_api::address::ActorRef;
use parrot_node::NInc;
use parrot_remote::{LocalLookup, NodeAddr, RemoteActorSystem, RemoteConfig};
use std::{path::Path, sync::Arc};

struct NoActors;
#[async_trait::async_trait]
impl LocalLookup for NoActors {
    async fn lookup(&self, _: &str) -> Option<Box<dyn ActorRef>> {
        None
    }
}

async fn entered(dir: &Path, value: u8) {
    tokio::time::timeout(Duration::from_secs(4), async {
        while !dir.join(format!("entered-{value}")).exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("JVM handler did not enter");
}

#[tokio::test]
#[ignore = "requires built JVM gateway; run make test-jvm-gateway"]
async fn rust_delivery_waits_for_deployed_jvm_ledger() {
    let pki = Pki::new();
    let mut child = spawn_owned(&mut pki.gateway()).unwrap();
    let port = wait_for_gateway(&mut child, Duration::from_secs(15))
        .await
        .unwrap();
    let reader = pki.issue("reader.test", "reader.test", None);
    let operator = pki.issue("operator.test", "operator.test", None);
    let dir = pki.directory.path();
    let mut admin = session(port, &operator, "operator.test", TopologyRole::Normal)
        .await
        .unwrap();
    let deploy = admin
        .admin(&AdminCommandV2::DeployComponent {
            req_id: 1,
            component: ComponentDeploy {
                name: "state".into(),
                version: "1".into(),
                artifact: AdminArtifactRef::Jvm {
                    main_class: "parrot.protocol.jvm.RustDeliveryLedger".into(),
                    coords: None,
                    uri: None,
                },
                instances: AdminInstancePolicy::Singleton,
                config: Some(dir.to_str().unwrap().as_bytes().to_vec()),
            },
        })
        .await
        .unwrap();
    assert!(
        matches!(deploy, AdminReplyV2::Deployed { .. }),
        "{deploy:?}"
    );

    let mut config = RemoteConfig::tcp("reader.test", None).with_mtls(reader.clone(), []);
    config.callback_capacity = 1;
    let client = RemoteActorSystem::new(config, Arc::new(NoActors)).unwrap();
    client.start().await.unwrap();
    client
        .connect(&NodeAddr::tcp("jvm-gw-1", ([127, 0, 0, 1], port).into()))
        .await
        .unwrap();
    let actor = client.remote_ref("parrot://jvm-gw-1/user/state").unwrap();
    let denied = client.remote_ref("parrot://jvm-gw-1/user/cpu").unwrap();
    let wait = Duration::from_secs(8);
    for (target, value, reason) in [
        (&denied, 50, "actor access denied"),
        (&actor, 0, "ledger requires a positive delta"),
    ] {
        let error = target
            .deliver_with_ack(Box::new(NInc(value)), wait)
            .await
            .unwrap_err();
        assert!(error.to_string().contains(reason), "{error}");
    }
    actor
        .deliver_with_ack(Box::new(NInc(7)), wait)
        .await
        .unwrap();
    let gated = |value| {
        let target = actor.clone();
        tokio::spawn(async move { target.deliver_with_ack(Box::new(NInc(value)), wait).await })
    };
    let mut first = gated(11);
    entered(dir, 11).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(200), &mut first)
            .await
            .is_err(),
        "receipt before JVM business completion"
    );
    assert_eq!(client.callbacks.len(), 1);
    first.abort();
    assert!(first.await.unwrap_err().is_cancelled());
    assert_eq!(client.callbacks.len(), 0);
    let mut second = gated(3);
    std::fs::write(dir.join("release-11"), []).unwrap();
    entered(dir, 3).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(200), &mut second)
            .await
            .is_err(),
        "late receipt completed another delivery"
    );
    std::fs::write(dir.join("release-3"), []).unwrap();
    second.await.unwrap().unwrap();
    assert_eq!(client.callbacks.len(), 0);
    let mut inspect = session(port, &reader, "reader.test", TopologyRole::Normal)
        .await
        .unwrap();
    let ledger = inspect.ask("state", 30, &[]).await.unwrap();
    assert_eq!(ledger.header.frame_type, frame_type::REPLY);
    assert_eq!(ledger.payload.as_ref(), &[7, 11, 3]);
    client.shutdown().await.unwrap();
    child.kill().await.unwrap();
    println!("JVM-COMPLETION PASS ledger=[7,11,3] callback capacity=1");
}
