// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_node::directory::{Inspect, Observation};
use parrot_remote::sharding::HashRing;
use std::path::Path;
use tokio::{sync::watch, time::Instant};

#[path = "../support/cluster.rs"]
mod cluster;

async fn voter(path: &Path) -> Process {
    collect_process(cluster::launch_command(path).spawn().unwrap()).await
}

async fn leader(
    remote: &Arc<RemoteActorSystem>,
    voters: &[NodeAddr],
    excluded: Option<usize>,
) -> (usize, u64) {
    tokio::time::timeout(WAIT, async {
        loop {
            for (i, route) in voters.iter().enumerate() {
                if Some(i) == excluded {
                    continue;
                }
                let actor = remote
                    .remote_ref(&format!("parrot://{}/system/directory", route.node_id))
                    .unwrap();
                if let Ok(reply) = actor
                    .send_with_timeout(Box::new(Inspect), Some(Duration::from_millis(300)))
                    .await
                {
                    let observation = reply.downcast::<Observation>().unwrap();
                    if observation.is_leader && !observation.closed {
                        return (i, observation.term);
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("no live Directory leader")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL with shard fence and credit fixture"]
async fn recover_inflight_takeover_through_a_new_directory_majority() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let hosts = ["handoff-a.test", "handoff-b.test", "handoff-c.test"];
    let voters = ["voter-x.test", "voter-y.test", "voter-z.test"];
    let client = "handoff-reader.test";
    let names = [hosts.as_slice(), voters.as_slice(), &[client]].concat();
    certificates_with_voters(root, &names, &voters);
    let mut ports = cluster::reserve_ports(6);
    let routes = names
        .iter()
        .zip(&ports)
        .map(|(name, port)| NodeAddr::tcp(*name, port.as_ref().unwrap().local_addr().unwrap()))
        .collect::<Vec<_>>();
    let (members, directory) = routes.split_at(3);
    let mut configs = Vec::new();
    let mut processes = Vec::new();
    for (i, route) in routes.iter().enumerate() {
        let name = &route.node_id;
        let mut cfg = format!(
            "[remote.node]\nnode_id={name:?}\nbind={:?}\n",
            route.addr.to_string()
        );
        if i >= 3 {
            cfg.push_str("topology_role='directory'\n");
        }
        cfg.push_str(&format!(
            "[remote.security]\nmode='mtls'\ncert_path={:?}\nkey_path={:?}\nca_path={:?}\n",
            root.join(format!("{name}.pem")),
            root.join(format!("{name}.key")),
            root.join("ca.pem")
        ));
        if i >= 3 {
            let peers: Vec<_> = directory
                .iter()
                .filter(|p| p.node_id != *name)
                .map(|p| format!("tcp://{}@{}", p.node_id, p.addr))
                .collect();
            let admins = [hosts.as_slice(), &[client]].concat();
            let storage = root.join(name);
            std::fs::create_dir(&storage).unwrap();
            cfg.push_str(&format!("admin_nodes={admins:?}\n[remote.directory]\nstorage_dir={storage:?}\ngroup='router-process'\npeers={peers:?}\nelection_ms=350\nheartbeat_ms=50\nrpc_timeout_ms=750\n"));
        }
        let path = root.join(format!("{name}.toml"));
        std::fs::write(&path, cfg).unwrap();
        if i >= 3 {
            drop(ports[i].take());
            processes.push(Some(voter(&path).await));
        }
        configs.push(path);
    }
    let remote = RemoteActorSystem::new(
        RemoteConfig::tcp(client, None).with_mtls(tls(root, client), []),
        Arc::new(Empty),
    )
    .unwrap();
    remote.start().await.unwrap();
    for d in directory {
        remote.connect(d).await.unwrap();
    }
    let authority =
        OwnershipClusterClient::new(remote.clone(), "router-process", directory.to_vec()).unwrap();
    let (split, switch) = watch::channel(false);
    let mut side_a = members.to_vec();
    let mut side_bc = members.to_vec();
    side_bc[0] = partition::relay(&members[0], switch.clone()).await;
    for m in &mut side_a[1..] {
        *m = partition::relay(m, switch.clone()).await;
    }
    drop(ports[0].take());
    let a = process_with_authorities(&configs[0], &side_a, directory, true).await;
    drop(ports[2].take());
    let c = process_with_authorities(&configs[2], &side_bc, directory, true).await;
    for i in [0, 2] {
        remote.connect(&members[i]).await.unwrap();
    }
    let ids = hosts.map(str::to_owned);
    let full = HashRing::new(&ids, 256);
    let bc = HashRing::new(&ids[1..], 256);
    let key = (0..1000)
        .map(|i| format!("election{i}"))
        .find(|key| full.node(key) == Some(&ids[0]) && bc.node(key) == Some(&ids[1]))
        .unwrap();
    let resource = format!("/shards/process/{key}");
    let entry: BoxedActorRef = Box::new(
        remote
            .remote_ref(&format!("parrot://{}{resource}", hosts[2]))
            .unwrap(),
    );
    let old = postgres::effect(entry.clone_boxed(), 7, "now")
        .await
        .unwrap();
    assert_eq!(old.1, 7);
    assert_eq!(
        owner(&authority, &resource).await.unwrap().holder.as_ref(),
        Some(&ids[0])
    );
    let saved = entry
        .send(Box::new(NPut("save".into(), "saved-before-crash".into())))
        .await
        .unwrap();
    assert_eq!(
        saved.downcast::<NGot>().unwrap().0.as_deref(),
        Some("saved")
    );

    let db = postgres::pool("PARROT_TEST_PG_ADMIN").await;
    let mut business_gate = db.begin().await.unwrap();
    postgres::gate(&mut business_gate, "handoff-controller", 41).await;
    let old_actor = remote
        .remote_ref(&format!("parrot://{}{resource}", hosts[0]))
        .unwrap();
    let late = tokio::spawn(async move {
        old_actor
            .send_with_timeout(
                Box::new(NPut("before".into(), "1000".into())),
                Some(Duration::from_secs(30)),
            )
            .await
    });
    postgres::blocked(&db, "shard_business_user", Some("shard-before")).await;
    let mut pulse_gate = db.begin().await.unwrap();
    sqlx::query("LOCK TABLE parrot_shard.host_presence IN SHARE MODE")
        .execute(&mut *pulse_gate)
        .await
        .unwrap();
    split.send(true).unwrap();
    drop(ports[1].take());
    let b = process_with_authorities(&configs[1], &side_bc, directory, true).await;
    remote.connect(&members[1]).await.unwrap();
    let pending = tokio::spawn(competition::contender(
        remote.clone(),
        format!("parrot://{}/_shards/process/{key}", hosts[1]),
    ));
    // Both the periodic pulse and the pulse after reading the source generation must be blocked.
    tokio::time::timeout(WAIT, async {
        loop {
            let n:i64 = sqlx::query_scalar("SELECT count(*) FROM pg_stat_activity WHERE usename='shard_host' AND application_name=$1 AND query LIKE 'SELECT parrot_shard.heartbeat%' AND cardinality(pg_blocking_pids(pid))>0")
                .bind(hosts[1]).fetch_one(&db).await.unwrap();
            if n == 2 { break; }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await.expect("claim did not reach the pre-submit barrier");
    let (old_leader, old_term) = leader(&remote, directory, None).await;
    let backup = (old_leader + 1) % 3;
    finish(processes[backup].take().unwrap(), true).await;
    finish(processes[old_leader].take().unwrap(), true).await;
    pulse_gate.commit().await.unwrap();
    let rejection = pending
        .await
        .unwrap()
        .expect_err("a minority accepted a business write");
    let audit = || {
        sqlx::query_as::<_,(String,String,i64)>(
        "SELECT holder,generation::text,balance FROM parrot_shard.authority JOIN shard_business.account USING(resource) WHERE directory_group='router-process' AND resource=$1 AND ticket IS NOT NULL"
    ).bind(&resource).fetch_one(&db)
    };
    assert_eq!(
        audit().await.unwrap(),
        (ids[0].clone(), old.0.to_string(), 7)
    );
    let stats = remote
        .remote_ref(&format!("parrot://{}/test/control", hosts[1]))
        .unwrap();
    assert_eq!(
        stats
            .send(Box::new(NGet(key.clone())))
            .await
            .unwrap()
            .downcast::<NTotal>()
            .unwrap()
            .0,
        0
    );
    eprintln!("minority source={} old_leader={} term={old_term} balance=7 candidate_activations=0 rejection={rejection}",old.0,voters[old_leader]);

    // Only the killed follower is restarted, on its original storage.
    let start = Instant::now();
    processes[backup] = Some(voter(&configs[3 + backup]).await);
    remote.connect(&directory[backup]).await.unwrap();
    let restored = postgres::restored(entry.as_ref(), old.0, start + WAIT).await;
    let (new_leader, new_term) = leader(&remote, directory, Some(old_leader)).await;
    assert!(new_term > old_term);
    let record = owner(&authority, &resource).await.unwrap();
    assert_eq!(
        (record.generation, record.holder),
        (restored, Some(ids[1].clone()))
    );
    assert_eq!(
        postgres::effect(entry, 3, "now").await.unwrap(),
        (restored, 10)
    );
    business_gate.commit().await.unwrap();
    let stale = late
        .await
        .unwrap()
        .expect_err("old transaction committed after new activation");
    assert!(stale.to_string().contains("SQLSTATE 55000"), "{stale}");
    assert_eq!(
        audit().await.unwrap(),
        (ids[1].clone(), restored.to_string(), 10)
    );
    eprintln!("handoff new_leader={} term={new_term} generation={restored} recovered_ms={} ingress={} holder={} state=saved-before-crash stale_tx=55000 balance=10",voters[new_leader],start.elapsed().as_millis(),hosts[2],hosts[1]);
    for p in [a, b, c] {
        finish(p, false).await;
    }
    for p in processes.into_iter().flatten() {
        finish(p, true).await;
    }
    remote.shutdown().await.unwrap();
}
