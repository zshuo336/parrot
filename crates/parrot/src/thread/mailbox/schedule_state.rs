// SPDX-License-Identifier: AGPL-3.0-only
use super::WakeHook;
use super::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};

/// Scheduling-slot state ensuring at most one queue entry (and at most one
/// owning worker) per mailbox.
///
/// The state machine is:
/// - `OWNED` bit clear: idle; anyone may acquire the slot and push
///   the mailbox into the scheduling queue.
/// - `OWNED` bit set: the mailbox is either sitting in the
///   scheduling queue or is being processed by a worker. Concurrent enqueue
///   attempts are rejected and recorded in the `WAKE` bit so the owning
///   worker takes over the re-queue on release instead of losing the wakeup.
///
/// This preserves actor semantics: a single actor's mailbox is processed by
/// exactly one worker at a time.
#[derive(Debug, Default)]
pub struct ScheduleState {
    // Ownership and pending wake must change atomically. Two separate bools
    // allow a releasing worker to reclaim a slot already taken by a producer.
    state: AtomicU8,
    // Installers and installed callbacks own the route. Replacing a mailbox
    // hook from user code can therefore release the last scheduler reference.
    wake_route: Mutex<Weak<RwLock<WakeHook>>>,
}

impl ScheduleState {
    const OWNED: u8 = 1;
    const WAKE: u8 = 2;

    /// Publish under the scheduler registration lock, before deschedule can
    /// admit a replacement. Physical hook setters run later and may finish in
    /// any order. They all dispatch through the same mailbox-local route.
    /// Drop the returned former target outside the scheduler lock.
    pub(crate) fn publish_wake(&self, target: WakeHook) -> (WakeHook, Option<WakeHook>) {
        let mut current = self.wake_route.lock().unwrap();
        let (route, previous) = match current.upgrade() {
            Some(route) => {
                let previous = std::mem::replace(&mut *route.write().unwrap(), target);
                (route, Some(previous))
            }
            None => {
                let route = Arc::new(RwLock::new(target));
                *current = Arc::downgrade(&route);
                (route, None)
            }
        };
        let dispatch = Arc::new(move || {
            let target = route.read().unwrap().clone();
            target();
        });
        (dispatch, previous)
    }

    #[cfg(test)]
    pub(crate) fn is_idle(&self) -> bool {
        self.state.load(Ordering::Acquire) == 0
    }

    /// Coalesce a producer wake without acquiring an idle slot. A free slot
    /// must be claimed by the mailbox's currently registered scheduler.
    pub(crate) fn wake_if_owned(&self) -> bool {
        self.state
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |state| {
                (state & Self::OWNED != 0).then_some(state | Self::WAKE)
            })
            .is_ok()
    }

    /// Acquire a free slot, or record a wake for its current owner.
    pub fn try_enqueue(&self) -> bool {
        let mut current = self.state.load(Ordering::Acquire);
        loop {
            let free = current & Self::OWNED == 0;
            let next = if free {
                Self::OWNED
            } else {
                current | Self::WAKE
            };
            match self.state.compare_exchange_weak(
                current,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return free,
                Err(observed) => current = observed,
            }
        }
    }

    /// Release ownership, or retain it for exactly one re-enqueue. The CAS
    /// makes producer takeover and worker re-enqueue mutually exclusive.
    pub fn release(&self, has_more: bool) -> bool {
        let mut current = self.state.load(Ordering::Acquire);
        loop {
            let requeue = has_more || current & Self::WAKE != 0;
            let next = if requeue { Self::OWNED } else { 0 };
            match self.state.compare_exchange_weak(
                current,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return requeue,
                Err(observed) => current = observed,
            }
        }
    }

    /// Discard ownership and pending wakes after terminal processing failure.
    pub fn force_release(&self) {
        // Use the same atomic handoff as worker retirement. The terminal
        // caller discards the wake belonging to the retired turn.
        self.release_pending_wake();
    }

    /// Give up the slot and take any wake that arrived while it was owned.
    pub(crate) fn release_pending_wake(&self) -> bool {
        self.state.swap(0, Ordering::AcqRel) & Self::WAKE != 0
    }
}
