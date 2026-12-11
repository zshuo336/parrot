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

struct RelayTo(&'static str);

#[async_trait::async_trait]
impl LocalLookup for RelayTo {
    async fn lookup(&self, _: &str) -> Option<BoxedActorRef> {
        None
    }

    fn forwarding_target(&self, path: &str) -> Option<String> {
        Some(format!("parrot://{}{path}", self.0))
    }
}

#[tokio::test]
#[ignore = "waits for the production relay expiry interval"]
async fn relay_expiry_returns_source_quota_while_target_is_still_waiting() {
    let ca = pki::Pki::new();
    let config =
        |id| RemoteConfig::tcp(id, Some("127.0.0.1:0".parse().unwrap())).with_mtls(ca.node(id), []);
    let mut hub_config = config("hub.test");
    hub_config.knobs = Some(parrot_remote::transport::RuntimeKnobs {
        relay_per_source: 1,
        ..Default::default()
    });
    let hub = start(hub_config, Arc::new(RelayTo("server.test"))).await;
    let client = start(config("client.test"), Arc::new(Empty)).await;
    let (gate, mut received) = state();
    let target = start(config("server.test"), Arc::new(Lookup(gate.clone()))).await;
    for peer in [&client, &target] {
        peer.connect(&NodeAddr::tcp("hub.test", hub.local_addr().unwrap()))
            .await
            .unwrap();
    }
    let held = client.remote_ref("parrot://hub.test/held").unwrap();
    let held = tokio::spawn(async move {
        held.send_with_timeout(Box::new(Echo(vec![1])), Some(Duration::from_secs(90)))
            .await
    });
    let wait = Duration::from_secs(5);
    tokio::time::timeout(wait, gate.entered.notified())
        .await
        .unwrap();
    let next = client.remote_ref("parrot://hub.test/ack-work").unwrap();
    assert!(
        matches!(next.deliver_with_ack(Box::new(Work(2)), wait).await,
        Err(ActorError::InternalError(detail)) if detail.starts_with("remote overloaded:"))
    );
    assert!(
        matches!(held.await.unwrap(), Err(ActorError::TimeoutDetail(detail)) if detail == "relay expired")
    );
    assert!(hub.ingress.relay_table.is_empty());
    next.deliver_with_ack(Box::new(Work(3)), wait)
        .await
        .unwrap();
    seen(&mut received, 3).await;
    gate.resume.notify_one();
    for peer in [&client, &hub, &target] {
        peer.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn pending_relay_quota_follows_the_source_across_a_shared_hop() {
    let ca = pki::Pki::new();
    let tcp =
        |id| RemoteConfig::tcp(id, Some("127.0.0.1:0".parse().unwrap())).with_mtls(ca.node(id), []);
    let first = start(tcp("first.test"), Arc::new(Empty)).await;
    let second = start(tcp("second.test"), Arc::new(Empty)).await;
    let edge = start(tcp("edge.test"), Arc::new(RelayTo("hub.test"))).await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("parrot.toml");
    std::fs::write(&path, "[remote.node]\nnode_id='hub.test'\nbind='127.0.0.1:0'\n[remote.transport]\nrelay_capacity=2\nrelay_per_source=1\n").unwrap();
    let resolved = parrot_config::ParrotConfig::default()
        .load_file(path)
        .unwrap()
        .build()
        .unwrap();
    let mut config = RemoteConfig::from_resolved(&resolved)
        .unwrap()
        .with_mtls(ca.node("hub.test"), []);
    config.actor_relays.insert("edge.test".into());
    let hub = start(config, Arc::new(RelayTo("server.test"))).await;
    let (gate, mut received) = state();
    let target = start(tcp("server.test"), Arc::new(Lookup(gate.clone()))).await;
    let addr = |id, system: &RemoteActorSystem| NodeAddr::tcp(id, system.local_addr().unwrap());
    for client in [&first, &second, &hub] {
        client.connect(&addr("edge.test", &edge)).await.unwrap();
    }
    hub.connect(&addr("server.test", &target)).await.unwrap();
    let wait = Duration::from_secs(5);
    let held = first.remote_ref("parrot://edge.test/held").unwrap();
    let held = tokio::spawn(async move {
        held.send_with_timeout(Box::new(Echo(vec![1])), Some(wait))
            .await
    });
    tokio::time::timeout(wait, gate.entered.notified())
        .await
        .unwrap();
    assert_eq!(hub.ingress.relay_table.len(), 1);
    let excess = first.remote_ref("parrot://edge.test/ack-work").unwrap();
    assert!(
        matches!(excess.deliver_with_ack(Box::new(Work(2)), wait).await,
        Err(ActorError::InternalError(detail)) if detail.starts_with("remote overloaded:"))
    );
    let other = second.remote_ref("parrot://edge.test/echo").unwrap();
    let reply = other
        .send_with_timeout(Box::new(Echo(vec![3])), Some(wait))
        .await
        .unwrap();
    assert_eq!(reply.downcast_ref::<Echo>().unwrap().0, vec![3]);
    assert_eq!(hub.ingress.relay_table.len(), 1);

    gate.resume.notify_one();
    let reply = held.await.unwrap().unwrap();
    assert_eq!(reply.downcast_ref::<Echo>().unwrap().0, vec![1]);
    excess
        .deliver_with_ack(Box::new(Work(2)), wait)
        .await
        .unwrap();
    seen(&mut received, 2).await;
    assert!(received.try_recv().is_err());
    assert!(hub.ingress.relay_table.is_empty());
    for (peer_id, peer) in [("edge.test", &edge), ("server.test", &target)] {
        let request = first.remote_ref("parrot://edge.test/held").unwrap();
        let pending = tokio::spawn(async move {
            request
                .send_with_timeout(Box::new(Echo(vec![4])), Some(wait))
                .await
        });
        tokio::time::timeout(wait, gate.entered.notified())
            .await
            .unwrap();
        assert_eq!(hub.ingress.relay_table.len(), 1);
        let link = hub
            .links_snapshot()
            .await
            .into_iter()
            .find(|(id, _, _)| id == peer_id)
            .unwrap()
            .1;
        link.close();
        assert!(
            matches!(pending.await.unwrap(), Err(ActorError::InternalError(detail)) if detail == "remote connection lost")
        );
        tokio::time::timeout(wait, async {
            while !hub.ingress.relay_table.is_empty()
                || hub
                    .links_snapshot()
                    .await
                    .iter()
                    .any(|(id, _, _)| id == peer_id)
                || peer
                    .links_snapshot()
                    .await
                    .iter()
                    .any(|(id, _, _)| id == "hub.test")
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        // The destination may still be running after loss of the return path.
        gate.resume.notify_one();
        hub.connect(&addr(peer_id, peer)).await.unwrap();
        excess
            .deliver_with_ack(Box::new(Work(5)), wait)
            .await
            .unwrap();
        seen(&mut received, 5).await;
    }
    for peer in [&first, &second, &edge, &hub, &target] {
        peer.shutdown().await.unwrap();
    }
}
