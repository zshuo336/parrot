// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_api::address::ActorRef;
use parrot_remote::{LocalLookup, NodeAddr, RemoteActorSystem, RemoteConfig};
use std::sync::Arc;

#[derive(serde::Serialize, serde::Deserialize, parrot_api_derive::RemoteMessage)]
#[remote(key = "bin:erl_contract::Add#v1")]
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

async fn entered(dir: &Path, value: u8) {
    let marker = dir.join(format!("entered-{value}"));
    while !marker.exists() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test]
#[ignore = "requires Erlang OTP 27+; run make test-erl-mtls"]
async fn rust_waits_for_deployed_erlang_handler() {
    tokio::time::timeout(Duration::from_secs(40), async {
        let dir = tempfile::tempdir().unwrap();
        let pki = Pki::new();
        let creds = pki.node("reader.test");
        let (mut process, port) = gateway(dir.path(), &pki.node(GATEWAY), None).await;
        let mut operator = gateway_mtls::connect(
            GATEWAY,
            port,
            &pki.node("operator.test"),
            "operator.test",
            TopologyRole::Normal,
        )
        .await
        .unwrap();
        deploy_state(dir.path(), &mut operator).await;
        let mut config = RemoteConfig::tcp("reader.test", None).with_mtls(creds.clone(), []);
        config.callback_capacity = 1;
        let client = RemoteActorSystem::new(config, Arc::new(ClientLookup)).unwrap();
        client.start().await.unwrap();
        client
            .connect(&NodeAddr::tcp(GATEWAY, ([127, 0, 0, 1], port).into()))
            .await
            .unwrap();
        let actor = client
            .remote_ref("parrot://erlang.test/user/state")
            .unwrap();
        let forbidden = client
            .remote_ref("parrot://erlang.test/user/other")
            .unwrap();
        let wait = Duration::from_secs(8);
        for (target, n, reason) in [
            (&forbidden, 50, "actor_access_denied"),
            (&actor, 0, "zero_rejected"),
        ] {
            let err = target
                .deliver_with_ack(Box::new(Add(n)), wait)
                .await
                .unwrap_err();
            assert!(err.to_string().contains(reason), "{err}");
        }
        actor
            .deliver_with_ack(Box::new(Add(7)), wait)
            .await
            .unwrap();
        let gated = |n| {
            let target = actor.clone();
            tokio::spawn(async move { target.deliver_with_ack(Box::new(Add(n)), wait).await })
        };
        let mut first = gated(11);
        entered(dir.path(), 11).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(200), &mut first)
                .await
                .is_err(),
            "receipt before Erlang handler returned"
        );
        assert_eq!(client.callbacks.len(), 1);
        first.abort();
        assert!(first.await.unwrap_err().is_cancelled());
        assert_eq!(client.callbacks.len(), 0);
        let mut second = gated(3);
        while client.callbacks.len() == 0 {
            tokio::task::yield_now().await;
        }
        std::fs::write(dir.path().join("release-11"), []).unwrap();
        entered(dir.path(), 3).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(200), &mut second)
                .await
                .is_err(),
            "late Erlang receipt completed the next request"
        );
        std::fs::write(dir.path().join("release-3"), []).unwrap();
        second.await.unwrap().unwrap();
        assert_eq!(client.callbacks.len(), 0);

        let mut inspect =
            gateway_mtls::connect(GATEWAY, port, &creds, "reader.test", TopologyRole::Normal)
                .await
                .unwrap();
        inspect
            .send(Frame::ask(80, "/user/state", "ledger", Bytes::new(), None))
            .await
            .unwrap();
        let ledger = inspect.next().await.unwrap().unwrap();
        assert_eq!(
            (
                ledger.header.frame_type,
                ledger.header.correlation_id,
                ledger.type_key.as_str()
            ),
            (frame_type::REPLY, 80, "ledger")
        );
        assert_eq!(ledger.payload.as_ref(), &[7, 11, 3]);
        client.shutdown().await.unwrap();
        stop_component(&mut operator).await;
        process.kill().await.unwrap();
        println!("ERLANG-COMPLETION PASS ledger=[7,11,3] callback capacity=1");
    })
    .await
    .expect("Erlang completion deadline");
}
