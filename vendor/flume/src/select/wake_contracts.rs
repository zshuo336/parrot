// SPDX-License-Identifier: AGPL-3.0-only
use super::*;

#[test]
fn stolen_receive_rearms_once_and_last_sender_delivers() {
    let (tx, rx) = bounded(1);
    let mut selector = Selector::new().recv(&rx, |result| result);
    let receive = &mut selector.selections[0];
    assert_eq!(receive.init(), None);
    let (sent, delayed) = tx.try_send_deferred(1);
    sent.unwrap();
    assert_eq!(rx.try_recv(), Ok(1));
    assert_eq!(receive.poll(), None);
    assert_eq!(receive.poll(), None);
    drop(delayed);
    assert_eq!(selector.signalled.lock().pop_front(), Some(0));

    tx.send(2).unwrap();
    assert_eq!(
        selector.signalled.lock().pop_front(),
        Some(0),
        "next value must wake the selector"
    );
    drop(tx);
    assert!(
        selector.signalled.lock().is_empty(),
        "no duplicate registration"
    );
    assert_eq!(receive.poll(), Some(Ok(2)));
    receive.deinit();
    assert_eq!(rx.try_recv(), Err(TryRecvError::Disconnected));
}

// Publish immediately after the real receive arm's speculative empty poll.
// Both notifications are queued on the selector thread before it can park.
struct AfterPoll<'a, T, F> {
    inner: Box<dyn Selection<'a, T> + 'a>,
    action: Option<F>,
}

impl<'a, T, F: FnOnce()> Selection<'a, T> for AfterPoll<'a, T, F> {
    fn init(&mut self) -> Option<T> {
        self.inner.init()
    }
    fn poll(&mut self) -> Option<T> {
        let result = self.inner.poll();
        if let Some(action) = self.action.take() {
            assert!(result.is_none());
            action();
        }
        result
    }
    fn deinit(&mut self) {
        self.inner.deinit();
    }
}

#[test]
fn queued_ready_arm_is_dispatched_after_a_stale_token() {
    let (tx1, rx1) = bounded(1);
    let (tx2, rx2) = bounded(1);
    let mut selector = Selector::new().recv(&rx1, |r| r).recv(&rx2, |r| r);
    let tokens = selector.signalled.clone();
    let inner = selector.selections.pop().unwrap();
    selector.selections.push(Box::new(AfterPoll {
        inner,
        action: Some(|| {
            tx1.send(11).unwrap();
            tx2.send(22).unwrap();
            assert_eq!(rx1.try_recv(), Ok(11));
        }),
    }));
    // The deadline bounds a broken implementation. Polling every arm at the
    // deadline can also find 22, but leaves its notification unconsumed.
    assert_eq!(selector.wait_timeout(Duration::from_secs(3)), Ok(Ok(22)));
    assert!(
        tokens.lock().is_empty(),
        "ready token was stranded until deadline"
    );
}
