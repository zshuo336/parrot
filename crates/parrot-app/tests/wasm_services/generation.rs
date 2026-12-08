// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_api::{receptionist::RegistrationScope, types::ActorResult};
use std::{
    sync::{Mutex, OnceLock},
    task::{Context, Wake, Waker},
};
use tokio::sync::mpsc;

struct Gateway {
    scope: OnceLock<Arc<RegistrationScope>>,
    receiver: Mutex<Option<ReceptionistStream>>,
    close_during_subscribe: bool,
}

#[async_trait::async_trait]
impl ReceptionistGateway for Gateway {
    async fn register_scoped(
        &self,
        _: ReceptionistKey,
        _: String,
        scope: Arc<RegistrationScope>,
    ) -> ActorResult<()> {
        self.scope.set(scope).unwrap();
        Ok(())
    }

    async fn register(&self, _: ReceptionistKey, _: String) -> ActorResult<()> {
        unreachable!("guest registration must use the actor generation")
    }

    async fn deregister(&self, _: ReceptionistKey, _: String) -> ActorResult<()> {
        unreachable!("test does not deregister")
    }

    async fn subscribe(&self, _: ReceptionistKey) -> ActorResult<ReceptionistStream> {
        let receiver = self.receiver.lock().unwrap().take().unwrap();
        if self.close_during_subscribe {
            self.scope.get().unwrap().close();
            std::future::pending::<()>().await;
        }
        Ok(receiver)
    }
}

async fn setup(
    close_during_subscribe: bool,
) -> (
    Harness,
    Arc<Gateway>,
    mpsc::Sender<ReceptionistEvent>,
    BoxedActorRef,
) {
    let harness = Harness::new(all());
    let (sender, receiver) = mpsc::channel(1);
    let gateway = Arc::new(Gateway {
        scope: OnceLock::new(),
        receiver: Mutex::new(Some(receiver.into())),
        close_during_subscribe,
    });
    harness.engine.set_receptionist_gateway(gateway.clone());
    let actor = harness
        .spawn(Some(&config(&[("timeout-ms", "1500")])))
        .await;
    assert_eq!(call(&actor, "register", b"").await, b"ok");
    (harness, gateway, sender, actor)
}

#[tokio::test]
async fn pending_subscription_closes_with_the_generation() {
    guarded(async {
        let (h, _gateway, sender, actor) = setup(true).await;
        assert_eq!(call(&actor, "subscribe", b"").await, b"error:Closed");
        assert!(
            sender.is_closed(),
            "pending gateway receiver must be released"
        );
        actor.stop().await.unwrap();
        h.engine.shutdown_internal().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn dequeue_that_closes_the_generation_retires_the_guest_handle() {
    struct Close(Arc<RegistrationScope>);
    impl Wake for Close {
        fn wake(self: Arc<Self>) {
            self.0.close();
        }
    }

    guarded(async {
        let (h, gateway, sender, actor) = setup(false).await;
        let handle = call(&actor, "subscribe", b"").await;
        assert_eq!(handle.len(), 8);
        sender
            .try_send(ReceptionistEvent::Registered {
                key: key(),
                remote_path: "/user/provider".into(),
            })
            .unwrap();
        // Releasing the queue slot wakes this producer during recv.
        let scope = gateway.scope.get().unwrap();
        let waker = Waker::from(Arc::new(Close(scope.clone())));
        let mut reservation = std::pin::pin!(sender.reserve());
        assert!(reservation
            .as_mut()
            .poll(&mut Context::from_waker(&waker))
            .is_pending());
        let result = call(&actor, "next", &handle).await;
        assert!(scope.with_live(|| ()).is_err());
        assert_eq!(result, b"error:Closed", "event escaped a closed generation");
        assert!(sender.is_closed());
        assert_eq!(call(&actor, "next", &handle).await, b"error:InvalidHandle");
        actor.stop().await.unwrap();
        h.engine.shutdown_internal().await.unwrap();
    })
    .await;
}
