// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use sqlx::PgPool;

pub(super) async fn pool(key: &str) -> PgPool {
    PgPool::connect(&std::env::var(key).unwrap()).await.unwrap()
}
pub(super) async fn install(
    node: &RunningNode,
    config: ShardConfig,
    events: Arc<Events>,
) -> ShardRouter {
    let options = std::env::var("PARROT_TEST_PG_HOST")
        .unwrap()
        .parse::<sqlx::postgres::PgConnectOptions>()
        .unwrap();
    let host = PgPool::connect_with(options.application_name(&node.remote.config.node_id))
        .await
        .unwrap();
    let business = pool("PARROT_TEST_PG_BUSINESS").await;
    let factory: ShardFactory = Arc::new(move |entity| {
        events
            .created
            .lock()
            .unwrap()
            .push((entity.key.clone(), entity.generation, None));
        Ok(Box::new(Account {
            pool: business.clone(),
            events: events.clone(),
            entity,
        }))
    });
    if std::env::var_os("SHARD_TEST_SWIM_SEED").is_some() {
        node.install_postgres_shards_with_membership(
            config,
            host,
            factory,
            parrot_node::sharding::ShardMembership::Swim,
        )
        .await
        .unwrap()
    } else {
        node.install_postgres_shards(config, host, factory)
            .await
            .unwrap()
    }
}
struct Account {
    pool: PgPool,
    events: Arc<Events>,
    entity: ShardEntity,
}
impl Drop for Account {
    fn drop(&mut self) {
        self.events.dropped.fetch_add(1, Ordering::SeqCst);
    }
}
pub(super) async fn gate(tx: &mut sqlx::PgTransaction<'_>, phase: &str, key: i64) {
    sqlx::query("SELECT set_config('application_name',$1,true)")
        .bind(phase)
        .execute(&mut **tx)
        .await
        .unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(key)
        .execute(&mut **tx)
        .await
        .unwrap();
}
impl Actor for Account {
    type Config = Box<dyn Any + Send>;
    type Context = dyn ActorContext;
    fn state(&self) -> ActorState {
        ActorState::Running
    }
    fn receive_message<'a>(
        &'a mut self,
        msg: BoxedMessage,
        _: &'a mut Self::Context,
    ) -> BoxedFuture<'a, ActorResult<BoxedMessage>> {
        Box::pin(async move {
            if msg.is::<NGet>() {
                let state = self
                    .entity
                    .value
                    .as_ref()
                    .map(|v| v.value.as_ref())
                    .unwrap_or_default();
                return Ok(Box::new(NGot(Some(format!(
                    "{}:{}",
                    self.entity.generation,
                    std::str::from_utf8(state).unwrap()
                )))) as BoxedMessage);
            }
            let NPut(phase, amount) = *msg.downcast::<NPut>().unwrap();
            if phase == "save" {
                let status = self
                    .entity
                    .write_value("before-crash", None, amount.into_bytes(), WAIT)
                    .await?;
                assert!(matches!(
                    status,
                    OwnershipStatus::Applied {
                        outcome: OwnershipOutcome::ValueChanged { .. },
                        ..
                    }
                ));
                return Ok(Box::new(NGot(Some("saved".into()))) as BoxedMessage);
            }
            let mut tx = self.pool.begin().await.unwrap();
            if phase == "before" {
                gate(&mut tx, "shard-before", 41).await;
            }
            let result: Result<i64, _> =
                sqlx::query_scalar("SELECT shard_business.credit($1,$2,$3::text::uuid,$4)")
                    .bind("router-process")
                    .bind(&self.entity.resource)
                    .bind(self.entity.postgres_effect_ticket().unwrap().to_string())
                    .bind(amount.parse::<i64>().unwrap())
                    .fetch_one(&mut *tx)
                    .await;
            let balance = result.map_err(|e| {
                ActorError::MessageHandlingError(format!(
                    "effect SQLSTATE {}",
                    e.as_database_error()
                        .and_then(|db| db.code())
                        .as_deref()
                        .unwrap_or("unknown")
                ))
            })?;
            if phase == "after" {
                gate(&mut tx, "shard-after", 42).await;
            }
            tx.commit().await.unwrap();
            Ok(
                Box::new(NGot(Some(format!("{}:{balance}", self.entity.generation))))
                    as BoxedMessage,
            )
        })
    }
}
pub(super) async fn effect(
    actor: BoxedActorRef,
    amount: i64,
    phase: &'static str,
) -> ActorResult<(u64, i64)> {
    let reply = actor
        .send_with_timeout(Box::new(NPut(phase.into(), amount.to_string())), Some(WAIT))
        .await?
        .downcast::<NGot>()
        .unwrap();
    let (epoch, balance) = reply.0.as_ref().unwrap().split_once(':').unwrap();
    Ok((epoch.parse().unwrap(), balance.parse().unwrap()))
}
pub(super) async fn blocked(admin: &PgPool, role: &str, app: Option<&str>) {
    tokio::time::timeout(WAIT,async {
        loop {
            let waiting:bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE usename=$1 AND ($2::text IS NULL OR application_name=$2) AND cardinality(pg_blocking_pids(pid)) > 0)")
                .bind(role).bind(app).fetch_one(admin).await.unwrap();
            if waiting { break; }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await.unwrap_or_else(|_| panic!("expected a blocked database transaction for {role} {app:?}"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires an isolated PostgreSQL database with shard fence and credit fixture"]
async fn receiver_orders_inflight_effects_and_rejects_a_surviving_actor_after_takeover() {
    process_contract(Scenario::FenceOrder).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires an isolated PostgreSQL database with shard fence and credit fixture"]
async fn normal_route_recovers_state_on_owner_loss_and_rejoin() {
    process_contract(Scenario::CrashRejoin).await;
}

pub(super) async fn restored(
    actor: &dyn ActorRef,
    previous: u64,
    deadline: tokio::time::Instant,
) -> u64 {
    tokio::time::timeout_at(deadline, async {
        loop {
            if let Ok(reply) = actor.send(Box::new(NGet(String::new()))).await {
                let value = reply.downcast::<NGot>().unwrap().0.unwrap();
                let (epoch, state) = value.split_once(':').unwrap();
                let epoch: u64 = epoch.parse().unwrap();
                if epoch > previous {
                    assert_eq!(state, "saved-before-crash");
                    return epoch;
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("normal shard route did not restore state within deadline")
}

pub(super) async fn crash_rejoin(
    remote: &Arc<RemoteActorSystem>,
    authority: &OwnershipClusterClient,
    members: &[NodeAddr],
    peer: &NodeAddr,
    first_config: &std::path::Path,
    a: Process,
) {
    use parrot_remote::sharding::HashRing;
    let names: Vec<_> = members.iter().map(|m| m.node_id.clone()).collect();
    let full = HashRing::new(&names, 256);
    let survivors = HashRing::new(&names[1..], 256);
    let key = (0..1000)
        .map(|i| format!("crash{i}"))
        .find(|k| full.node(k) == Some(&names[0]) && survivors.node(k) == Some(&names[1]))
        .unwrap();
    let resource = format!("/shards/process/{key}");
    // The same client reference enters through C before failure, after loss of
    // A, and after A returns. C must forward to the real holder in all phases.
    let via_c = || -> BoxedActorRef {
        Box::new(
            remote
                .remote_ref(&format!("parrot://{}{resource}", names[2]))
                .unwrap(),
        )
    };
    let old = effect(via_c(), 7, "now").await.unwrap();
    assert_eq!(old.1, 7);
    assert_eq!(
        owner(authority, &resource).await.unwrap().holder,
        Some(names[0].clone())
    );
    let actor = via_c();
    assert_eq!(
        actor
            .send(Box::new(NPut("save".into(), "saved-before-crash".into())))
            .await
            .unwrap()
            .downcast::<NGot>()
            .unwrap()
            .0
            .as_deref(),
        Some("saved")
    );
    let start = tokio::time::Instant::now();
    finish(a, true).await;
    let epoch = restored(actor.as_ref(), old.0, start + Duration::from_secs(5)).await;
    let recovery = start.elapsed();
    assert_eq!(
        owner(authority, &resource).await.unwrap().holder,
        Some(names[1].clone())
    );
    assert_eq!(effect(via_c(), 3, "now").await.unwrap(), (epoch, 10));
    let restarted = process(first_config, members, peer, true).await;
    let back = restored(actor.as_ref(), epoch, tokio::time::Instant::now() + WAIT).await;
    assert_eq!(
        owner(authority, &resource).await.unwrap().holder,
        Some(names[0].clone())
    );
    assert_eq!(effect(via_c(), 2, "now").await.unwrap(), (back, 12));
    eprintln!("automatic crash_recovery_ms={} generations={},{},{} balance=12 route=C hosts=A,B,A state=saved-before-crash", recovery.as_millis(), old.0, epoch, back);
    finish(restarted, false).await;
}

pub(super) async fn exercise(
    remote: &Arc<RemoteActorSystem>,
    authority: &OwnershipClusterClient,
    names: &[&str; 4],
    a: Process,
    b: Process,
) {
    let admin = pool("PARROT_TEST_PG_ADMIN").await;
    let business = pool("PARROT_TEST_PG_BUSINESS").await;
    for stmt in [
        "UPDATE shard_business.account SET balance=0",
        "SELECT parrot_shard.install('x','y',1,'a',gen_random_uuid())",
        "SELECT parrot_shard.heartbeat('router-process','process','router-b.test')",
    ] {
        let err = sqlx::query(stmt).execute(&business).await.unwrap_err();
        assert_eq!(
            err.as_database_error().unwrap().code().as_deref(),
            Some("42501")
        );
    }
    control(remote, names[0], "members", names[0]).await;
    control(remote, names[1], "members", names[0]).await;
    let actor = |node: usize, key: &str| -> BoxedActorRef {
        Box::new(
            remote
                .remote_ref(&format!("parrot://{}/shards/process/{key}", names[node]))
                .unwrap(),
        )
    };
    let old_late = effect(actor(0, "late"), 10, "now").await.unwrap();
    let old_locked = effect(actor(0, "locked"), 20, "now").await.unwrap();
    let mut before = admin.begin().await.unwrap();
    let mut after = admin.begin().await.unwrap();
    gate(&mut before, "coordinator", 41).await;
    gate(&mut after, "coordinator", 42).await;
    let delayed = tokio::spawn(effect(actor(0, "late"), 1000, "before"));
    let locked = tokio::spawn(effect(actor(0, "locked"), 5, "after"));
    blocked(&admin, "shard_business_user", Some("shard-before")).await;
    blocked(&admin, "shard_business_user", Some("shard-after")).await;
    control(remote, names[1], "members", names[1]).await;
    let new_late = effect(actor(1, "late"), 2, "now").await.unwrap();
    assert!(new_late.0 > old_late.0);
    assert_eq!(new_late.1, 12);
    before.commit().await.unwrap();
    assert!(delayed
        .await
        .unwrap()
        .unwrap_err()
        .to_string()
        .contains("SQLSTATE 55000"));
    let replacement = tokio::spawn(effect(actor(1, "locked"), 3, "now"));
    blocked(&admin, "shard_host", None).await;
    assert_eq!(
        owner(authority, "/shards/process/locked")
            .await
            .unwrap()
            .holder
            .as_deref(),
        Some(names[1])
    );
    assert!(!replacement.is_finished());
    after.commit().await.unwrap();
    assert_eq!(locked.await.unwrap().unwrap(), (old_locked.0, 25));
    let new_locked = replacement.await.unwrap().unwrap();
    assert!(new_locked.0 > old_locked.0);
    assert_eq!(new_locked.1, 28);
    assert!(effect(actor(0, "late"), 10000, "now")
        .await
        .unwrap_err()
        .to_string()
        .contains("superseded"));
    finish(a, false).await;
    assert_eq!(
        effect(actor(1, "late"), 1, "now").await.unwrap(),
        (new_late.0, 13)
    );
    finish(b, false).await;
    let active: i64 =
        sqlx::query_scalar("SELECT count(*) FROM parrot_shard.authority WHERE ticket IS NOT NULL")
            .fetch_one(&admin)
            .await
            .unwrap();
    assert_eq!(active, 0);
    eprintln!("live host processes=2 old_delayed=55000 serialized_balance=28 surviving_balance=13 active_after_shutdown={active}");
}
