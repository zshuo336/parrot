// SPDX-License-Identifier: AGPL-3.0-only
use parrot_api::typed_channel::TypedChannelState;
use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::task::{Context, RawWaker, RawWakerVTable, Waker};
use std::time::Duration;
use tokio::sync::Notify;

// An executor can change a task's waker on any poll. Record whether an
// independent lifecycle operation finishes while the new waker is cloned.
struct Registration {
    start: mpsc::Sender<()>,
    finished: Mutex<mpsc::Receiver<()>>,
    acknowledged: AtomicUsize,
}

const VTABLE: RawWakerVTable = RawWakerVTable::new(clone_raw, drop_raw, wake_by_ref, drop_raw);

unsafe fn clone_raw(data: *const ()) -> RawWaker {
    // SAFETY: each live waker owns an Arc reference to this Registration.
    let registration = unsafe { &*data.cast::<Registration>() };
    registration.start.send(()).expect("observer is running");
    if registration
        .finished
        .lock()
        .unwrap()
        .recv_timeout(Duration::from_secs(2))
        .is_ok()
    {
        registration.acknowledged.fetch_add(1, Ordering::SeqCst);
    }
    unsafe { Arc::increment_strong_count(data.cast::<Registration>()) };
    RawWaker::new(data, &VTABLE)
}

unsafe fn wake_by_ref(_: *const ()) {}

unsafe fn drop_raw(data: *const ()) {
    // SAFETY: consuming wake and drop each retire exactly one reference.
    drop(unsafe { Arc::from_raw(data.cast::<Registration>()) });
}

fn poll_during_registration<F: Future>(
    mut future: std::pin::Pin<&mut F>,
    notify: impl FnOnce() + Send,
) {
    let (start, cloned) = mpsc::channel();
    let (done, finished) = mpsc::channel();
    let registration = Arc::new(Registration {
        start,
        finished: Mutex::new(finished),
        acknowledged: AtomicUsize::new(0),
    });
    let raw = RawWaker::new(Arc::into_raw(registration.clone()).cast(), &VTABLE);
    // SAFETY: Registration is Send + Sync and VTABLE maintains Arc ownership.
    let waker = unsafe { Waker::from_raw(raw) };
    std::thread::scope(|scope| {
        scope.spawn(move || {
            cloned
                .recv_timeout(Duration::from_secs(5))
                .expect("registration started");
            notify();
            done.send(()).unwrap();
        });
        let result = future.as_mut().poll(&mut Context::from_waker(&waker));
        assert_eq!(registration.acknowledged.load(Ordering::SeqCst), 1);
        assert!(
            result.is_ready(),
            "notification arrived before registration returned"
        );
    });
}

#[test]
fn managed_close_observer_receives_seal_during_first_poll() {
    let state = TypedChannelState::default();
    let mut closed = std::pin::pin!(state.closed());
    poll_during_registration(closed.as_mut(), || state.seal());
    assert!(state.is_sealed());
}

#[test]
fn migrated_waiter_observes_one_notification_and_consumes_one_permit() {
    let notify = Arc::new(Notify::new());
    let mut waiter = Box::pin(notify.clone().notified_owned());
    let mut cx = Context::from_waker(Waker::noop());
    assert!(waiter.as_mut().poll(&mut cx).is_pending());
    poll_during_registration(waiter.as_mut(), || notify.notify_one());
    let mut next = std::pin::pin!(notify.notified());
    assert!(next.as_mut().poll(&mut cx).is_pending());
    notify.notify_one();
    assert!(next.as_mut().poll(&mut cx).is_ready());
}
