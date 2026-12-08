// SPDX-License-Identifier: AGPL-3.0-only
#![cfg(feature = "async")]
use flume::{bounded, SendError, SendGate, TryRecvError};
use std::{
    future::Future,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Barrier,
    },
    task::{Context, Poll, Wake, Waker},
};

#[derive(Default)]
struct Observer {
    wakes: AtomicUsize,
    panic: bool,
}

impl Wake for Observer {
    fn wake(self: Arc<Self>) {
        self.wakes.fetch_add(1, Ordering::SeqCst);
        assert!(!self.panic, "test sender callback");
    }
}

#[test]
fn disconnect_is_observable_before_deferred_wake_and_returns_original_input() {
    let gate = SendGate::default();
    let (tx, rx) = bounded(0);
    let value = Arc::new(8);
    let (mut send, _) = gate.send_deferred(&tx, value.clone());
    let count = Arc::new(Observer::default());
    let waker = Waker::from(count.clone());
    let mut cx = Context::from_waker(&waker);
    assert!(std::pin::Pin::new(&mut send).poll(&mut cx).is_pending());
    let wakes = rx.disconnect_deferred();
    assert_eq!(count.wakes.load(Ordering::SeqCst), 0);
    let Poll::Ready(Err(SendError(returned))) = std::pin::Pin::new(&mut send).poll(&mut cx) else {
        panic!("closed transport must return the unsent value");
    };
    assert!(Arc::ptr_eq(&value, &returned));
    drop(wakes);
    assert_eq!(rx.try_recv(), Err(TryRecvError::Disconnected));
}

#[test]
fn sender_callback_panic_preserves_received_value_and_accurate_receipt() {
    let gate = SendGate::default();
    let (tx, rx) = bounded(0);
    let (mut send, _) = gate.send_deferred(&tx, 41);
    let observer = Arc::new(Observer {
        panic: true,
        ..Default::default()
    });
    let waker = Waker::from(observer.clone());
    let mut cx = Context::from_waker(&waker);
    assert!(std::pin::Pin::new(&mut send).poll(&mut cx).is_pending());
    assert_eq!(rx.try_recv(), Ok(41));
    assert_eq!(observer.wakes.load(Ordering::SeqCst), 1);
    drop(gate.close_deferred());
    assert_eq!(
        std::pin::Pin::new(&mut send).poll(&mut cx),
        Poll::Ready(Ok(()))
    );
    assert_eq!(rx.try_recv(), Err(TryRecvError::Empty));
}

#[test]
fn replacing_sender_waker_releases_old_registration_and_wakes_latest() {
    let gate = SendGate::default();
    let (tx, rx) = bounded(0);
    let (mut send, _) = gate.send_deferred(&tx, 41);
    let old = Arc::new(Observer::default());
    let latest = Arc::new(Observer::default());
    for observer in [&old, &latest] {
        let waker = Waker::from(observer.clone());
        assert!(std::pin::Pin::new(&mut send)
            .poll(&mut Context::from_waker(&waker))
            .is_pending());
    }
    assert_eq!(Arc::strong_count(&old), 1);
    assert_eq!(rx.recv(), Ok(41));
    assert_eq!(old.wakes.load(Ordering::SeqCst), 0);
    assert_eq!(latest.wakes.load(Ordering::SeqCst), 1);
    assert_eq!(futures::executor::block_on(send), Ok(()));
    assert_eq!(Arc::strong_count(&latest), 1);
}

#[test]
fn cancel_retires_only_the_unclaimed_value_once() {
    struct Value(Arc<AtomicUsize>);
    impl Drop for Value {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    let gate = SendGate::default();
    let (tx, rx) = bounded(0);
    let count = Arc::new(AtomicUsize::new(0));
    let (unused, _) = gate.send_deferred(&tx, Value(count.clone()));
    drop(unused);
    assert_eq!(count.load(Ordering::SeqCst), 1);
    assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
    let (claimed, _) = gate.send_deferred(&tx, Value(count.clone()));
    let value = rx.try_recv().unwrap();
    drop(claimed);
    assert_eq!(count.load(Ordering::SeqCst), 1);
    drop(value);
    assert_eq!(count.load(Ordering::SeqCst), 2);
}

#[test]
fn racing_claim_and_gate_close_conserve_ownership() {
    for sequence in 0..128 {
        let gate = SendGate::default();
        let (tx, rx) = bounded(0);
        let (receipt, _) = gate.send_deferred(&tx, sequence);
        let barrier = Barrier::new(2);
        let received = std::thread::scope(|scope| {
            let claim = scope.spawn(|| {
                barrier.wait();
                rx.try_recv()
            });
            barrier.wait();
            drop(gate.close_deferred());
            claim.join().unwrap()
        });
        match received {
            Ok(value) => {
                assert_eq!(value, sequence);
                assert_eq!(futures::executor::block_on(receipt), Ok(()));
            }
            Err(TryRecvError::Empty) => {
                assert_eq!(
                    futures::executor::block_on(receipt),
                    Err(SendError(sequence))
                );
            }
            Err(e) => panic!("unexpected receiver disconnection: {}", e),
        }
        assert_eq!(rx.try_recv(), Err(TryRecvError::Empty));
    }
}

#[test]
fn gate_close_across_channels_wakes_each_waiter_after_revocation() {
    let gate = SendGate::default();
    let (first, rx1) = bounded(0);
    let (second, rx2) = bounded(0);
    let (mut one, _) = gate.send_deferred(&first, 17);
    let (mut two, _) = gate.send_deferred(&second, 23);
    let a = Arc::new(Observer::default());
    let b = Arc::new(Observer::default());
    for (receipt, observer) in [(&mut one, &a), (&mut two, &b)] {
        let w = Waker::from(observer.clone());
        assert!(std::pin::Pin::new(receipt)
            .poll(&mut Context::from_waker(&w))
            .is_pending());
    }
    let wakes = gate.close_deferred();
    drop(gate.close_deferred());
    assert_eq!(a.wakes.load(Ordering::SeqCst), 0);
    assert_eq!(b.wakes.load(Ordering::SeqCst), 0);
    drop(wakes);
    assert_eq!(a.wakes.load(Ordering::SeqCst), 1);
    assert_eq!(b.wakes.load(Ordering::SeqCst), 1);
    assert_eq!(rx1.try_recv(), Err(TryRecvError::Empty));
    assert_eq!(rx2.try_recv(), Err(TryRecvError::Empty));
    assert_eq!(futures::executor::block_on(one), Err(SendError(17)));
    assert_eq!(futures::executor::block_on(two), Err(SendError(23)));
}

#[cfg(feature = "select")]
#[test]
fn selector_claims_live_offer_behind_revoked_sender() {
    let retired = SendGate::default();
    let live = SendGate::default();
    let (tx, rx) = bounded(0);
    let (first, _) = retired.send_deferred(&tx, 1);
    let (second, _) = live.send_deferred(&tx, 2);
    let wakes = retired.close_deferred();
    let item = flume::Selector::new()
        .recv(&rx, |r| r.unwrap())
        .wait_timeout(std::time::Duration::from_secs(1));
    assert_eq!(item.unwrap(), 2);
    assert_eq!(futures::executor::block_on(second), Ok(()));
    assert_eq!(futures::executor::block_on(first), Err(SendError(1)));
    drop(wakes);
    assert_eq!(rx.try_recv(), Err(TryRecvError::Empty));
}

#[test]
fn ordinary_sender_wake_preserves_an_earlier_committed_head() {
    let (tx, rx) = bounded(1);
    let gate = SendGate::default();
    let (first, _) = gate.send_deferred(&tx, 17);
    assert_eq!(futures::executor::block_on(first), Ok(()));
    let mut second = Box::pin(tx.send_async(23));
    let observer = Arc::new(Observer {
        panic: true,
        ..Default::default()
    });
    let waker = Waker::from(observer.clone());
    assert!(second
        .as_mut()
        .poll(&mut Context::from_waker(&waker))
        .is_pending());
    assert_eq!(rx.try_recv(), Ok(17));
    assert_eq!(observer.wakes.load(Ordering::SeqCst), 1);
    assert_eq!(futures::executor::block_on(second), Ok(()));
    assert_eq!(rx.try_recv(), Ok(23));
    assert_eq!(rx.try_recv(), Err(TryRecvError::Empty));
}
