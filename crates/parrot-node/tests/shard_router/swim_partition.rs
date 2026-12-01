// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_remote::sharding::HashRing;
use std::path::{Path, PathBuf};
use tokio::{sync::watch, time::Instant};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL with shard fence and credit fixture"]
async fn reported_death_moves_a_shard_and_fences_the_living_holder() {
    process_contract(Scenario::SwimPartition).await;
}

async fn reported(control: &dyn ActorRef, id: &str, expected: &str, after: u64) -> u64 {
    tokio::time::timeout(Duration::from_secs(16), async {
        loop {
            let reply = control
                .send(Box::new(NGet(format!("swim/{id}"))))
                .await
                .unwrap();
            if let Some(value) = reply.downcast::<NGot>().unwrap().0 {
                let (status, generation) = value.split_once(':').unwrap();
                let incarnation = generation.parse().unwrap();
                if status == expected && incarnation >= after {
                    return incarnation;
                }
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("missing SWIM {expected} for {id} at incarnation >= {after}"))
}

pub(super) async fn exercise(
    root: &Path,
    remote: &Arc<RemoteActorSystem>,
    authority: &OwnershipClusterClient,
    members: &[NodeAddr],
    directory: &NodeAddr,
    configs: &[PathBuf],
) {
    let (split, switch) = watch::channel(false);
    let isolated_directory = network_partition::relay(directory, switch.clone()).await;
    let eligible = &members[..2];
    let mut bc_routes = eligible.to_vec();
    bc_routes[0] = network_partition::relay(&members[0], switch.clone()).await;
    let mut a_routes = eligible.to_vec();
    a_routes[1] = network_partition::relay(&members[1], switch).await;
    let a = worker(
        &configs[0],
        &a_routes,
        std::slice::from_ref(&isolated_directory),
        true,
        Some(&isolated_directory),
    )
    .await;
    let b = worker(
        &configs[1],
        &bc_routes,
        std::slice::from_ref(directory),
        true,
        Some(directory),
    )
    .await;
    let c = worker(
        &configs[2],
        &bc_routes,
        std::slice::from_ref(directory),
        true,
        Some(directory),
    )
    .await;
    // The old holder stays connected only to its own business client during
    // the partition. Neither client can carry gossip between the two sides.
    let witness_id = "router-witness.test";
    let witness = RemoteActorSystem::new(
        RemoteConfig::tcp(witness_id, None).with_mtls(tls(root, witness_id), []),
        Arc::new(Empty),
    )
    .unwrap();
    witness.start().await.unwrap();
    witness.connect(&members[0]).await.unwrap();
    remote.connect(&members[2]).await.unwrap();
    let [a_id, b_id, c_id] = [
        &members[0].node_id,
        &members[1].node_id,
        &members[2].node_id,
    ];
    let control = remote
        .remote_ref(&format!("parrot://{c_id}/test/control"))
        .unwrap();
    let first = reported(&control, a_id, "Alive", 1).await;
    for id in [b_id, c_id, &directory.node_id] {
        reported(&control, id, "Alive", 1).await;
    }
    let allowed = HashRing::new(&[a_id.clone(), b_id.clone()], 256);
    let with_ingress = HashRing::new(&[a_id.clone(), b_id.clone(), c_id.clone()], 256);
    let run = uuid::Uuid::new_v4();
    let key = (0..10000)
        .map(|i| format!("swim-{run}-{i}"))
        .find(|k| allowed.node(k) == Some(a_id) && with_ingress.node(k) == Some(c_id))
        .unwrap();
    let resource = format!("/shards/process/{key}");
    let entry = remote
        .remote_ref(&format!("parrot://{c_id}{resource}"))
        .unwrap();
    // Read until the projected ring at the ingress and the actual holder agree.
    tokio::time::timeout(WAIT, async {
        loop {
            if entry.send(Box::new(NGet(String::new()))).await.is_ok()
                && owner(authority, &resource)
                    .await
                    .is_some_and(|r| r.holder.as_ref() == Some(a_id))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("eligible A did not accept the shard through ineligible ingress C");
    let initial = postgres::effect(Box::new(entry.clone()), 7, "now")
        .await
        .unwrap();
    assert_eq!(initial.1, 7);
    assert_eq!(
        entry
            .send(Box::new(NPut("save".into(), "saved-before-crash".into())))
            .await
            .unwrap()
            .downcast::<NGot>()
            .unwrap()
            .0
            .as_deref(),
        Some("saved")
    );
    let admin = postgres::pool("PARROT_TEST_PG_ADMIN").await;
    let mut lock = admin.begin().await.unwrap();
    postgres::gate(&mut lock, "swim-controller", 41).await;
    let old = witness
        .remote_ref(&format!("parrot://{a_id}{resource}"))
        .unwrap();
    let delayed = tokio::spawn(async move {
        old.send_with_timeout(
            Box::new(NPut("before".into(), "1000".into())),
            Some(Duration::from_secs(30)),
        )
        .await
    });
    postgres::blocked(&admin, "shard_business_user", Some("shard-before")).await;
    let isolated = Instant::now();
    split.send(true).unwrap();
    let dead = reported(&control, a_id, "Dead", first).await;
    let second = postgres::restored(&entry, initial.0, isolated + Duration::from_secs(20)).await;
    assert_eq!(
        owner(authority, &resource).await.unwrap().holder.as_ref(),
        Some(b_id)
    );
    assert_eq!(
        postgres::effect(Box::new(entry.clone()), 3, "now")
            .await
            .unwrap(),
        (second, 10)
    );
    let takeover_ms = isolated.elapsed().as_millis();
    lock.commit().await.unwrap();
    let rejected = delayed.await.unwrap().unwrap_err();
    assert!(
        rejected.to_string().contains("SQLSTATE 55000"),
        "{rejected}"
    );
    split.send(false).unwrap();
    let healed = reported(&control, a_id, "Alive", dead + 1).await;
    let third = postgres::restored(&entry, second, Instant::now() + WAIT).await;
    assert_eq!(
        owner(authority, &resource).await.unwrap().holder.as_ref(),
        Some(a_id)
    );
    assert_eq!(
        postgres::effect(Box::new(entry), 2, "now").await.unwrap(),
        (third, 12)
    );
    let balance: i64 =
        sqlx::query_scalar("SELECT balance FROM shard_business.account WHERE resource=$1")
            .bind(&resource)
            .fetch_one(&admin)
            .await
            .unwrap();
    assert_eq!(balance, 12);
    eprintln!("swim_shard key={key} ingress={c_id} holders={a_id},{b_id},{a_id} swim={first},{dead},{healed} epochs={},{second},{third} takeover_ms={takeover_ms} stale_sqlstate=55000 database_balance={balance}",initial.0);
    for p in [a, b, c] {
        finish(p, false).await;
    }
    witness.shutdown().await.unwrap();
}
