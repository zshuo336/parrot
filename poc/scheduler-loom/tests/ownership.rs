// SPDX-License-Identifier: AGPL-3.0-only
use loom::sync::{Arc, atomic};
use loom::thread;
use std::sync::atomic::Ordering;

type WakeHook = std::sync::Arc<dyn Fn() + Send + Sync>;

#[path = "../../../crates/parrot/src/thread/mailbox/schedule_state.rs"]
mod schedule_state;
use schedule_state::ScheduleState;

#[test]
fn release_or_producer_takes_exactly_one_turn() {
    loom::model(|| {
        let slot = Arc::new(ScheduleState::default());
        let message = Arc::new(atomic::AtomicUsize::new(0));
        assert!(slot.is_idle());
        assert!(slot.try_enqueue());
        let producer = {
            let slot = slot.clone();
            let message = message.clone();
            thread::spawn(move || {
                message.store(41, Ordering::Relaxed);
                slot.try_enqueue()
            })
        };
        let retained = slot.release(false);
        // Read before joining: the slot itself must publish the producer's work.
        let visible = retained.then(|| message.load(Ordering::Relaxed));
        assert_ne!(retained, producer.join().unwrap());
        if let Some(value) = visible {
            assert_eq!(value, 41);
        }
        assert!(!slot.release(false));
        assert!(slot.try_enqueue());
    });
}

#[test]
fn concurrent_producers_coalesce_without_duplicating_queue_entries() {
    loom::model(|| {
        let slot = Arc::new(ScheduleState::default());
        let first = {
            let slot = slot.clone();
            thread::spawn(move || slot.try_enqueue())
        };
        let second = slot.try_enqueue();
        assert_ne!(second, first.join().unwrap());
        assert!(
            slot.release(false),
            "the losing producer left work for the owner"
        );
        assert!(!slot.release(false), "one coalesced turn consumes the wake");
        assert!(slot.try_enqueue());
    });
}

#[test]
fn backlog_retains_exclusive_ownership_while_a_producer_wakes() {
    loom::model(|| {
        let slot = Arc::new(ScheduleState::default());
        assert!(slot.try_enqueue());
        let producer = {
            let slot = slot.clone();
            thread::spawn(move || slot.try_enqueue())
        };
        let retained = slot.release(true);
        let admitted = producer.join().unwrap();
        assert!(retained);
        assert!(!admitted, "the queue already owns the next turn");
        // A wake recorded after the release may require one more turn.
        if slot.release(false) {
            assert!(!slot.release(false));
        }
        assert!(slot.try_enqueue());
    });
}

#[test]
fn retiring_owner_transfers_a_registration_wake_once() {
    loom::model(|| {
        let slot = Arc::new(ScheduleState::default());
        assert!(slot.try_enqueue());
        let incoming = {
            let slot = slot.clone();
            thread::spawn(move || !slot.wake_if_owned() && slot.try_enqueue())
        };
        // The old scheduler is detached. Any recorded wake goes to the current hook.
        let pending = slot.release_pending_wake();
        let transferred = pending && slot.try_enqueue();
        assert_ne!(
            transferred,
            incoming.join().unwrap(),
            "one entry for the new scheduler"
        );
        assert!(!slot.release(false));
        assert!(slot.try_enqueue());
    });
}

#[test]
fn retiring_worker_observes_every_coalesced_publication() {
    loom::model(|| {
        let slot = Arc::new(ScheduleState::default());
        assert!(slot.try_enqueue());
        let messages = Arc::new([
            atomic::AtomicBool::new(false),
            atomic::AtomicBool::new(false),
        ]);
        let publish = |index: usize| {
            let messages = messages.clone();
            let slot = slot.clone();
            thread::spawn(move || {
                messages[index].store(true, Ordering::Relaxed);
                slot.wake_if_owned()
            })
        };
        let first = publish(0);
        let second = publish(1);
        let pending = slot.release_pending_wake();
        // A thread join would make its publication visible independently of the slot.
        let visible = messages
            .each_ref()
            .map(|message| message.load(Ordering::Relaxed));
        let coalesced = [first.join().unwrap(), second.join().unwrap()];
        assert_eq!(pending, coalesced.contains(&true));
        for (woke_owner, delivered) in coalesced.into_iter().zip(visible) {
            if woke_owner {
                assert!(delivered, "a coalesced wake did not publish its message");
            }
        }
        assert!(
            slot.try_enqueue(),
            "the next worker must be able to claim the slot"
        );
    });
}

#[test]
fn terminal_release_discards_only_the_old_turn() {
    loom::model(|| {
        let slot = Arc::new(ScheduleState::default());
        assert!(slot.try_enqueue());
        assert!(!slot.try_enqueue());
        let producer = {
            let slot = slot.clone();
            thread::spawn(move || slot.try_enqueue())
        };
        slot.force_release();
        let new_turn = producer.join().unwrap();
        assert_eq!(slot.wake_if_owned(), new_turn);
        if new_turn {
            assert!(slot.release_pending_wake());
        }
        assert!(slot.try_enqueue());
    });
}

#[test]
fn two_publishers_and_worker_drain_both_messages() {
    loom::model(|| {
        let slot = Arc::new(ScheduleState::default());
        let pending = Arc::new(atomic::AtomicUsize::new(0));
        assert!(slot.try_enqueue());
        let publish = |message| {
            let pending = pending.clone();
            let slot = slot.clone();
            thread::spawn(move || {
                pending.fetch_or(message, Ordering::Relaxed);
                slot.try_enqueue()
            })
        };
        let first = publish(1);
        let second = publish(2);
        let drained = pending.swap(0, Ordering::Relaxed);
        let retained = slot.release(false);
        let admissions = usize::from(retained)
            + usize::from(first.join().unwrap())
            + usize::from(second.join().unwrap());
        assert_eq!(admissions, 1, "one queue entry must cover the next drain");
        let remaining = pending.swap(0, Ordering::Relaxed);
        assert_eq!(drained & remaining, 0, "each message is delivered once");
        assert_eq!(
            drained | remaining,
            3,
            "both published messages are delivered"
        );
        if slot.release(false) {
            assert!(!slot.release(false), "the last coalesced wake is consumed");
        }
        assert!(slot.try_enqueue());
    });
}
