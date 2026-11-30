// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_api::errors::ActorError;

#[derive(serde::Serialize, serde::Deserialize, parrot_api_derive::RemoteMessage)]
struct Echo(Vec<u8>);
impl parrot_api::Message for Echo {
    type Result = Echo;
}

struct Lookup(Arc<State>);
#[async_trait::async_trait]
impl LocalLookup for Lookup {
    async fn lookup(&self, path: &str) -> Option<BoxedActorRef> {
        if path == "/held" {
            self.0.entered.notify_one();
            self.0.resume.notified().await;
        }
        if path.starts_with("/ack-") {
            return Some(Box::new(actor_acl::Recorder("/ack", self.0.seen.clone())));
        }
        Some(Box::new(Target(self.0.clone())))
    }
}

async fn check_source_limit(count: usize, bytes: usize) {
    let ca = pki::Pki::new().with_hub("hub.test");
    let config =
        |id| RemoteConfig::tcp(id, Some("127.0.0.1:0".parse().unwrap())).with_mtls(ca.node(id), []);
    let hub = start(
        config("hub.test").with_role(TopologyRole::Hub),
        Arc::new(Empty),
    )
    .await;
    let first = start(config("first.test"), Arc::new(Empty)).await;
    let second = start(config("second.test"), Arc::new(Empty)).await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("parrot.toml");
    std::fs::write(&path, format!("[remote.node]\nnode_id='server.test'\nbind='127.0.0.1:0'\n[remote.transport]\ninbound_ask_capacity=8\ninbound_ask_bytes=8192\ninbound_ask_per_source={count}\ninbound_ask_bytes_per_source={bytes}\n")).unwrap();
    let resolved = parrot_config::ParrotConfig::default()
        .load_file(path)
        .unwrap()
        .build()
        .unwrap();
    let mut config = RemoteConfig::from_resolved(&resolved)
        .unwrap()
        .with_mtls(ca.node("server.test"), []);
    config.actor_relays.insert("hub.test".into());
    let (gate, mut received) = state();
    let target = start(config, Arc::new(Lookup(gate.clone()))).await;
    let hub_addr = NodeAddr::tcp("hub.test", hub.local_addr().unwrap());
    for peer in [&first, &second, &target] {
        peer.connect(&hub_addr).await.unwrap();
    }
    let wait = Duration::from_secs(5);
    let held = first.remote_ref("parrot://server.test/held").unwrap();
    let held = tokio::spawn(async move {
        held.send_with_timeout(Box::new(Echo(vec![1; 600])), Some(wait))
            .await
    });
    tokio::time::timeout(wait, gate.entered.notified())
        .await
        .unwrap();
    first
        .connect(&NodeAddr::tcp("server.test", target.local_addr().unwrap()))
        .await
        .unwrap();
    let direct = first
        .remote_ref(&format!("parrot://server.test/ack-{}", "a".repeat(600)))
        .unwrap();
    let excess = direct.deliver_with_ack(Box::new(Work(2)), wait).await;
    assert!(
        matches!(excess, Err(ActorError::InternalError(detail)) if detail.starts_with("remote overloaded:"))
    );
    let through_hub = second.remote_ref("parrot://server.test/echo").unwrap();
    let ask = |value| Box::new(Echo(vec![value; 600])) as BoxedMessage;
    let reply = through_hub
        .send_with_timeout(ask(3), Some(wait))
        .await
        .unwrap();
    assert_eq!(reply.downcast_ref::<Echo>().unwrap().0, vec![3; 600]);
    let second_links = second.links_snapshot().await;
    assert_eq!(second_links.len(), 1);
    assert_eq!(second_links[0].0, "hub.test");
    gate.resume.notify_one();
    let reply = held.await.unwrap().unwrap();
    assert_eq!(reply.downcast_ref::<Echo>().unwrap().0, vec![1; 600]);
    direct
        .deliver_with_ack(Box::new(Work(2)), wait)
        .await
        .unwrap();
    seen(&mut received, 2).await;
    assert!(received.try_recv().is_err());
    for peer in [&first, &second, &hub, &target] {
        peer.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn request_count_is_shared_by_direct_and_attested_source() {
    check_source_limit(1, 8192).await;
}

#[tokio::test]
async fn request_bytes_are_shared_by_direct_and_attested_source() {
    check_source_limit(8, 1024).await;
}
