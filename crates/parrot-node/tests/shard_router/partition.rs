// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_remote::sharding::HashRing;
use std::path::PathBuf;
use tokio::{
    net::{TcpListener, TcpStream},
    sync::watch,
    task::JoinSet,
    time::Instant,
};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL with shard fence and credit fixture"]
async fn split_and_heal_with_the_old_actor_still_running() {
    process_contract(Scenario::Partition).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL with shard fence and credit fixture"]
async fn recover_after_partition_successor_dies_before_release() {
    process_contract(Scenario::SuccessorLoss).await;
}

// Each relay forwards encrypted bytes to exactly one fixture listener. Changing
// the switch closes existing streams and gates new connections on both sides.
pub(super) async fn relay(member: &NodeAddr, mut split: watch::Receiver<bool>) -> NodeAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let route = NodeAddr::tcp(&member.node_id, listener.local_addr().unwrap());
    let endpoint = member.addr;
    tokio::spawn(async move {
        let mut streams = JoinSet::new();
        loop {
            tokio::select! {
                biased;
                changed = split.changed() => {
                    if changed.is_err() { break; }
                    streams.shutdown().await;
                }
                Some(result) = streams.join_next() => { result.unwrap(); }
                accepted = listener.accept() => {
                    let (mut downstream, _) = accepted.unwrap();
                    if *split.borrow() { continue; }
                    streams.spawn(async move {
                        if let Ok(mut upstream) = TcpStream::connect(endpoint).await {
                            let _ = tokio::io::copy_bidirectional(&mut downstream, &mut upstream).await;
                        }
                    });
                }
            }
        }
    });
    route
}

pub(super) async fn exercise(
    remote: &Arc<RemoteActorSystem>,
    authority: &OwnershipClusterClient,
    members: &[NodeAddr],
    peer: &NodeAddr,
    configs: &[PathBuf],
    kill_successor: bool,
) {
    let (split, switch) = watch::channel(false);
    let mut side_a = members.to_vec();
    let mut side_bc = members.to_vec();
    side_bc[0] = relay(&members[0], switch.clone()).await;
    for member in &mut side_a[1..] {
        *member = relay(member, switch.clone()).await;
    }
    let a = process(&configs[0], &side_a, peer, true).await;
    let b = process(&configs[1], &side_bc, peer, true).await;
    let c = process(&configs[2], &side_bc, peer, true).await;
    for member in members {
        remote.connect(member).await.unwrap();
    }
    let names: Vec<_> = members.iter().map(|m| m.node_id.clone()).collect();
    let full = HashRing::new(&names, 256);
    let bc = HashRing::new(&names[1..], 256);
    let prefix = if kill_successor { "cascade" } else { "split" };
    let key = (0..1000)
        .map(|i| format!("{prefix}{i}"))
        .find(|k| full.node(k) == Some(&names[0]) && bc.node(k) == Some(&names[1]))
        .unwrap();
    let resource = format!("/shards/process/{key}");
    let via = |n: usize| -> BoxedActorRef {
        Box::new(
            remote
                .remote_ref(&format!("parrot://{}{resource}", names[n]))
                .unwrap(),
        )
    };
    let admin = postgres::pool("PARROT_TEST_PG_ADMIN").await;
    let old = postgres::effect(via(2), 7, "now").await.unwrap();
    assert_eq!(old.1, 7);
    assert_eq!(
        via(2)
            .send(Box::new(NPut("save".into(), "saved-before-crash".into())))
            .await
            .unwrap()
            .downcast::<NGot>()
            .unwrap()
            .0
            .as_deref(),
        Some("saved")
    );
    let mut lock = admin.begin().await.unwrap();
    postgres::gate(&mut lock, "split-controller", 41).await;
    let delayed = tokio::spawn(postgres::effect(via(0), 1000, "before"));
    postgres::blocked(&admin, "shard_business_user", Some("shard-before")).await;
    split.send(true).unwrap();
    eprintln!(
        "partition isolated A from B,C with old generation {}",
        old.0
    );
    let started = Instant::now();
    let second = postgres::restored(via(2).as_ref(), old.0, started + WAIT).await;
    assert_eq!(
        owner(authority, &resource).await.unwrap().holder.as_ref(),
        Some(&names[1])
    );
    assert_eq!(
        postgres::effect(via(2), 3, "now").await.unwrap(),
        (second, 10)
    );
    lock.commit().await.unwrap();
    assert!(delayed
        .await
        .unwrap()
        .unwrap_err()
        .to_string()
        .contains("SQLSTATE 55000"));
    for _ in 0..3 {
        assert!(postgres::effect(via(0), 10000, "now")
            .await
            .unwrap_err()
            .to_string()
            .contains("superseded"));
    }
    if kill_successor {
        let pulse = || {
            sqlx::query_scalar::<_, String>(
                "SELECT parrot_shard.host_pulse('router-process','process',$1)::text",
            )
            .bind(&names[1])
            .fetch_one(&admin)
        };
        let before = pulse().await.unwrap();
        let until = Instant::now() + Duration::from_millis(2600);
        while Instant::now() < until {
            assert!(postgres::effect(via(0), 10000, "now")
                .await
                .unwrap_err()
                .to_string()
                .contains("superseded"));
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(
            owner(authority, &resource).await.unwrap().generation,
            second
        );
        assert_ne!(
            pulse().await.unwrap(),
            before,
            "isolated successor stopped publishing heartbeats"
        );
    }
    let split_ms = started.elapsed().as_millis();
    let stats = remote
        .remote_ref(&format!("parrot://{}/test/control", names[0]))
        .unwrap();
    assert_eq!(
        generation(&stats).await,
        1,
        "superseded actor was not retired"
    );
    eprintln!(
        "partition B serving generation {second}, delayed transaction rejected, healing links"
    );
    let start_heal = Instant::now();
    let b = if kill_successor {
        finish(b, true).await;
        let held = owner(authority, &resource).await.unwrap();
        assert_eq!(held.holder.as_ref(), Some(&names[1]));
        assert_eq!(held.generation, second);
        eprintln!("successor killed with committed generation {second} still held");
        None
    } else {
        Some(b)
    };
    split.send(false).unwrap();
    let deadline = if kill_successor {
        Duration::from_secs(5)
    } else {
        WAIT
    };
    let back = postgres::restored(via(2).as_ref(), second, start_heal + deadline).await;
    assert_eq!(
        owner(authority, &resource).await.unwrap().holder.as_ref(),
        Some(&names[0])
    );
    assert_eq!(
        postgres::effect(via(2), 2, "now").await.unwrap(),
        (back, 12)
    );
    eprintln!("partition split_ms={split_ms} heal_ms={} generations={},{second},{back} stale_tx=55000 refused=3 balance=12", start_heal.elapsed().as_millis(), old.0);
    finish(a, false).await;
    if let Some(b) = b {
        finish(b, false).await;
    }
    finish(c, false).await;
}
