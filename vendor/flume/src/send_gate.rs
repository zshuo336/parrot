// SPDX-License-Identifier: AGPL-3.0-only
//! Lifecycle-scoped offers on a shared channel.
use super::{deferred::notify_safely, *};
use std::{
    any::Any,
    collections::HashMap,
    future::Future,
    pin::Pin,
    sync::Mutex,
    task::{Context, Poll, Waker},
};

type GateWaiters = HashMap<usize, Arc<Hook<(), dyn Signal>>>;

/// Admission shared by a group of senders on one or more channels.
#[derive(Default)]
pub struct SendGate {
    closed: Arc<AtomicBool>,
    waiting: Mutex<GateWaiters>,
}

impl SendGate {
    /// Reject new sends and revoke offers which have not been claimed. Drop the
    /// returned guard outside application locks to notify their senders.
    pub fn close_deferred(&self) -> DeferredSendWakes<()> {
        let mut wakes = DeferredSendWakes::new();
        let mut waiting = self.waiting.lock().unwrap();
        self.closed.store(true, Ordering::Release);
        for (_, hook) in waiting.drain() {
            wakes.push(hook);
        }
        wakes
    }

    /// Commit immediately when possible, otherwise register a revocable offer
    /// with the receiver. Drop the wake guard outside application locks.
    pub fn send_deferred<'a, T: Send>(
        &'a self,
        tx: &'a Sender<T>,
        msg: T,
    ) -> (GuardedSend<'a, T>, DeferredSendWakes<T>) {
        let mut wakes = DeferredSendWakes::new();
        let mut chan = wait_lock(&tx.shared.chan);
        let admission = if self.closed.load(Ordering::Acquire) || tx.is_disconnected() {
            Err(SendError(msg))
        } else if let Err(msg) = chan.try_deliver(msg, &mut wakes) {
            let mut waiting = self.waiting.lock().unwrap();
            if self.closed.load(Ordering::Acquire) {
                Err(SendError(msg))
            } else {
                let signal = Arc::new(OfferSignal {
                    closed: self.closed.clone(),
                    ready: AtomicBool::new(false),
                    waker: Mutex::new(None),
                });
                waiting.insert(signal.key(), Hook::trigger(signal.clone()));
                let hook = Hook::slot(Some(msg), signal);
                chan.sending
                    .as_mut()
                    .expect("bounded offer")
                    .1
                    .push_back(hook.clone());
                Ok(Some(Offer {
                    tx,
                    gate: self,
                    hook,
                }))
            }
        } else {
            Ok(None)
        };
        (GuardedSend { admission }, wakes)
    }
}

struct OfferSignal {
    closed: Arc<AtomicBool>,
    ready: AtomicBool,
    waker: Mutex<Option<Waker>>,
}

impl OfferSignal {
    fn key(&self) -> usize {
        self as *const Self as usize
    }

    // Registration is shared by transport completion and gate revocation.
    // Clone and retire user wakers outside all locks. Recheck after a clone
    // because it may itself receive the value or close the gate.
    fn poll_ready(&self, cx: &Context<'_>) -> bool {
        if self.ready.load(Ordering::Acquire) {
            return true;
        }
        if self
            .waker
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|w| w.will_wake(cx.waker()))
        {
            return self.ready.load(Ordering::Acquire);
        }
        let replacement = cx.waker().clone();
        let previous = self.waker.lock().unwrap().replace(replacement);
        notify_safely(|| drop(previous));
        self.ready.load(Ordering::Acquire)
    }
}

impl Signal for Arc<OfferSignal> {
    fn accepts_send(&self) -> bool {
        !self.closed.load(Ordering::Acquire)
    }
    fn prepare(&self) {
        self.ready.store(true, Ordering::Release);
    }
    fn fire(&self) -> bool {
        let waker = self.waker.lock().unwrap().take();
        if let Some(waker) = waker {
            notify_safely(|| waker.wake());
        }
        false
    }
    fn as_any(&self) -> &(dyn Any + 'static) {
        self
    }
    fn as_ptr(&self) -> *const () {
        Arc::as_ptr(self).cast()
    }
}

impl Drop for OfferSignal {
    fn drop(&mut self) {
        let waker = self.waker.get_mut().unwrap().take();
        notify_safely(|| drop(waker));
    }
}

struct Offer<'a, T> {
    tx: &'a Sender<T>,
    gate: &'a SendGate,
    hook: Arc<Hook<T, Arc<OfferSignal>>>,
}

impl<T> Offer<'_, T> {
    fn withdraw(&self, chan: &mut Chan<T>) {
        chan.sending
            .as_mut()
            .expect("bounded offer")
            .1
            .retain(|h| h.signal().as_ptr() != self.hook.signal().as_ptr());
    }
}

impl<T> Drop for Offer<'_, T> {
    fn drop(&mut self) {
        // A receiver removes the hook before taking its value. Completion and
        // cancellation both own a strong hook reference beyond these locks.
        if !self.hook.is_empty() {
            self.withdraw(&mut wait_lock(&self.tx.shared.chan));
        }
        self.gate
            .waiting
            .lock()
            .unwrap()
            .remove(&self.hook.signal().key());
    }
}

/// Receipt for a gated send. Dropping it withdraws an unclaimed offer.
#[must_use = "await the send receipt or drop it to withdraw the offer"]
pub struct GuardedSend<'a, T> {
    admission: Result<Option<Offer<'a, T>>, SendError<T>>,
}

impl<T> Unpin for GuardedSend<'_, T> {}

impl<T> Future for GuardedSend<'_, T> {
    type Output = Result<(), SendError<T>>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if let Ok(Some(offer)) = &self.admission {
            if !offer.hook.signal().poll_ready(cx) {
                return Poll::Pending;
            }
        }
        Poll::Ready(match std::mem::replace(&mut self.admission, Ok(None)) {
            Ok(Some(offer)) => {
                // Join a receive that observed an open gate just before close.
                let mut chan = wait_lock(&offer.tx.shared.chan);
                match offer.hook.try_take() {
                    Some(msg) => {
                        offer.withdraw(&mut chan);
                        Err(SendError(msg))
                    }
                    None => Ok(()),
                }
            }
            immediate => immediate.map(|_| ()),
        })
    }
}
