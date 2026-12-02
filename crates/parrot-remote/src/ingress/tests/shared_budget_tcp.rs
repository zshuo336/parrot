// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use crate::{transport::RuntimeKnobs, NodeAddr, RemoteActorRef, RemoteActorSystem, RemoteConfig};
use tokio::sync::Notify;

#[derive(Default)]
struct Target {
    lookup_started: Notify,
    release: Notify,
    deliveries: Arc<std::sync::Mutex<Vec<u8>>>,
}

#[async_trait]
impl LocalLookup for Target {
    async fn lookup(&self, path: &str) -> Option<BoxedActorRef> {
        if path == "/user/hold" {
            self.lookup_started.notify_one();
            self.release.notified().await;
        } else if path != "/user/echo" {
            return None;
        }
        RecordingLookup(self.deliveries.clone())
            .lookup("/user/echo")
            .await
    }
}

async fn until(condition: impl Fn() -> bool, message: &str) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !condition() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect(message);
}

async fn start(knobs: RuntimeKnobs) -> (Arc<RemoteActorSystem>, Arc<Target>) {
    let target = Arc::new(Target::default());
    let mut cfg = RemoteConfig::tcp("sink", Some("127.0.0.1:0".parse().unwrap()));
    cfg.knobs = Some(knobs);
    cfg.heartbeat_enabled = false;
    let server = RemoteActorSystem::new(cfg, target.clone()).unwrap();
    server.start().await.unwrap();
    (server, target)
}

struct Client {
    sys: Arc<RemoteActorSystem>,
    echo: RemoteActorRef,
    link: FrameSender,
}

impl Client {
    async fn connect(name: &str, server: &RemoteActorSystem) -> Self {
        let mut config = RemoteConfig::tcp(name, None);
        config.heartbeat_enabled = false;
        let sys = RemoteActorSystem::new(config, Arc::new(TestLookup)).unwrap();
        sys.start().await.unwrap();
        sys.connect(&NodeAddr::tcp("sink", server.local_addr().unwrap()))
            .await
            .unwrap();
        let echo = sys.remote_ref("parrot://sink/user/echo").unwrap();
        let link = sys.links_snapshot().await.pop().unwrap().1;
        assert!(link.tell_window.is_some());
        Self { sys, echo, link }
    }

    async fn probe(&self, value: u64) {
        let reply = self.echo.send(Box::new(TestAsk(value))).await.unwrap();
        assert_eq!(reply.downcast::<TestAsk>().unwrap().0, value);
        let links = self.sys.links_snapshot().await;
        assert_eq!(links.len(), 1);
        assert!(links[0].1.same_connection(&self.link) && !self.link.is_closed());
    }
}

async fn disconnect_waiter(knobs: RuntimeKnobs) {
    let (server, target) = start(knobs).await;
    let holder = Client::connect("src-0", &server).await;
    let leaving = Client::connect("src-1", &server).await;
    let survivor = Client::connect("src-2", &server).await;
    let overflow = Client::connect("src-3", &server).await;
    let replacement = Client::connect("src-4", &server).await;
    let budget = &server.ingress.reorder_budget;
    let run = async {
        holder
            .sys
            .remote_ref("parrot://sink/user/hold")
            .unwrap()
            .deliver(Box::new(TestAsk(11)))
            .await
            .unwrap();
        target.lookup_started.notified().await;
        assert_eq!(budget.usage().1, 1);
        leaving.echo.deliver(Box::new(TestAsk(21))).await.unwrap();
        until(|| budget.usage().1 == 2, "first source waiting for bytes").await;
        survivor.echo.deliver(Box::new(TestAsk(31))).await.unwrap();
        until(|| budget.usage().1 == 3, "second source waiting for bytes").await;
        assert_eq!(budget.usage().0, 1);
        overflow.echo.deliver(Box::new(TestAsk(41))).await.unwrap();
        overflow.link.closed().await;
        assert_eq!(budget.usage().1, 3);
        survivor.probe(92).await;

        leaving.sys.shutdown().await.unwrap();
        until(
            || budget.usage().1 == 2,
            "disconnect must release the frame slot before any delivery",
        )
        .await;
        assert_eq!(budget.usage().0, 1);
        assert!(target.deliveries.lock().unwrap().is_empty());
        replacement
            .echo
            .deliver(Box::new(TestAsk(51)))
            .await
            .unwrap();
        until(
            || budget.usage().1 == 3,
            "new source occupies the freed slot",
        )
        .await;
        replacement.probe(94).await;
        target.release.notify_one();
        until(
            || target.deliveries.lock().unwrap().len() >= 3,
            "survivors resume",
        )
        .await;
        assert_eq!(target.deliveries.lock().unwrap().as_slice(), [11, 31, 51]);
        for (client, marker) in [(&holder, 12), (&survivor, 32), (&replacement, 52)] {
            client.probe(marker).await;
            client
                .echo
                .deliver(Box::new(TestAsk(marker)))
                .await
                .unwrap();
            until(
                || target.deliveries.lock().unwrap().last() == Some(&(marker as u8)),
                "follow-up delivery",
            )
            .await;
        }
        until(
            || budget.usage() == (3, 0, 0),
            "all frame and byte permits returned",
        )
        .await;
        assert_eq!(
            target.deliveries.lock().unwrap().as_slice(),
            [11, 31, 51, 12, 32, 52]
        );
    };
    tokio::time::timeout(Duration::from_secs(12), run)
        .await
        .unwrap();
    for client in [holder, survivor, overflow, replacement] {
        client.sys.shutdown().await.unwrap();
    }
    server.shutdown().await.unwrap();
    assert!(budget.is_empty());
}

#[tokio::test]
async fn disconnect_frees_an_occupied_dispatch_slot() {
    disconnect_waiter(RuntimeKnobs {
        inbound_dispatch_capacity: 2,
        reorder_frame_capacity: 16,
        reorder_byte_capacity: 100,
        ..Default::default()
    })
    .await;
}

#[tokio::test]
async fn disconnect_frees_dispatch_bytes_for_another_connection() {
    // Match the encoded payload and the identity strings counted by dispatch.
    let frame = seq_tell_to("sink", 21, 1);
    let size = frame.payload.len() + frame.path.len() + frame.type_key.len() + "src-1".len();
    disconnect_waiter(RuntimeKnobs {
        inbound_dispatch_bytes: 2 * size,
        reorder_frame_capacity: 16,
        reorder_byte_capacity: 100,
        ..Default::default()
    })
    .await;
}

#[tokio::test]
async fn stream_capacity_preserves_owner_and_recovers_after_idle_retirement() {
    let (server, target) = start(RuntimeKnobs {
        reorder_stream_capacity: 1,
        ..Default::default()
    })
    .await;
    let owner = Client::connect("owner", &server).await;
    let refused = Client::connect("refused", &server).await;
    let next = Client::connect("next", &server).await;
    let budget = &server.ingress.reorder_budget;
    let before_idle = async {
        owner
            .sys
            .remote_ref("parrot://sink/user/hold")
            .unwrap()
            .deliver(Box::new(TestAsk(61)))
            .await
            .unwrap();
        target.lookup_started.notified().await;
        refused.echo.deliver(Box::new(TestAsk(62))).await.unwrap();
        refused.link.closed().await;
        owner.probe(71).await;
        assert_eq!(budget.usage().0, 1);
        assert!(target.deliveries.lock().unwrap().is_empty());
        target.release.notify_one();
        until(
            || budget.usage() == (1, 0, 0),
            "owner delivered, worker idle",
        )
        .await;
        assert_eq!(target.deliveries.lock().unwrap().as_slice(), [61]);
    };
    tokio::time::timeout(Duration::from_secs(8), before_idle)
        .await
        .unwrap();
    // Advance only the idle interval. Connect, close and delivery use real sockets.
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(31)).await;
    tokio::time::resume();
    until(|| budget.is_empty(), "idle worker retired").await;
    next.echo.deliver(Box::new(TestAsk(63))).await.unwrap();
    until(
        || target.deliveries.lock().unwrap().len() >= 2,
        "new source delivered",
    )
    .await;
    assert_eq!(target.deliveries.lock().unwrap().as_slice(), [61, 63]);
    next.probe(73).await;
    for client in [owner, refused, next] {
        client.sys.shutdown().await.unwrap();
    }
    server.shutdown().await.unwrap();
    assert!(budget.is_empty());
}
