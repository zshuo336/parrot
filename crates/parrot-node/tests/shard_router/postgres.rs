// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use sqlx::PgPool;

struct Hold {
    entered: Notify,
    go: Semaphore,
}
impl Hold {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            entered: Notify::new(),
            go: Semaphore::new(0),
        })
    }
    async fn wait(&self) {
        self.entered.notify_one();
        self.go.acquire().await.unwrap().forget();
    }
}
struct Credit {
    amount: i64,
    before: Option<Arc<Hold>>,
    after: Option<Arc<Hold>>,
}
struct Account {
    pool: PgPool,
    entity: ShardEntity,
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
            let credit = msg.downcast::<Credit>().unwrap();
            let mut tx = self.pool.begin().await.unwrap();
            if let Some(gate) = &credit.before {
                gate.wait().await;
            }
            let result: Result<i64, _> =
                sqlx::query_scalar("SELECT shard_business.credit($1,$2,$3::text::uuid,$4)")
                    .bind("fence-test")
                    .bind(&self.entity.resource)
                    .bind(self.entity.postgres_effect_ticket().unwrap().to_string())
                    .bind(credit.amount)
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
            if let Some(gate) = &credit.after {
                gate.wait().await;
            }
            tx.commit().await.unwrap();
            Ok(Box::new((self.entity.generation, balance)) as BoxedMessage)
        })
    }
}

async fn effect(
    actor: BoxedActorRef,
    amount: i64,
    before: Option<Arc<Hold>>,
    after: Option<Arc<Hold>>,
) -> ActorResult<(u64, i64)> {
    Ok(*actor
        .send_with_timeout(
            Box::new(Credit {
                amount,
                before,
                after,
            }),
            Some(WAIT),
        )
        .await?
        .downcast()
        .unwrap())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires an isolated PostgreSQL database with the shard fence and credit fixture installed"]
async fn receiver_orders_inflight_effects_and_rejects_a_surviving_actor_after_takeover() {
    let admin = PgPool::connect(&std::env::var("PARROT_TEST_PG_ADMIN").unwrap())
        .await
        .unwrap();
    let host = PgPool::connect(&std::env::var("PARROT_TEST_PG_HOST").unwrap())
        .await
        .unwrap();
    let business = PgPool::connect(&std::env::var("PARROT_TEST_PG_BUSINESS").unwrap())
        .await
        .unwrap();
    let no_direct_write = sqlx::query("UPDATE shard_business.account SET balance=0")
        .execute(&business)
        .await
        .unwrap_err();
    assert_eq!(
        no_direct_write
            .as_database_error()
            .unwrap()
            .code()
            .as_deref(),
        Some("42501")
    );
    let no_grant = sqlx::query("SELECT parrot_shard.install('x','y',1,'a',gen_random_uuid())")
        .execute(&business)
        .await
        .unwrap_err();
    assert_eq!(
        no_grant.as_database_error().unwrap().code().as_deref(),
        Some("42501")
    );

    let data = tempfile::tempdir().unwrap();
    let mut directory = NetworkDirectory::start_with_timing(
        data.path(),
        "fence-test",
        RemoteConfig::mem("fence-dir"),
        vec![],
        Arc::new(Empty),
        DirectoryTiming {
            election_ms: 100,
            heartbeat_ms: 20,
            rpc_timeout_ms: 500,
        },
    )
    .await
    .unwrap();
    tokio::time::timeout(WAIT, async {
        while directory.handle().observation().role != Role::Leader {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let mut nodes = Vec::new();
    let mut routers = Vec::new();
    for name in ["effect-a", "effect-b"] {
        let settings = NodeSettings::from_environment(|key| match key {
            "PARROT_NODE_ID" => Some(name.into()),
            "PARROT_SCHEME" => Some("mem".into()),
            "PARROT_ACTORS" => Some("".into()),
            _ => None,
        })
        .unwrap();
        let node = RunningNode::start(&settings).await.unwrap();
        let config = ShardConfig::new(
            "accounts",
            vec![NodeAddr::mem("effect-a")],
            "fence-test",
            vec![NodeAddr::mem("fence-dir")],
        );
        let pool = business.clone();
        let router = node
            .install_postgres_shards(
                config,
                host.clone(),
                Arc::new(move |entity| {
                    Ok(Box::new(Account {
                        pool: pool.clone(),
                        entity,
                    }))
                }),
            )
            .await
            .unwrap();
        nodes.push(node);
        routers.push(router);
    }
    let authority = OwnershipClusterClient::new(
        nodes[0].remote.clone(),
        "fence-test",
        vec![NodeAddr::mem("fence-dir")],
    )
    .unwrap();
    let before = Hold::new();
    let after = Hold::new();
    let first = |key: &'static str| reference(&nodes[0], &routers[0], key);
    let old_late = effect(first("late").await, 10, None, None).await.unwrap();
    let old_locked = effect(first("locked").await, 20, None, None).await.unwrap();
    let delayed = tokio::spawn(effect(
        first("late").await,
        1000,
        Some(before.clone()),
        None,
    ));
    let locked = tokio::spawn(effect(first("locked").await, 5, None, Some(after.clone())));
    tokio::time::timeout(WAIT, async {
        tokio::join!(before.entered.notified(), after.entered.notified());
    })
    .await
    .unwrap();
    routers[1]
        .update_members(vec![NodeAddr::mem("effect-b")])
        .await
        .unwrap();
    let next = |key: &'static str| reference(&nodes[1], &routers[1], key);
    let new_late = effect(next("late").await, 2, None, None).await.unwrap();
    assert!(new_late.0 > old_late.0);
    assert_eq!(new_late.1, 12);
    before.go.add_permits(1);
    assert!(delayed
        .await
        .unwrap()
        .unwrap_err()
        .to_string()
        .contains("SQLSTATE 55000"));
    let replacement = tokio::spawn(effect(next("locked").await, 3, None, None));
    tokio::time::timeout(WAIT,async {
        loop {
            let waiting: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE usename='shard_host' AND cardinality(pg_blocking_pids(pid)) > 0)").fetch_one(&admin).await.unwrap();
            if waiting { break; }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await.expect("new generation must wait for the old admitted business transaction");
    assert_eq!(
        owner(&authority, "/shards/accounts/locked")
            .await
            .unwrap()
            .holder
            .as_deref(),
        Some("effect-b")
    );
    assert!(!replacement.is_finished());
    after.go.add_permits(1);
    assert_eq!(locked.await.unwrap().unwrap(), (old_locked.0, 25));
    let new_locked = replacement.await.unwrap().unwrap();
    assert!(new_locked.0 > old_locked.0);
    assert_eq!(new_locked.1, 28);
    assert!(effect(first("late").await, 10000, None, None)
        .await
        .unwrap_err()
        .to_string()
        .contains("superseded"));
    nodes[0].shutdown().await.unwrap();
    assert_eq!(
        effect(next("late").await, 1, None, None).await.unwrap(),
        (new_late.0, 13)
    );
    nodes[1].shutdown().await.unwrap();
    let active: i64 =
        sqlx::query_scalar("SELECT count(*) FROM parrot_shard.authority WHERE ticket IS NOT NULL")
            .fetch_one(&admin)
            .await
            .unwrap();
    assert_eq!(active, 0);
    directory.close().await.unwrap();
    eprintln!("live hosts=2 old_delayed=55000 serialized_balance=28 surviving_balance=13 active_after_shutdown={active}");
}
