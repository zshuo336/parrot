// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use crate::thread::{
    ThreadActorRef, ThreadActorSystem, ThreadActorSystemConfig, config::SchedulingMode,
};
use parrot_api::address::{ActorRef, RetirementStatus};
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

#[tokio::test]
async fn shard_control_close_ends_queued_hook_and_releases_processor() {
    let gate = Gate::default();
    let release = ReleaseGate(gate.clone());
    let scheduler = ShardedScheduler::start_with_startup(1, 1, move || gate.wait());
    let (_, processor, _) = mailbox(false);
    let observer = Arc::downgrade(&processor);
    let (completion, result) = tokio::sync::oneshot::channel();
    scheduler
        .enqueue_stop_hook(
            "one",
            super::super::StopHookRequest {
                path: "/queued".into(),
                trace_context: None,
                processor,
                deadline: tokio::time::Instant::now() + Duration::from_secs(5),
                completion,
                retire_only: false,
            },
        )
        .unwrap();
    scheduler.request_shutdown();
    drop(release);
    scheduler.shutdown_result().unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(1), result)
        .await
        .expect("joined shard retained an accepted stop hook");
    assert!(matches!(outcome, Ok(Err(SystemError::ShuttingDown))));
    assert!(observer.upgrade().is_none());
}

struct StoppingActor {
    hook: flume::Sender<ThreadId>,
    dropped: flume::Sender<ThreadId>,
}
impl Drop for StoppingActor {
    fn drop(&mut self) {
        let _ = self.dropped.send(std::thread::current().id());
    }
}
impl parrot_api::actor::Actor for StoppingActor {
    type Config = parrot_api::actor::EmptyConfig;
    type Context = crate::thread::ThreadContext<Self>;
    fn state(&self) -> parrot_api::actor::ActorState {
        parrot_api::actor::ActorState::Running
    }
    fn receive_message<'a>(
        &'a mut self,
        _: parrot_api::types::BoxedMessage,
        _: &'a mut Self::Context,
    ) -> BoxedFuture<'a, parrot_api::types::ActorResult<parrot_api::types::BoxedMessage>> {
        Box::pin(async { Ok(Box::new(std::thread::current().id()) as _) })
    }
    fn before_stop<'a>(
        &'a mut self,
        _: &'a mut Self::Context,
    ) -> BoxedFuture<'a, parrot_api::types::ActorResult<()>> {
        Box::pin(async move {
            self.hook.send(std::thread::current().id()).unwrap();
            std::future::pending().await
        })
    }
}

struct ActorOnShard {
    system: Arc<ThreadActorSystem>,
    scheduler: Arc<ShardedScheduler>,
    actor: ThreadActorRef<StoppingActor>,
    started: flume::Receiver<ThreadId>,
    drops: flume::Receiver<ThreadId>,
    owner: ThreadId,
}

async fn actor_on_shard() -> ActorOnShard {
    let system = ThreadActorSystem::shared(ThreadActorSystemConfig {
        shared_pool_size: 1,
        shared_burst_workers_max: 0,
        default_scheduling_mode: SchedulingMode::Sharded {
            affinity_key: "one".into(),
        },
        shutdown_timeout: Duration::from_secs(10),
        ..Default::default()
    });
    let scheduler = ShardedScheduler::try_start(1, 32).unwrap();
    *system.scheduler_group().sharded_scheduler.lock().unwrap() = Some(scheduler.clone());
    let (hook, started) = flume::unbounded();
    let (dropped, drops) = flume::unbounded();
    let actor = system
        .spawn_at(
            StoppingActor { hook, dropped },
            "/close-hook",
            None,
            Default::default(),
        )
        .await
        .unwrap();
    let owner = *actor
        .send(Box::new(1u8))
        .await
        .unwrap()
        .downcast::<ThreadId>()
        .unwrap();
    ActorOnShard {
        system,
        scheduler,
        actor,
        started,
        drops,
        owner,
    }
}

#[tokio::test]
async fn shard_control_close_retires_public_actor_after_suspended_hook() {
    let ActorOnShard {
        system,
        scheduler,
        actor,
        started,
        drops,
        owner,
    } = actor_on_shard().await;
    let stop = actor.stop();
    tokio::pin!(stop);
    tokio::select! {
        result = &mut stop => panic!("stop completed before the suspended hook: {result:?}"),
        entered = reached(started) => assert_eq!(entered, owner),
    }
    scheduler
        .shutdown_until(tokio::time::Instant::now() + Duration::from_secs(2))
        .await
        .unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), drops.recv_async())
            .await
            .expect("joined shard abandoned the actor's storage")
            .unwrap(),
        owner
    );
    let result = tokio::time::timeout(Duration::from_secs(2), &mut stop)
        .await
        .unwrap();
    assert!(result.is_err());
    assert!(matches!(
        actor.retirement_status(),
        RetirementStatus::Retired(Err(_))
    ));
    assert_eq!(system.actor_count(), 0);
    assert_eq!(format!("{result:?}"), format!("{:?}", actor.stop().await));
    system.shutdown_internal().await.unwrap();
    assert!(drops.try_recv().is_err());
}

#[tokio::test]
async fn shard_control_close_waits_for_inflight_storage_retirement() {
    let ActorOnShard {
        system,
        scheduler,
        actor,
        drops,
        owner,
        ..
    } = actor_on_shard().await;
    let mailbox = system.get_mailbox("/close-hook").unwrap();
    let processor = mailbox.get_processor().unwrap();
    // Acquiring the actual batch execution lease pins actor storage, even
    // before its first poll. Only dropping it permits the destructor to run.
    let lease = processor.clone().process_batch_erased(mailbox, 1, false);
    let (completion, result) = tokio::sync::oneshot::channel();
    scheduler
        .enqueue_stop_hook_until(
            "one",
            super::super::StopHookRequest {
                path: actor.path(),
                trace_context: None,
                processor: processor.clone(),
                deadline: tokio::time::Instant::now(),
                completion,
                retire_only: true,
            },
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), processor.processing_cancelled())
        .await
        .expect("retirement was never polled on its scheduler");
    let early = scheduler
        .shutdown_until(tokio::time::Instant::now() + Duration::from_millis(50))
        .await;
    drop(lease);
    assert!(
        matches!(early, Err(SystemError::Timeout(_))),
        "shard joined before releasing the execution lease: {early:?}"
    );
    tokio::time::timeout(Duration::from_secs(2), result)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    scheduler
        .shutdown_until(tokio::time::Instant::now() + Duration::from_secs(2))
        .await
        .unwrap();
    assert_eq!(drops.try_recv().unwrap(), owner);
    assert!(drops.try_recv().is_err());
    assert!(actor.stop().await.is_err());
    assert_eq!(system.actor_count(), 0);
    system.shutdown_internal().await.unwrap();
}

#[tokio::test]
async fn managed_shard_close_before_public_stop_retires_idle_actor() {
    let ActorOnShard {
        system,
        scheduler,
        actor,
        drops,
        started,
        owner,
    } = actor_on_shard().await;
    scheduler
        .shutdown_until(tokio::time::Instant::now() + Duration::from_secs(3))
        .await
        .unwrap();
    let result = tokio::time::timeout(Duration::from_secs(2), actor.stop())
        .await
        .expect("public stop cannot retire an actor after shard close");
    assert!(
        result.is_err(),
        "the closed shard did not execute the stop hook"
    );
    assert!(started.try_recv().is_err());
    assert_eq!(drops.try_recv().expect("actor storage was retained"), owner);
    assert!(drops.try_recv().is_err());
    assert!(matches!(
        actor.retirement_status(),
        RetirementStatus::Retired(Err(_))
    ));
    assert_eq!(system.actor_count(), 0);
    assert!(!actor.is_alive().await);
    assert_eq!(format!("{result:?}"), format!("{:?}", actor.stop().await));
    system.shutdown_internal().await.unwrap();
}

#[tokio::test]
async fn managed_shard_close_waits_for_idle_actor_execution_lease() {
    let ActorOnShard {
        system,
        scheduler,
        actor,
        drops,
        owner,
        ..
    } = actor_on_shard().await;
    let mailbox = system.get_mailbox("/close-hook").unwrap();
    let processor = mailbox.get_processor().unwrap();
    let lease = processor.clone().process_batch_erased(mailbox, 1, false);
    let early = scheduler
        .shutdown_until(tokio::time::Instant::now() + Duration::from_millis(50))
        .await;
    let kept = drops.try_recv().is_err() && system.actor_count() == 1;
    drop(lease);
    assert!(
        matches!(early, Err(SystemError::Timeout(_))),
        "managed shard joined before the actor released its execution lease: {early:?}"
    );
    assert!(kept);
    scheduler
        .shutdown_until(tokio::time::Instant::now() + Duration::from_secs(3))
        .await
        .unwrap();
    assert_eq!(drops.try_recv().unwrap(), owner);
    assert!(actor.stop().await.is_err());
    assert!(matches!(
        actor.retirement_status(),
        RetirementStatus::Retired(Err(_))
    ));
    assert_eq!(system.actor_count(), 0);
    assert!(drops.try_recv().is_err());
    system.shutdown_internal().await.unwrap();
}

#[tokio::test]
async fn managed_shard_close_retires_sibling_while_first_lease_is_held() {
    let ActorOnShard {
        system,
        scheduler,
        actor,
        drops,
        owner,
        ..
    } = actor_on_shard().await;
    let (hook, _started) = flume::unbounded();
    let (dropped, sibling_drops) = flume::unbounded();
    let sibling = system
        .spawn_at(
            StoppingActor { hook, dropped },
            "/sibling",
            None,
            Default::default(),
        )
        .await
        .unwrap();
    assert_eq!(
        *sibling
            .send(Box::new(1u8))
            .await
            .unwrap()
            .downcast::<ThreadId>()
            .unwrap(),
        owner
    );
    let mailbox = system.get_mailbox("/close-hook").unwrap();
    let lease = mailbox
        .get_processor()
        .unwrap()
        .process_batch_erased(mailbox, 1, false);

    scheduler.request_shutdown();
    let sibling_thread =
        tokio::time::timeout(Duration::from_secs(2), sibling_drops.recv_async()).await;
    let first_pending =
        drops.try_recv().is_err() && matches!(actor.retirement_status(), RetirementStatus::Pending);
    drop(lease);
    assert_eq!(
        sibling_thread
            .expect("sibling retirement blocked by unrelated lease")
            .unwrap(),
        owner
    );
    assert!(first_pending);
    scheduler
        .shutdown_until(tokio::time::Instant::now() + Duration::from_secs(3))
        .await
        .unwrap();
    assert_eq!(drops.try_recv().unwrap(), owner);
    assert!(drops.try_recv().is_err() && sibling_drops.try_recv().is_err());
    assert!(sibling.stop().await.is_err() && actor.stop().await.is_err());
    assert_eq!(system.actor_count(), 0);
    system.shutdown_internal().await.unwrap();
}

#[tokio::test]
async fn managed_shard_close_joins_stop_reserved_by_last_system_owner() {
    let ActorOnShard {
        system,
        scheduler,
        actor,
        drops,
        owner,
        ..
    } = actor_on_shard().await;
    let mailbox = system.get_mailbox("/close-hook").unwrap();
    let lease = mailbox
        .get_processor()
        .unwrap()
        .process_batch_erased(mailbox, 1, false);
    let last = Arc::downgrade(&system);
    drop(system);
    assert!(last.upgrade().is_none());
    let early = scheduler
        .shutdown_until(tokio::time::Instant::now() + Duration::from_millis(50))
        .await;
    let kept = drops.try_recv().is_err();
    drop(lease);
    assert!(matches!(early, Err(SystemError::Timeout(_))), "{early:?}");
    assert!(kept);
    scheduler
        .shutdown_until(tokio::time::Instant::now() + Duration::from_secs(3))
        .await
        .unwrap();
    assert_eq!(drops.try_recv().unwrap(), owner);
    assert!(drops.try_recv().is_err());
    assert!(matches!(
        actor.retirement_status(),
        RetirementStatus::Retired(_)
    ));
}

#[path = "sharded_typed_shutdown_contracts.rs"]
mod typed;
