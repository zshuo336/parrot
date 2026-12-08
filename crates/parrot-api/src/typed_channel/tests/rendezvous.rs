// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use futures::poll;
use std::sync::Arc;
use std::task::Poll;

type Raw = TypedActorRef<BenchActor, BenchMsg>;

fn bind(tx: &flume::Sender<TypedEnvelope<BenchActor>>) -> (Raw, Arc<EventLifecycle>) {
    let owner = Arc::new(EventLifecycle {
        watch: crate::death_watch::DeathWatch::new(2),
        channel: TypedChannelState::default(),
    });
    let actor =
        Raw::new(tx.clone(), "/raw".into()).with_lifecycle(owner.clone(), DEFAULT_ASK_TIMEOUT);
    (actor, owner)
}

#[tokio::test]
async fn sender_first_tell_survives_close_after_synchronous_claim() {
    let (tx, rx) = flume::bounded(0);
    let (actor, owner) = bind(&tx);
    let mut send = Box::pin(actor.tell(BenchMsg::Echo(37)));
    assert!(poll!(&mut send).is_pending());
    let envelope = rx.try_recv().expect("receiver can claim waiting tell");
    owner.channel.seal();
    assert!(matches!(poll!(send), Poll::Ready(Ok(()))));
    assert!(matches!(envelope.msg, BenchMsg::Echo(37)));
    assert!(envelope.reply.is_none());
    assert!(matches!(rx.try_recv(), Err(flume::TryRecvError::Empty)));
}

#[tokio::test]
async fn sender_first_ask_accepts_reply_before_sender_repoll() {
    let (tx, rx) = flume::bounded(0);
    let (actor, owner) = bind(&tx);
    let mut ask = Box::pin(actor.ask(BenchMsg::Echo(15)));
    assert!(poll!(&mut ask).is_pending());
    let Poll::Ready(Ok(envelope)) = poll!(Box::pin(rx.recv_async())) else {
        panic!("receiver could not claim waiting ask");
    };
    assert!(matches!(envelope.msg, BenchMsg::Echo(15)));
    envelope
        .reply
        .unwrap()
        .try_send(Ok(BenchReply::Echo(19)))
        .unwrap();
    owner.channel.seal();
    assert!(matches!(poll!(ask), Poll::Ready(Ok(BenchReply::Echo(19)))));
    assert!(matches!(rx.try_recv(), Err(flume::TryRecvError::Empty)));
}

#[tokio::test]
async fn receiver_first_handoff_remains_committed_after_business_close() {
    let (tx, rx) = flume::bounded(0);
    let (actor, owner) = bind(&tx);
    let mut receive = Box::pin(rx.recv_async());
    assert!(poll!(&mut receive).is_pending());
    assert!(matches!(
        poll!(Box::pin(actor.tell(BenchMsg::Echo(3)))),
        Poll::Ready(Ok(()))
    ));
    owner.channel.seal_business();
    assert!(matches!(poll!(receive), Poll::Ready(Ok(e)) if matches!(e.msg,BenchMsg::Echo(3))));
}

#[tokio::test]
async fn closed_and_cancelled_offers_yield_to_independent_lifecycle() {
    for final_close in [false, true] {
        let (tx, rx) = flume::bounded(0);
        let (first, owner) = bind(&tx);
        let (second, _) = bind(&tx);
        let mut revoked = Box::pin(first.tell(BenchMsg::Echo(1)));
        let mut cancelled = Box::pin(second.ask(BenchMsg::Echo(2)));
        let mut live = Box::pin(second.tell(BenchMsg::Echo(3)));
        assert!(poll!(&mut revoked).is_pending());
        assert!(poll!(&mut cancelled).is_pending());
        assert!(poll!(&mut live).is_pending());
        drop(cancelled);
        if final_close {
            owner.channel.seal();
        } else {
            owner.channel.seal_business();
        }
        // No sender is repolled before the consumer chooses the first live offer.
        assert!(matches!(rx.try_recv(), Ok(e) if matches!(e.msg, BenchMsg::Echo(3))));
        assert!(matches!(
            poll!(revoked),
            Poll::Ready(Err(ActorError::Stopped))
        ));
        assert!(matches!(poll!(live), Poll::Ready(Ok(()))));
        assert!(matches!(rx.try_recv(), Err(flume::TryRecvError::Empty)));
    }
}

#[tokio::test]
async fn receiver_disconnect_finishes_waiting_ask() {
    let (tx, rx) = flume::bounded(0);
    let (actor, _) = bind(&tx);
    let mut ask = Box::pin(actor.ask_unbounded(BenchMsg::Echo(1)));
    assert!(poll!(&mut ask).is_pending());
    drop(rx);
    assert!(matches!(poll!(ask), Poll::Ready(Err(ActorError::Stopped))));
}

#[tokio::test]
async fn bounded_raw_receiver_releases_capacity_without_engine_notification() {
    let (tx, rx) = flume::bounded(1);
    let (actor, owner) = bind(&tx);
    actor.tell(BenchMsg::Echo(1)).await.unwrap();
    let mut second = Box::pin(actor.tell(BenchMsg::Echo(2)));
    assert!(poll!(&mut second).is_pending());
    assert!(matches!(rx.try_recv(), Ok(e) if matches!(e.msg, BenchMsg::Echo(1))));
    owner.channel.seal_business();
    assert!(matches!(poll!(second), Poll::Ready(Ok(()))));
    assert!(matches!(rx.try_recv(), Ok(e) if matches!(e.msg, BenchMsg::Echo(2))));
    assert!(matches!(rx.try_recv(), Err(flume::TryRecvError::Empty)));
}
