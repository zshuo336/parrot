// SPDX-License-Identifier: AGPL-3.0-only
use super::{TlsConfig, NODE};
use parrot_api::address::ActorRef;
use parrot_remote::{LocalLookup, NodeAddr, RemoteActorSystem, RemoteConfig};
use std::{path::Path, sync::Arc, time::Duration};

#[derive(serde::Serialize, serde::Deserialize, parrot_api_derive::RemoteMessage)]
#[remote(key = "bin:ray_contract::Add#v1")]
struct Add(u8);
impl parrot_api::Message for Add {
    type Result = ();
}

struct ClientLookup;
#[async_trait::async_trait]
impl LocalLookup for ClientLookup {
    async fn lookup(&self, _: &str) -> Option<Box<dyn ActorRef>> {
        None
    }
}

pub async fn exercise(port: u16, creds: &TlsConfig, dir: &Path) {
    let mut config = RemoteConfig::tcp("reader.test", None).with_mtls(creds.clone(), []);
    config.callback_capacity = 1;
    let client = RemoteActorSystem::new(config, Arc::new(ClientLookup)).unwrap();
    client.start().await.unwrap();
    client
        .connect(&NodeAddr::tcp(NODE, ([127, 0, 0, 1], port).into()))
        .await
        .unwrap();
    let actor = client.remote_ref("parrot://ray.test/user/state").unwrap();
    let wait = Duration::from_secs(10);
    actor
        .deliver_with_ack(Box::new(Add(7)), wait)
        .await
        .unwrap();
    let rejected = actor
        .deliver_with_ack(Box::new(Add(0)), wait)
        .await
        .unwrap_err();
    assert!(rejected.to_string().contains("zero rejected"), "{rejected}");

    let blocked = tokio::spawn({
        let actor = actor.clone();
        async move { actor.deliver_with_ack(Box::new(Add(11)), wait).await }
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        while !dir.join("entered").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("Ray must enter the blocked handler");
    assert!(!blocked.is_finished());
    assert_eq!(client.callbacks.len(), 1);
    blocked.abort();
    assert!(blocked.await.unwrap_err().is_cancelled());
    assert_eq!(client.callbacks.len(), 0);
    std::fs::write(dir.join("release"), []).unwrap();
    actor
        .deliver_with_ack(Box::new(Add(3)), wait)
        .await
        .unwrap();
    assert_eq!(client.callbacks.len(), 0);
    client.shutdown().await.unwrap();
}
