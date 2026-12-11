//! A destructor panic must not strand the rest of a managed typed mailbox.
use parrot::thread::system::ThreadActorSystem;
use parrot_api::{
    message::Message,
    types::{ActorResult, BoxedFuture},
};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
struct Payload(Arc<AtomicUsize>);
impl Drop for Payload {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}
struct PanicPayload(Arc<AtomicUsize>);
impl Drop for PanicPayload {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
        panic!("payload destructor failed");
    }
}
struct CleanupQueue(tokio::sync::mpsc::UnboundedSender<&'static str>);
impl Drop for CleanupQueue {
    fn drop(&mut self) {
        let _ = self.0.send("actor_drop");
    }
}
enum CleanupCommand {
    Hold,
    ReplyAfter(tokio::sync::oneshot::Receiver<()>),
    Bomb(PanicPayload),
    Tracked(Payload),
}
impl Message for CleanupCommand {
    type Result = ();
}
impl parrot_api::typed::ParrotTypedDispatch for CleanupQueue {
    type Msg = CleanupCommand;
    type Reply = ();
    fn dispatch(&mut self, message: CleanupCommand) -> BoxedFuture<'_, ActorResult<()>> {
        Box::pin(async move {
            match message {
                CleanupCommand::Hold => {
                    let _ = self.0.send("held");
                    std::future::pending().await
                }
                CleanupCommand::ReplyAfter(gate) => {
                    gate.await.unwrap();
                    Ok(())
                }
                CleanupCommand::Bomb(payload) => {
                    drop(payload);
                    Ok(())
                }
                CleanupCommand::Tracked(payload) => {
                    drop(payload);
                    Ok(())
                }
            }
        })
    }
}
impl parrot_api::typed::ParrotMsgVariant<CleanupQueue> for CleanupCommand {
    fn inject(message: Self) -> Self {
        message
    }
    fn extract(_: ()) -> ActorResult<()> {
        Ok(())
    }
}
#[tokio::test]
async fn panicking_queued_destructor_does_not_strand_following_payloads() {
    let system = ThreadActorSystem::shared(Default::default());
    let (events, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    let actor = system
        .spawn_typed::<CleanupQueue, CleanupCommand>(CleanupQueue(events), "/cleanup")
        .await
        .unwrap();
    actor.tell(CleanupCommand::Hold).await.unwrap();
    assert_eq!(
        tokio::time::timeout(std::time::Duration::from_secs(1), receiver.recv())
            .await
            .unwrap()
            .unwrap(),
        "held"
    );
    let dropped = Arc::new(AtomicUsize::new(0));
    actor
        .tell(CleanupCommand::Bomb(PanicPayload(dropped.clone())))
        .await
        .unwrap();
    actor
        .tell(CleanupCommand::Tracked(Payload(dropped.clone())))
        .await
        .unwrap();
    let result = actor.stop().await;
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("payload destructor failed")
    );
    assert_eq!(dropped.load(Ordering::SeqCst), 2);
    assert_eq!(
        tokio::time::timeout(std::time::Duration::from_secs(1), receiver.recv())
            .await
            .unwrap()
            .unwrap(),
        "actor_drop"
    );
    system.shutdown_internal().await.unwrap();
}

struct FailingReplyWake(std::sync::atomic::AtomicBool);
impl std::task::Wake for FailingReplyWake {
    fn wake(self: Arc<Self>) {
        assert!(
            self.0.swap(true, Ordering::SeqCst),
            "typed reply wake failed"
        );
    }
}

async fn verify_reply_wake_retirement(
    actor: parrot_api::typed_channel::TypedActorRef<CleanupQueue, CleanupCommand>,
    mut events: tokio::sync::mpsc::UnboundedReceiver<&'static str>,
) {
    use std::future::Future;
    use std::task::{Context, Waker};

    let (release, gate) = tokio::sync::oneshot::channel();
    let mut ask = Box::pin(actor.ask_unbounded(CleanupCommand::ReplyAfter(gate)));
    let waker = Waker::from(Arc::new(FailingReplyWake(false.into())));
    assert!(
        ask.as_mut()
            .poll(&mut Context::from_waker(&waker))
            .is_pending()
    );
    // While the handler is gated, the ASK has registered for its reply.
    // The queued destructor fails later. It must run without replacing the
    // notification failure in the actor's first physical cleanup receipt.
    let drops = Arc::new(AtomicUsize::new(0));
    actor
        .tell(CleanupCommand::Bomb(PanicPayload(drops.clone())))
        .await
        .unwrap();
    release.send(()).unwrap();
    assert_eq!(
        tokio::time::timeout(std::time::Duration::from_secs(5), events.recv())
            .await
            .unwrap(),
        Some("actor_drop")
    );
    ask.await
        .expect("the reply was committed before notification");
    for _ in 0..2 {
        let err = tokio::time::timeout(std::time::Duration::from_secs(5), actor.stop())
            .await
            .expect("retirement finishes")
            .unwrap_err();
        assert!(
            matches!(err, parrot_api::errors::ActorError::Panic(ref text) if text.contains("typed reply wake failed")),
            "{err:?}"
        );
    }
    assert_eq!(drops.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn thread_retains_reply_wake_failure_at_retirement() {
    let system = ThreadActorSystem::shared(Default::default());
    let (events, rx) = tokio::sync::mpsc::unbounded_channel();
    let actor = system
        .spawn_typed(CleanupQueue(events), "/thread-wake")
        .await
        .unwrap();
    verify_reply_wake_retirement(actor, rx).await;
    system.shutdown_internal().await.unwrap();
}

#[actix::test]
async fn actix_retains_reply_wake_failure_at_retirement() {
    let system = Arc::new(
        parrot::actix::ActixActorSystem::with_arbiter_count(1)
            .await
            .unwrap(),
    );
    let (events, rx) = tokio::sync::mpsc::unbounded_channel();
    let actor = system
        .spawn_typed(CleanupQueue(events), "/actix-wake")
        .await
        .unwrap();
    verify_reply_wake_retirement(actor, rx).await;
    system.as_ref().clone().shutdown().await.unwrap();
}

async fn verify_capacity_wake(
    actor: parrot_api::typed_channel::TypedActorRef<CleanupQueue, CleanupCommand>,
) {
    use std::future::Future;
    use std::task::{Context, Waker};

    let drops = Arc::new(AtomicUsize::new(0));
    let (release, gate) = tokio::sync::oneshot::channel();
    actor.tell(CleanupCommand::ReplyAfter(gate)).await.unwrap();
    // With one mailbox slot, this completes only after the worker took the gate.
    actor
        .tell(CleanupCommand::Tracked(Payload(drops.clone())))
        .await
        .unwrap();
    let mut waiting = std::pin::pin!(actor.tell(CleanupCommand::Tracked(Payload(drops.clone()))));
    let observer = Arc::new(FailingReplyWake(false.into()));
    let waker = Waker::from(observer.clone());
    assert!(
        waiting
            .as_mut()
            .poll(&mut Context::from_waker(&waker))
            .is_pending()
    );
    release.send(()).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !observer.0.load(Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }
        waiting
            .await
            .expect("sender can finish after its notification");
        let (ready, gate) = tokio::sync::oneshot::channel();
        ready.send(()).unwrap();
        actor
            .ask(CleanupCommand::ReplyAfter(gate))
            .await
            .expect("worker still answers after dequeue");
    })
    .await
    .expect("mailbox did not make progress");
    assert_eq!(drops.load(Ordering::SeqCst), 2);
    actor
        .stop()
        .await
        .expect("worker and buffered inputs retire");
}

#[tokio::test]
async fn thread_capacity_wake_does_not_retire_actor() {
    let system = ThreadActorSystem::shared(parrot::thread::ThreadActorSystemConfig {
        default_mailbox_capacity: 1,
        ..Default::default()
    });
    let (events, _rx) = tokio::sync::mpsc::unbounded_channel();
    let actor = system
        .spawn_typed(CleanupQueue(events), "/thread-capacity")
        .await
        .unwrap();
    verify_capacity_wake(actor).await;
    system.shutdown_internal().await.unwrap();
}

#[actix::test]
async fn actix_capacity_wake_does_not_retire_actor() {
    let system = Arc::new(
        parrot::actix::ActixActorSystem::with_settings(parrot::actix::ActixSystemSettings {
            arbiter_count: 1,
            mailbox_capacity: 1,
            ..Default::default()
        })
        .await
        .unwrap(),
    );
    let (events, _rx) = tokio::sync::mpsc::unbounded_channel();
    let actor = system
        .spawn_typed(CleanupQueue(events), "/actix-capacity")
        .await
        .unwrap();
    verify_capacity_wake(actor).await;
    system.as_ref().clone().shutdown().await.unwrap();
}
