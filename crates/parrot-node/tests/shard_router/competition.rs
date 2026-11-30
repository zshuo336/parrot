// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_remote::sharding::HashRing;
use std::path::PathBuf;
use tokio::{sync::watch, time::Instant};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL with shard fence and credit fixture"]
async fn contenders_consume_one_generation_and_keep_the_winner_until_it_fails() {
    process_contract(Scenario::Competition { seed_owner: true }).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL with shard fence and credit fixture"]
async fn contenders_create_one_owner_for_an_unassigned_key() {
    process_contract(Scenario::Competition { seed_owner: false }).await;
}

pub(super) async fn contender(
    remote: Arc<RemoteActorSystem>,
    path: String,
) -> ActorResult<(u64, i64)> {
    tokio::time::timeout(WAIT, async {
        loop {
            let result =
                postgres::effect(Box::new(remote.remote_ref(&path).unwrap()), 1, "now").await;
            // A direct receiver can reject stale placement before admission.
            // No retry after a possible delivery or a Directory claim response.
            if matches!(&result, Err(e) if e.to_string().contains("stale shard destination")) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            } else {
                return result;
            }
        }
    })
    .await
    .expect("contender never reached its shard receiver")
}

pub(super) async fn exercise(
    remote: &Arc<RemoteActorSystem>,
    authority: &OwnershipClusterClient,
    members: &[NodeAddr],
    peer: &NodeAddr,
    configs: &[PathBuf],
    seed_owner: bool,
) {
    let (_isolated, switch) = watch::channel(true);
    let mut routes = Vec::new();
    for member in members {
        routes.push(partition::relay(member, switch.clone()).await);
    }
    let names: Vec<_> = members.iter().map(|m| m.node_id.clone()).collect();
    let ring = HashRing::new(&names, 256);
    let prefix = if seed_owner { "race" } else { "first" };
    let key = (0..1000)
        .map(|i| format!("{prefix}{i}"))
        .find(|key| ring.node(key) == Some(&names[0]))
        .unwrap();
    let resource = format!("/shards/process/{key}");
    let via = |n: usize| -> BoxedActorRef {
        Box::new(
            remote
                .remote_ref(&format!("parrot://{}{resource}", names[n]))
                .unwrap(),
        )
    };
    let old = if seed_owner {
        let a = process(&configs[0], &routes, peer, true).await;
        remote.connect(&members[0]).await.unwrap();
        let reply = postgres::effect(via(0), 7, "now").await.unwrap();
        assert_eq!(reply.1, 7);
        finish(a, true).await;
        reply
    } else {
        (0, 0)
    };

    let admin = postgres::pool("PARROT_TEST_PG_ADMIN").await;
    let mut barrier = admin.begin().await.unwrap();
    sqlx::query("LOCK TABLE parrot_shard.host_presence IN SHARE MODE")
        .execute(&mut *barrier)
        .await
        .unwrap();
    let b = process(&configs[1], &routes, peer, true).await;
    let c = process(&configs[2], &routes, peer, true).await;
    for member in &members[1..] {
        remote.connect(member).await.unwrap();
    }
    let request = |n: usize| {
        tokio::spawn(contender(
            remote.clone(),
            format!("parrot://{}/_shards/process/{key}", names[n]),
        ))
    };
    let first = request(1);
    let second = request(2);
    // Each process has one background pulse and one before_claim pulse.
    // The latter is reached only after the source generation has been read.
    tokio::time::timeout(WAIT, async {
        loop {
            let waiting: Vec<(String,i64)> = sqlx::query_as(
                "SELECT application_name::text,count(*) FROM pg_stat_activity WHERE usename='shard_host' AND application_name IN ($1,$2) AND query LIKE 'SELECT parrot_shard.heartbeat%' AND cardinality(pg_blocking_pids(pid))>0 GROUP BY application_name ORDER BY application_name"
            ).bind(&names[1]).bind(&names[2]).fetch_all(&admin).await.unwrap();
            if waiting == [(names[1].clone(),2),(names[2].clone(),2)] { break; }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await.expect("both contenders must observe the source before either claim is submitted");
    let held = owner(authority, &resource).await;
    if seed_owner {
        let held = held.unwrap();
        assert_eq!(held.generation, old.0);
        assert_eq!(held.holder.as_ref(), Some(&names[0]));
    } else {
        assert!(held.is_none());
    }
    barrier.commit().await.unwrap();
    let (winner, loser, new, rejection) = match (first.await.unwrap(), second.await.unwrap()) {
        (Ok(reply), Err(e)) => (1, 2, reply, e),
        (Err(e), Ok(reply)) => (2, 1, reply, e),
        outcomes => panic!("expected exactly one accepted business request: {outcomes:?}"),
    };
    assert!(rejection.to_string().contains("shard claim"), "{rejection}");
    assert!(new.0 > old.0);
    assert_eq!(new.1, old.1 + 1);
    assert_eq!(
        owner(authority, &resource).await.unwrap().holder.as_ref(),
        Some(&names[winner])
    );
    for n in [1, 2] {
        let control = remote
            .remote_ref(&format!("parrot://{}/test/control", names[n]))
            .unwrap();
        let count = control
            .send(Box::new(NGet(key.clone())))
            .await
            .unwrap()
            .downcast::<NTotal>()
            .unwrap()
            .0;
        assert_eq!(count, u64::from(n == winner));
    }
    eprintln!("contested source={} winner={} generation={} sum={} loser_activations=0 rejection={rejection}",old.0,names[winner],new.0,new.1);
    let until = Instant::now() + Duration::from_millis(2400);
    while Instant::now() < until {
        let rejected = postgres::effect(via(loser), 10000, "now")
            .await
            .unwrap_err();
        assert!(rejected.to_string().contains("superseded"), "{rejected}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    control(remote, &names[loser], "passivate", &key).await;
    let result = postgres::effect(via(loser), 10000, "now").await;
    assert!(
        result.is_err(),
        "passivated loser reclaimed a healthy winner: {result:?}"
    );
    assert!(result.unwrap_err().to_string().contains("superseded"));
    assert_eq!(
        postgres::effect(via(winner), 2, "now").await.unwrap(),
        (new.0, old.1 + 3)
    );
    let (live, dead) = if winner == 1 { (c, b) } else { (b, c) };
    finish(dead, true).await;
    // Only read requests are retried while the failed winner is being observed.
    let next = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(reply) = via(loser).send(Box::new(NGet(String::new()))).await {
                let value = reply.downcast::<NGot>().unwrap().0.unwrap();
                let (generation, state) = value.split_once(':').unwrap();
                assert!(state.is_empty());
                break generation.parse::<u64>().unwrap();
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("loser did not recover after winner failure");
    assert!(next > new.0);
    assert_eq!(
        owner(authority, &resource).await.unwrap().holder.as_ref(),
        Some(&names[loser])
    );
    assert_eq!(
        postgres::effect(via(loser), 2, "now").await.unwrap(),
        (next, old.1 + 5)
    );
    let balance: i64 =
        sqlx::query_scalar("SELECT balance FROM shard_business.account WHERE resource=$1")
            .bind(&resource)
            .fetch_one(&admin)
            .await
            .unwrap();
    assert_eq!(balance, old.1 + 5);
    eprintln!(
        "competition recovered={} generation={next} balance={balance}",
        names[loser]
    );
    finish(live, false).await;
}
