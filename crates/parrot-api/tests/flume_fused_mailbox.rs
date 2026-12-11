// SPDX-License-Identifier: AGPL-3.0-only
use futures::future::FusedFuture;
use futures::stream::FusedStream;
use futures::{select_biased, FutureExt, SinkExt, StreamExt};

#[tokio::test]
async fn selected_send_reports_success_exactly_once() {
    let (tx, rx) = flume::bounded(1);
    let mut send = tx.send_async(73);
    assert_eq!(
        select_biased! { result = send => result, complete => panic!("skipped send") },
        Ok(())
    );
    select_biased! { _ = send => panic!("completed send selected twice"), complete => {} }
    assert_eq!(rx.try_recv(), Ok(73));
    assert!(rx.is_empty());
}

#[tokio::test]
async fn selected_receive_does_not_consume_the_next_message() {
    let (tx, rx) = flume::bounded(2);
    tx.try_send(11).unwrap();
    tx.try_send(29).unwrap();
    let mut first = rx.recv_async();
    assert_eq!(
        select_biased! { result = first => result, complete => panic!("skipped receive") },
        Ok(11)
    );
    select_biased! { _ = first => panic!("one receive consumed a second item"), complete => {} }
    assert_eq!(rx.try_recv(), Ok(29));
}

#[tokio::test]
async fn selected_disconnected_send_returns_its_unsent_value() {
    let (tx, rx) = flume::bounded::<u8>(0);
    let mut rejected = tx.send_async(41);
    assert!((&mut rejected).now_or_never().is_none());
    drop(rx);
    assert_eq!(
        select_biased! { result = rejected => result, complete => panic!("lost unsent message") },
        Err(flume::SendError(41))
    );
    assert!(rejected.is_terminated());
}

#[tokio::test]
async fn selected_disconnected_receive_returns_its_error() {
    let (tx, rx) = flume::bounded::<u8>(1);
    let mut closed = rx.recv_async();
    assert!((&mut closed).now_or_never().is_none());
    drop(tx);
    assert_eq!(
        select_biased! { result = closed => result, complete => panic!("lost disconnect error") },
        Err(flume::RecvError::Disconnected)
    );
    assert!(closed.is_terminated());
}

#[tokio::test]
async fn queued_handoff_is_observable_after_receiver_disconnects() {
    let (tx, rx) = flume::bounded(0);
    let mut send = tx.send_async(19);
    assert!((&mut send).now_or_never().is_none());
    assert_eq!(rx.try_recv(), Ok(19));
    drop(rx);
    assert_eq!(
        select_biased! { result = send => result, complete => panic!("lost handoff acknowledgement") },
        Ok(())
    );
    assert!(send.is_terminated());
}

#[test]
fn stream_and_sink_remain_reusable_until_drained() {
    futures::executor::block_on(async {
        let (tx, rx) = flume::bounded(2);
        let mut sink = tx.into_sink();
        let mut stream = rx.into_stream();
        sink.send(2).await.unwrap();
        sink.send(5).await.unwrap();
        drop(sink);
        assert!(!stream.is_terminated());
        assert_eq!(stream.next().await, Some(2));
        assert!(!stream.is_terminated());
        assert_eq!(stream.next().await, Some(5));
        assert_eq!(stream.next().await, None);
        assert!(stream.is_terminated());
    });
}
