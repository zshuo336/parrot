// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use std::cell::Cell;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in super::super) enum PauseAt {
    Acquired,
    Dequeued,
    Drained,
}

struct Pause {
    at: PauseAt,
    entered: flume::Sender<ThreadId>,
    gate: Gate,
}

thread_local! {
    static PAUSE: Cell<Option<Pause>> = const { Cell::new(None) };
}

pub(in super::super) fn pause_if_armed(at: PauseAt) {
    PAUSE.with(|slot| {
        if let Some(pause) = slot.take() {
            if pause.at == at {
                pause.entered.send(std::thread::current().id()).unwrap();
                pause.gate.wait();
            } else {
                slot.set(Some(pause));
            }
        }
    });
}

fn pause(
    at: PauseAt,
) -> (
    impl Fn() + Clone + Send,
    flume::Receiver<ThreadId>,
    ReleaseGate,
) {
    let (entered, observed) = flume::bounded(1);
    let gate = Gate::default();
    let release = ReleaseGate(gate.clone());
    let arm = move || {
        PAUSE.set(Some(Pause {
            at,
            entered: entered.clone(),
            gate: gate.clone(),
        }))
    };
    (arm, observed, release)
}

async fn reached(observed: flume::Receiver<ThreadId>) -> ThreadId {
    tokio::time::timeout(Duration::from_secs(2), observed.recv_async())
        .await
        .unwrap()
        .unwrap()
}

async fn verify_delivery(
    mailbox: Arc<MpscMailbox>,
    processor: Arc<Probe>,
    mut replies: Replies,
    next: MigrationOwner,
    retired: ThreadId,
) {
    let first = receive(&mut replies).await;
    let remaining = mailbox.len().await;
    next.shutdown().await;
    let (value, owner) = first.expect("replacement did not deliver the buffered message");
    assert_eq!(value, 71);
    assert_ne!(owner, retired);
    assert_eq!(remaining, 0);
    assert_eq!(processor.initialized.load(Ordering::SeqCst), 1);
    assert_eq!(processor.max_live.load(Ordering::SeqCst), 1);
    assert_eq!(processor.live.load(Ordering::SeqCst), 0);
    assert!(replies.try_recv().is_err());
}

async fn unpolled(next: MigrationOwner, replace_before_join: bool) {
    let (arm, observed, release) = pause(PauseAt::Dequeued);
    let old = ShardedScheduler::start_with_startup(1, 1, arm);
    let (mailbox, processor, replies) = mailbox(false);
    mailbox
        .push(Box::new(71u64), BackpressureStrategy::Block)
        .await
        .unwrap();
    old.schedule_affinity("/handoff", mailbox.clone(), "old")
        .unwrap();
    let retired = reached(observed).await;
    assert_eq!(old.shard_lengths(), vec![0]);
    assert_eq!(processor.batches.load(Ordering::SeqCst), 0);
    old.deschedule("/handoff").unwrap();
    if replace_before_join {
        next.register(mailbox.clone()).unwrap();
    }
    old.request_shutdown();
    drop(release);
    old.shutdown_result().unwrap();
    if !replace_before_join {
        next.register(mailbox.clone()).unwrap();
    }
    verify_delivery(mailbox, processor, replies, next, retired).await;
}

#[tokio::test]
async fn shard_retirement_unpolled_existing_replacement() {
    unpolled(MigrationOwner::shared(), true).await;
}

#[tokio::test]
async fn shard_retirement_unpolled_later_replacement() {
    unpolled(MigrationOwner::shard(), false).await;
}

// A producer has already acquired the old registration's slot. Let it finish
// its send only after the real worker has drained its queue.
async fn late_sender(replace_before_send: bool) {
    let (arm, drained, finish_shutdown) = pause(PauseAt::Drained);
    let old = ShardedScheduler::start_with_startup(1, 1, arm);
    let next = MigrationOwner::shard();
    let (mailbox, processor, replies) = mailbox(false);
    mailbox
        .push(Box::new(71u64), BackpressureStrategy::Block)
        .await
        .unwrap();
    let (arm, acquired, finish_send) = pause(PauseAt::Acquired);
    let sender = {
        let old = old.clone();
        let mailbox = mailbox.clone();
        std::thread::spawn(move || {
            arm();
            old.schedule_affinity("/handoff", mailbox, "old")
        })
    };
    reached(acquired).await;
    old.deschedule("/handoff").unwrap();
    old.request_shutdown();
    let retired = reached(drained).await;
    if replace_before_send {
        next.register(mailbox.clone()).unwrap();
    }
    drop(finish_send);
    sender.join().unwrap().unwrap();
    drop(finish_shutdown);
    old.shutdown_result().unwrap();
    if !replace_before_send {
        next.register(mailbox.clone()).unwrap();
    }
    verify_delivery(mailbox, processor, replies, next, retired).await;
    assert_eq!(old.shard_lengths(), vec![0]);
}

#[tokio::test]
async fn shard_retirement_late_sender_existing_replacement() {
    late_sender(true).await;
}

#[tokio::test]
async fn shard_retirement_late_sender_later_replacement() {
    late_sender(false).await;
}
