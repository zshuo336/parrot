// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_api::{
    Message,
    typed::{ParrotMsgVariant, ParrotTypedDispatch},
    types::ActorResult,
};

type Event = (&'static str, ThreadId);
struct Mark(&'static str, flume::Sender<Event>);
impl Drop for Mark {
    fn drop(&mut self) {
        let _ = self.1.send((self.0, std::thread::current().id()));
    }
}
struct MessageProbe(Mark);
impl Message for MessageProbe {
    type Result = ();
}
struct StaticProbe(Mark);
impl ParrotTypedDispatch for StaticProbe {
    type Msg = MessageProbe;
    type Reply = ();
    fn init(&mut self) -> BoxedFuture<'_, ActorResult<()>> {
        self.0
            .1
            .send(("init", std::thread::current().id()))
            .unwrap();
        Box::pin(async { Ok(()) })
    }
    fn dispatch(&mut self, msg: MessageProbe) -> BoxedFuture<'_, ActorResult<()>> {
        self.0
            .1
            .send(("dispatch", std::thread::current().id()))
            .unwrap();
        Box::pin(async move {
            let _held = msg.0;
            std::future::pending().await
        })
    }
    fn before_stop(&mut self) -> BoxedFuture<'_, ActorResult<()>> {
        self.0
            .1
            .send(("stop", std::thread::current().id()))
            .unwrap();
        Box::pin(async { Ok(()) })
    }
}
impl ParrotMsgVariant<StaticProbe> for MessageProbe {
    fn inject(msg: Self) -> Self {
        msg
    }
    fn extract(_: ()) -> ActorResult<()> {
        Ok(())
    }
}
fn native(scheduler: Arc<ShardedScheduler>) -> Arc<ThreadActorSystem> {
    let system = ThreadActorSystem::shared(ThreadActorSystemConfig {
        default_scheduling_mode: SchedulingMode::Sharded {
            affinity_key: "typed-close".into(),
        },
        shared_pool_size: 1,
        shared_burst_workers_max: 0,
        shutdown_timeout: Duration::from_secs(5),
        ..Default::default()
    });
    *system.scheduler_group().sharded_scheduler.lock().unwrap() = Some(scheduler);
    system
}

async fn unpolled(factory: bool) {
    let (arm, dequeued, resume) = pause(PauseAt::Dequeued);
    let scheduler = ShardedScheduler::start_with_startup(1, 1, arm);
    let system = native(scheduler.clone());
    let (tx, events) = flume::unbounded();
    let actor = if factory {
        let capture = Mark("factory dropped", tx.clone());
        system
            .spawn_typed_factory::<_, MessageProbe, _>(
                move || {
                    capture
                        .1
                        .send(("constructed", std::thread::current().id()))
                        .unwrap();
                    StaticProbe(Mark("actor dropped", capture.1.clone()))
                },
                "/static-close",
            )
            .await
            .unwrap()
    } else {
        system
            .spawn_typed::<_, MessageProbe>(
                StaticProbe(Mark("actor dropped", tx.clone())),
                "/static-close",
            )
            .await
            .unwrap()
    };
    let owner = reached(dequeued).await;
    actor
        .tell(MessageProbe(Mark("queued message dropped", tx)))
        .await
        .unwrap();
    scheduler.request_shutdown();
    drop(resume);
    scheduler
        .shutdown_until(tokio::time::Instant::now() + Duration::from_secs(3))
        .await
        .unwrap();
    assert_eq!(
        system.actor_count(),
        0,
        "joined shard retained the unpolled static registration"
    );
    assert!(matches!(
        actor.retirement_status(),
        RetirementStatus::Retired(Ok(()))
    ));
    assert!(!actor.is_alive());
    actor.stop().await.unwrap();
    let got: Vec<_> = events.try_iter().collect();
    assert!(got.contains(&("queued message dropped", owner)), "{got:?}");
    if factory {
        assert!(
            got.iter().any(|(label, _)| *label == "factory dropped"),
            "{got:?}"
        );
    } else {
        assert!(got.contains(&("actor dropped", owner)), "{got:?}");
    }
    assert_eq!(
        got.len(),
        2,
        "unpolled work executed user code or was disposed twice: {got:?}"
    );
    system.shutdown_internal().await.unwrap();
}
#[tokio::test]
async fn typed_shard_close_unpolled_instance() {
    unpolled(false).await;
}
#[tokio::test]
async fn typed_shard_close_unpolled_factory() {
    unpolled(true).await;
}

#[tokio::test]
async fn typed_shard_close_suspended_handler_finishes_its_lifecycle() {
    let scheduler = ShardedScheduler::try_start(1, 1).unwrap();
    let system = native(scheduler.clone());
    let (tx, events) = flume::unbounded();
    let actor = system
        .spawn_typed::<_, MessageProbe>(
            StaticProbe(Mark("actor dropped", tx.clone())),
            "/static-active",
        )
        .await
        .unwrap();
    actor
        .tell(MessageProbe(Mark("active message dropped", tx.clone())))
        .await
        .unwrap();
    let (init, owner) = tokio::time::timeout(Duration::from_secs(2), events.recv_async())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(init, "init");
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), events.recv_async())
            .await
            .unwrap()
            .unwrap(),
        ("dispatch", owner)
    );
    actor
        .tell(MessageProbe(Mark("queued message dropped", tx)))
        .await
        .unwrap();
    scheduler
        .shutdown_until(tokio::time::Instant::now() + Duration::from_secs(3))
        .await
        .unwrap();
    let got: Vec<_> = events.try_iter().collect();
    assert!(
        got.contains(&("stop", owner)),
        "owner discarded the suspended lifecycle: {got:?}"
    );
    assert_eq!(
        got,
        [
            ("active message dropped", owner),
            ("stop", owner),
            ("queued message dropped", owner),
            ("actor dropped", owner)
        ]
    );
    assert_eq!(system.actor_count(), 0);
    assert!(matches!(
        actor.retirement_status(),
        RetirementStatus::Retired(Ok(()))
    ));
    actor.stop().await.unwrap();
    system.shutdown_internal().await.unwrap();
}
